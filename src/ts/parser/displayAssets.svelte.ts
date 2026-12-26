import { getFileImageSource, getFileSrc } from '../globalApi.svelte'
import { isTauri } from '../platform'
import { DeferredInlayMarkerRegistry, getInlayRenderSources, renderDeferredInlaySourceMarkup, type InlayRenderSource } from '../process/files/inlayRenderSource'
import { getInlayAssetMetadata } from '../process/files/inlays'
import { getModuleAssets } from '../process/modules'
import { getCurrentCharacter, type character } from '../storage/database.svelte'
import { DBState, selIdState } from '../stores.svelte'
import { getUserIcon, pickHashRand, replaceAsync } from '../util'
import { createAssetLookupIndex, getAssetDistance, resolveAdditionalAsset, resolveEmotionAsset, type AssetLookupIndex } from './assetLookup'
import type { ParseMarkdownRenderContext } from './displayMarkdown.svelte'
import { hiddenImageSrc } from './hideImages'
import type { simpleCharacterArgument } from './parserText'

export const assetRegex = /{{(raw|path|img|image|video|audio|bgm|bg|emotion|asset|video-img|source)::(.+?)}}/gms

export async function getFileSrcCached(path:string){
    return await getFileSrc(path)
}

interface SelectedAssetLookupCache {
    ownerToken: string
    characterAssets: string[][]
    emotionAssets: string[][]
    index: AssetLookupIndex
}

let selectedAssetLookupCache: SelectedAssetLookupCache | null = null

export function resetAssetsCache(
    charAssets: string[][],
    emoAssets: string[][],
    moduleAssets: string[][],
    ownerToken = 'manual',
) {
    selectedAssetLookupCache = {
        ownerToken,
        characterAssets: charAssets,
        emotionAssets: emoAssets,
        index: createAssetLookupIndex({
            characterAssets: charAssets,
            emotionAssets: emoAssets,
            moduleAssets,
        }),
    }
}

$effect.root(() => {
    $effect(() => {
        const charId = selIdState.selId
        const char = DBState.db.characters?.[charId]
        if (!char || char.type !== 'character') {
            selectedAssetLookupCache = null
            return
        }

        const charAssets = char.additionalAssets ?? []
        const emoAssets = char.emotionImages ?? []
        const moduleAssets = getModuleAssets()

        resetAssetsCache(charAssets, emoAssets, moduleAssets, `${charId}:${char.chaId}`)
    })
})

export const imageCBS = ['img', 'image', 'emotion', 'asset', 'bg', 'raw', 'path', 'source']
const videoExtensions = ['mp4', 'webm', 'avi', 'm4p', 'm4v']

/** The asset index of `char` for one render, built on first use. */
export function assetLookupFor(char:simpleCharacterArgument|character, renderContext:ParseMarkdownRenderContext, fresh = false): () => AssetLookupIndex {
    const characterAssets = char.additionalAssets ?? []
    const emotionAssets = char.emotionImages ?? []
    let canUseSelectedCache = false
    if (!fresh && !renderContext.moduleAssets) {
        const selectedIndex = selIdState.selId
        const selectedCharacter = DBState.db.characters?.[selectedIndex]
        const selectedOwnerToken = `${selectedIndex}:${char.chaId}`
        canUseSelectedCache = selectedCharacter?.type === 'character'
            && selectedCharacter.chaId === char.chaId
            && selectedCharacter.additionalAssets === char.additionalAssets
            && selectedCharacter.emotionImages === char.emotionImages
            && selectedAssetLookupCache?.ownerToken === selectedOwnerToken
            && selectedAssetLookupCache.characterAssets === characterAssets
            && selectedAssetLookupCache.emotionAssets === emotionAssets
    }
    let assetLookup: AssetLookupIndex | undefined = canUseSelectedCache ? selectedAssetLookupCache.index : undefined
    const getAssetLookup = () => assetLookup ??= createAssetLookupIndex({
        characterAssets,
        emotionAssets,
        moduleAssets: renderContext.moduleAssets ?? getModuleAssets(),
    })
    // Most text has no asset tags, so build the index on the first tag. A reactive
    // caller still reads every asset here, so an asset edit re-runs it as before.
    if ($effect.tracking()) getAssetLookup()
    return getAssetLookup
}

export async function parseAdditionalAssets(data:string, char:simpleCharacterArgument|character, mode:'normal'|'back', arg:{ch:number}, renderContext:ParseMarkdownRenderContext = {}, fresh = false){
    const assetWidth = renderContext.assetWidth ?? DBState.db.assetWidth
    const assetWidthString = (assetWidth && assetWidth !== -1 || assetWidth === 0) ? `max-width:${assetWidth}rem;` : ''

    const getAssetLookup = assetLookupFor(char, renderContext, fresh)

    let needsSourceAccess = false
    let cx: number|null = null
    const resolveImage = async (path: string) => {
        const image = isTauri ? await getFileImageSource(path) : null
        if (image) renderContext.deferredInlays?.rememberAssetImage(image)
        return image
    }
    const resolveSource = async (path: string) => (await resolveImage(path))?.url ?? await getFileSrcCached(path)

    data = await replaceAsync(data, assetRegex, async (full:string, type:string, name:string) => {
        name = name.toLocaleLowerCase()

        // Swap image-related assets for the hidden image placeholder when hideAllImages is enabled.
        // raw, path and source are bare urls that end up in src attributes or CSS url()s
        if((renderContext.hideAllImages ?? DBState.db.hideAllImages) && imageCBS.includes(type)){
            switch(type){
                case 'raw':
                case 'path':
                case 'source':
                    return hiddenImageSrc
                case 'bg':
                    return ''
                case 'image':
                    return `<div class="risu-inlay-image"><img src="${hiddenImageSrc}" alt="" style="${assetWidthString}"/></div>\n`
                default:
                    return `<img src="${hiddenImageSrc}" alt="" style="${assetWidthString} "/>`
            }
        }

        if(type === 'emotion'){
            const srcPath = resolveEmotionAsset(getAssetLookup(), name)?.srcPaths[0]
            const image = srcPath ? await resolveImage(srcPath) : null
            const path = image?.url ?? (srcPath ? await getFileSrcCached(srcPath) : null)
            if(!path){
                return ''
            }
            return `<img src="${path}" alt="${path}" style="${assetWidthString} "/>`
        }

        if(type === 'source'){
            needsSourceAccess = true
            switch(name){
                case 'char':{
                    return '\uE9b4CHAR\uE9b4'
                }
                case 'user': {
                    return '\uE9b4USER\uE9b4'
                }
            }
        }

        const exactOnly = (renderContext.legacyMediaFindings ?? DBState.db.legacyMediaFindings) === true
        const match = resolveAdditionalAsset(
            getAssetLookup(),
            name,
            exactOnly ? -1 : (renderContext.assetMaxDifference ?? DBState.db.assetMaxDifference),
            getAssetDistance,
        )
        if(!match){
            return ''
        }

        let pSrc = match.srcPaths[0]

        if(match.srcPaths.length > 1){
            if(cx === null){
                const chatID = arg.ch
                cx = pickHashRand(chatID, (char.chaId || 'global') + chatID)
            }
            const selIndex = Math.floor(cx * match.srcPaths.length)
            pSrc = match.srcPaths[selIndex]
        }

        const image = ['img', 'image', 'raw', 'path', 'asset'].includes(type) ? await resolveImage(pSrc) : null
        const p = image?.url ?? await getFileSrcCached(pSrc)
        switch(type){
            case 'raw':
            case 'path':
                return p
            case 'img':
                return `<img src="${p}" alt="${p}" style="${assetWidthString} "/>`
            case 'image':
                return `<div class="risu-inlay-image"><img src="${p}" alt="${p}" style="${assetWidthString}"/></div>\n`
            case 'video':
                return `<video controls autoplay loop><source src="${p}" type="video/mp4"></video>\n`
            case 'video-img':
                return `<video autoplay muted loop><source src="${p}" type="video/mp4"></video>\n`
            case 'audio':
                return `<audio controls autoplay loop><source src="${p}" type="audio/mpeg"></audio>\n`
            case 'bg':
                if(mode === 'back'){
                    return `<div style="width:100%;height:100%;background: linear-gradient(rgba(0, 0, 0, 0.8), rgba(0, 0, 0, 0.8)),url(${p}); background-size: cover;"></div>`
                }
                break
            case 'asset':{
                if(match.ext && videoExtensions.includes(match.ext)){
                    return `<video autoplay muted loop><source src="${p}" type="video/mp4"></video>\n`
                }
                return `<img src="${p}" alt="${p}" style="${assetWidthString} "/>\n`
            }
            case 'bgm':
                return `<div risu-ctrl="bgm___auto___${p}" style="display:none;"></div>\n`
        }
        return ''
    })

    if(needsSourceAccess){
        if (renderContext.characterImageSource !== undefined) {
            data = data.replace(/\uE9b4CHAR\uE9b4/g,
                renderContext.characterImageSource
                    ? await resolveSource(renderContext.characterImageSource)
                    : '',
            )
            data = data.replace(/\uE9b4USER\uE9b4/g,
                renderContext.userImageSource
                    ? await resolveSource(renderContext.userImageSource)
                    : '',
            )
        }
        else {
            const chara = getCurrentCharacter()
            data = data.replace(/\uE9b4CHAR\uE9b4/g,
                chara.image ? (await resolveSource(chara.image)) : '',
            )
            data = data.replace(/\uE9b4USER\uE9b4/g,
                getUserIcon() ? (await resolveSource(getUserIcon())) : '',
            )
        }
    }
    
    return data
}

/** The images among `ids`. Hidden images are told apart by metadata alone, so no source is resolved for them. */
async function imageInlayIds(ids:readonly string[]): Promise<Set<string>> {
    const images = new Set<string>()
    await Promise.all(ids.map(async (id) => {
        if((await getInlayAssetMetadata(id))?.inlayType === 'image') images.add(id)
    }))
    return images
}

/** The native sources of `ids`. A hidden image comes back as a bare image without a url. */
export async function nativeInlaySources(ids:readonly string[], hideAllImages:boolean): Promise<Map<string, InlayRenderSource | null>> {
    const hidden = hideAllImages ? await imageInlayIds(ids) : new Set<string>()
    const sources = await getInlayRenderSources(ids.filter((id) => !hidden.has(id)), true)
    for(const id of hidden) sources.set(id, { url: '', mime: '', type: 'image', name: '', size: 0, objectUrl: false })
    return sources
}

export async function parseInlayAssets(data:string, deferredInlays?:DeferredInlayMarkerRegistry, hideAllImages?: boolean){
    const markerRegistry = deferredInlays ?? new DeferredInlayMarkerRegistry()
    const inlayMatch = data.match(/{{(inlay|inlayed|inlayeddata)::(.+?)}}/g)
    if(inlayMatch){
        const ids = [...new Set(inlayMatch.map((inlay) => inlay.substring(inlay.indexOf('::') + 2, inlay.length - 2)))]
        const hiddenIds = (hideAllImages ?? DBState.db.hideAllImages) ? await imageInlayIds(ids) : new Set<string>()
        const nativeSources = isTauri
            ? await getInlayRenderSources(ids.filter((id) => !hiddenIds.has(id)), true)
            : null
        for(const inlay of inlayMatch){
            const inlayType = inlay.startsWith('{{inlayed') ? 'inlayed' : 'inlay'
            const id = inlay.substring(inlay.indexOf('::') + 2, inlay.length - 2)
            let prefix = inlayType !== 'inlay' ? `<div class="risu-inlay-image">` : ''
            let postfix = inlayType !== 'inlay' ? `</div>\n\n` : ''

            if(hiddenIds.has(id)){
                data = data.replace(inlay, `${prefix}<img src="${hiddenImageSrc}" alt=""/>${postfix}`)
                continue
            }

            let source: InlayRenderSource | null = null
            if(isTauri){
                source = nativeSources?.get(id) ?? null
            }
            else{
                const asset = await getInlayAssetMetadata(id)
                if(asset){
                    source = {
                        url: '', mime: asset.mime, type: asset.inlayType,
                        name: asset.name,
                        size: asset.size,
                        width: asset.width,
                        height: asset.height,
                        objectUrl: false,
                    }
                }
            }
            switch(source?.type){
                case 'image':
                    data = data.replace(inlay, `${prefix}${renderDeferredInlaySourceMarkup(id, source, markerRegistry)}${postfix}`)
                    break
                case 'video':
                    data = data.replace(inlay, `${prefix}${renderDeferredInlaySourceMarkup(id, source, markerRegistry)}${postfix}`)
                    break
                case 'audio':
                    data = data.replace(inlay, `${prefix}${renderDeferredInlaySourceMarkup(id, source, markerRegistry)}${postfix}`)
                    break
            }
            
        }
    }
    return data
}
