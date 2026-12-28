// @vitest-environment node
import { it } from 'vitest'
import { createAssetLookupIndex, resolveAdditionalAsset, resolveEmotionAsset } from '../../src/ts/parser/assetLookup'
import { readOracleCases, settleOracle } from './oracleFile'

type Asset = string[]
type LookupCase = {
    id: string; character: Asset[]; modules: Asset[][]; emotions: Asset[]; maxDifference: number
    // A name after ':' is of an emotion.
    names: string[]
}

it('records what the asset names of a text find', () => {
    const set = readOracleCases<LookupCase>('asset-lookup', 'lookups')
    const results = set.cases.map(({ character, modules, emotions, maxDifference, names }) => {
        const index = createAssetLookupIndex({ characterAssets: character, moduleAssets: modules.flat(), emotionAssets: emotions })
        return names.map(name => {
            const found = name.startsWith(':') ? resolveEmotionAsset(index, name.slice(1)) : resolveAdditionalAsset(index, name, maxDifference)
            // A later lookup changes neither, but an exact hit and the index share the object.
            return found && { srcPaths: [...found.srcPaths], ...(found.ext === undefined ? {} : { ext: found.ext }) }
        })
    })
    settleOracle(set, results, { generator: import.meta.url, tsSources: ['src/ts/parser/assetLookup.ts'] })
})
