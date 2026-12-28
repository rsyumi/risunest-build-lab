import { assetRegex, type simpleCharacterArgument } from '../parser/parser.svelte'
import type { character } from '../storage/database.svelte'
import { HypaProcesser } from './memory/hypamemory'

/** Puts the closest known name into each asset tag whose name no asset has. */
export async function matchDynamicAssets(
    char: character | simpleCharacterArgument,
    data: string,
    moduleAssets: readonly (readonly string[])[],
    assetMatches: Map<string, string>,
    signal?: AbortSignal,
): Promise<string> {
    const assetNames = [...(char.additionalAssets ?? []), ...moduleAssets].map((asset) => asset[0])
    const processer = new HypaProcesser()
    // Embed the asset names only when a tag needs a new match, so text without one never touches the embedding model.
    let assetsEmbedded = false
    for(const match of data.matchAll(assetRegex)){
        const type = match[1]
        const assetName = match[2]
        const cacheKey = char.chaId + '::' + assetName
        if(type !== 'emotion' && type !== 'source'){
            if(assetMatches.has(cacheKey)){
                data = data.replaceAll(match[0], `{{${type}::${assetMatches.get(cacheKey)}}}`)
            }
            else if(!assetNames.includes(assetName)){
                if(!assetsEmbedded){
                    await processer.addText(assetNames)
                    signal?.throwIfAborted()
                    assetsEmbedded = true
                }
                const searched = await processer.similaritySearch(assetName)
                signal?.throwIfAborted()
                const bestMatch = searched[0]
                if(bestMatch){
                    data = data.replaceAll(match[0], `{{${type}::${bestMatch}}}`)
                    assetMatches.set(cacheKey, bestMatch)
                }
            }
        }
    }
    return data
}
