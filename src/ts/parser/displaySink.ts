import DOMPurify from 'dompurify'
import { aiWatermarkingLawApplies } from '../globalApi.svelte'
import type { DeferredInlayMarkerRegistry } from '../process/files/inlayRenderSource'
import type { ProcessScriptCaptureContext } from '../process/scripts'
import { recordChatVariableReads, type DisplayReadRecord } from '../process/scriptVariableReads'
import { DBState } from '../stores.svelte'
import { nativeDisplayStyles, type NativeDisplayStyles, type NativeStyleTable } from './nativeDisplayRender'
import { applyHiddenImageTheme, hiddenImageSrc, hideCssImageUrls, hideStyleSheetImages, isSpacerImage, type HiddenImageColors } from './hideImages'
import type { CbsConditions } from './parserText'
import { prepareYouTubeIframe } from './youtubeEmbed'

// The DOMPurify hooks below apply to every sanitizer call of the page.

let activeSanitizeHideAllImages: boolean | undefined
const sanitizerHidesImages = () => activeSanitizeHideAllImages ?? !!DBState.db?.hideAllImages

DOMPurify.addHook("uponSanitizeElement", (node: HTMLElement, data) => {
    if (data.tagName === "iframe") {
       if (!prepareYouTubeIframe(node)) {
          return node.parentNode.removeChild(node);
       }
    }
    if(sanitizerHidesImages()){
        hideElementImages(node, data.tagName)
    }
    if(data.tagName === 'img'){
        const loading = node.getAttribute("loading")
        if(!loading){
            node.setAttribute("loading","lazy")
        }
        const decoding = node.getAttribute("decoding")
        if(!decoding){
            node.setAttribute("decoding", "async")
        }
    }
});

/**
 * Swaps image sources on an element for the hidden image placeholder. Runs
 * before the attributes are sanitized, so what it sets still goes through the
 * attribute hooks below.
 */
function hideElementImages(node:Element, tagName:string){
    const isImageInput = tagName === 'input' && node.getAttribute('type')?.toLowerCase() === 'image'
    if(tagName === 'img' || isImageInput){
        if(!isSpacerImage(node.getAttribute('src') ?? '') || node.hasAttribute('srcset')){
            node.setAttribute('src', hiddenImageSrc)
            node.setAttribute('alt', '')
            // picked up by styles.css for a default size
            node.setAttribute('data-risu-hidden-image', '')
        }
    }
    else if(tagName === 'style'){
        // Raw <style> blocks that skipped encodeStyle, e.g. <style type="text/css">
        node.textContent = hideStyleSheetImages(node.textContent ?? '')
    }
}

/** Returns true when the attribute was fully handled and needs no further processing. */
function hideAttributeImage(node:Element, data:{attrName:string, attrValue:string, keepAttr:boolean}){
    const tagName = node.nodeName.toLowerCase()
    switch(data.attrName){
        case 'style':
        // SVG presentation attributes hold the same CSS values
        case 'mask':
        case 'fill':
        case 'stroke':
        case 'filter':
        case 'clip-path':
        case 'marker-start':
        case 'marker-mid':
        case 'marker-end':
            data.attrValue = hideCssImageUrls(data.attrValue)
            return false
        case 'srcset':
        case 'imagesrcset':
            // a srcset candidate always wins over the placeholder in src
            data.keepAttr = false
            return true
        case 'poster':
        case 'background':
            data.attrValue = hiddenImageSrc
            return true
        case 'href':
        case 'xlink:href':
            if(tagName === 'image' || tagName === 'feimage'){
                data.attrValue = hiddenImageSrc
                return true
            }
            return false
    }
    return false
}

DOMPurify.addHook("uponSanitizeAttribute", (node, data) => {
    if(sanitizerHidesImages() && hideAttributeImage(node, data)){
        return
    }
    switch(data.attrName){
        case 'class':{
            if(data.attrValue){
                data.attrValue = data.attrValue.split(' ').map((v) => {
                    if(v.startsWith('hljs')){
                        return v
                    }
                    if(v.startsWith('x-risu-')){
                        return v
                    }
                    return "x-risu-" + v
                }).join(' ')
            }
            break
        }
        case 'href':{
            if(data.attrValue.startsWith('http://') || data.attrValue.startsWith('https://')){
                node.setAttribute('target', '_blank')
                break
            }
            // An empty href would navigate to the app document and reload it.
            data.keepAttr = false
            break
        }
        case 'rel':{
            data.attrValue = 'noopener noreferrer'
            break
        }
    }
})

DOMPurify.addHook('uponSanitizeAttribute', (node, data) => {
    if (['IMG', 'SOURCE', 'VIDEO', 'AUDIO', 'STYLE'].includes(node.nodeName) && data.attrName === 'src') {
        if (data.attrValue.startsWith('blob:') || data.attrValue.startsWith('asset:')) {
            data.forceKeepAttr = true;
        }
    }
});

const trimPurifyConfig = {
    ADD_TAGS: ["iframe", "style", "risu-style", "x-em", 'annotation', 'semantics', 'mrow', 'mi', 'mo', 'mn', 'msup', 'msub', 'mfrac', 'msqrt'],
    // Permissions Policy can contain origins but is not a navigation URL.
    ADD_URI_SAFE_ATTR: ['allow'],
    ADD_ATTR: ["allow", "allowfullscreen", "frameborder", "scrolling", "risu-btn", "risu-ctrl", 'risu-form', 'risu-trigger', 'risu-mark', 'risu-id', 'x-hl-lang', 'x-hl-text'],
}

export type DisplayStyleResult = { css: string } | { fallback: string }
export type PreparedDisplayStyles = Map<string, DisplayStyleResult[]>

export interface TrimMarkdownRenderContext {
    captureStyles?: PreparedDisplayStyles
    preparedStyles?: PreparedDisplayStyles
    deferredInlays?: DeferredInlayMarkerRegistry
    hideAllImages?: boolean
    /** Colors of the hidden image placeholder. The current color scheme when missing. */
    hiddenImageColors?: HiddenImageColors
    /** False keeps the plain placeholder path in the output. */
    themeHiddenImages?: boolean
    returnCSSError?: boolean
    parserContext?: ProcessScriptCaptureContext['parserContext']
    chatID?: number
    projectedChatID?: number
    cbsConditions?: CbsConditions
    /** Where CBS in decoded styles reads chat variables without a `parserContext`. */
    getChatVar?: (key: string) => string
    /** Attributes kept in addition to the message ones, such as onboarding variable bindings. */
    variableBindingAttributes?: readonly string[]
}

/** Scopes the CSS of a `<risu-style>` body. `decoded` is that CSS once only its CBS is left to run. */
export type DecodeStyle<Result> = (payload: string, context: TrimMarkdownRenderContext, decoded?: string, reads?: DisplayReadRecord) => Result

/** Sanitizes the markup and puts its scoped styles in. */
export function trimMarkup(data: string, options: boolean | TrimMarkdownRenderContext, decodeStyle: DecodeStyle<DisplayStyleResult>): string {
    const renderContext = withHiddenImages(typeof options === 'boolean'
        ? { hideAllImages: options }
        : options)
    const root = sanitizeMarkdown(data, renderContext)
    if (typeof root === 'string') return root
    return applyStyles(root, Array.from(root.querySelectorAll('risu-style')), renderContext, payload => decodeStyle(payload, renderContext))
}

function withHiddenImages(context: TrimMarkdownRenderContext) {
    return { ...context, hideAllImages: context.hideAllImages ?? !!DBState.db?.hideAllImages }
}

const themesImages = (context: TrimMarkdownRenderContext) => context.hideAllImages && context.themeHiddenImages !== false

/** `trimMarkup` with the styles the app core scopes. `decodeStyle` answers for the others. */
export async function trimNativeMarkup(data: string, context: TrimMarkdownRenderContext,
    decodeStyle: DecodeStyle<DisplayStyleResult | Promise<DisplayStyleResult>>, reads?: DisplayReadRecord,
    signal?: AbortSignal, styles?: NativeDisplayStyles): Promise<string> {
    signal?.throwIfAborted()
    context = withHiddenImages(context)
    const root = sanitizeMarkdown(data, context)
    if (typeof root === 'string') return root
    const elements = Array.from(root.querySelectorAll('risu-style'))
    if (!elements.length) return serializeMarkup(root, context)
    const payloads = elements.map(el => el.textContent ?? '')
    const parser = context.parserContext
    if (parser?.prepareHistory && !parser.displayHistory) {
        const source = payloads.map(payload => `<risu-style>${payload}</risu-style>`).join('\n')
        const historyAccess = await parser.prepareHistory(source, context.chatID ?? -1, false)
        signal?.throwIfAborted()
        context = { ...context, parserContext: { ...parser, historyAccess } }
    }
    const returnCssError = context.returnCSSError ?? DBState.db.returnCSSError ?? false
    let table: NativeStyleTable | undefined
    if (styles) {
        const result = await styles.resolve(payloads, returnCssError)
        table = result.styles
        if (result.untracked) reads?.markUntracked()
        for (const key of result.reads) reads?.note(key)
    } else {
        table = await nativeDisplayStyles(payloads, returnCssError)
    }
    signal?.throwIfAborted()
    const decoded = await Promise.all(recordChatVariableReads(reads, () => payloads.map((payload, index) => {
        const entry = table?.[index]
        return !entry ? decodeStyle(payload, context, undefined, reads)
            : 'decoded' in entry ? decodeStyle(payload, context, entry.decoded, reads) : entry
    })))
    signal?.throwIfAborted()
    return applyStyles(root, elements, context, (_payload, index) => hideStyleImages(decoded[index], context))
}

/** The app core scopes a style with its images. */
function hideStyleImages(style: DisplayStyleResult, context: TrimMarkdownRenderContext): DisplayStyleResult {
    return context.hideAllImages && 'css' in style ? { css: hideStyleSheetImages(style.css) } : style
}

function sanitizeMarkdown(data: string, renderContext: TrimMarkdownRenderContext): string | HTMLElement {
    if (!data) return ''
    const purifyConfig = renderContext.variableBindingAttributes?.length
        ? { ...trimPurifyConfig, ADD_ATTR: [...trimPurifyConfig.ADD_ATTR, ...renderContext.variableBindingAttributes] }
        : trimPurifyConfig
    const previousHideAllImages = activeSanitizeHideAllImages
    activeSanitizeHideAllImages = renderContext.hideAllImages
    try {
        // Without CSS decoding, image hints or placeholders to theme, the plain string result is final.
        // Note that the risu-style tag itself is not trusted input:
        // risu-style is in ADD_TAGS, so cards, model output and user scripts can
        // author one directly. Only its position in the parsed tree is relied on.
        if(!/<risu-style\b/i.test(data) && !renderContext.deferredInlays?.hasAssetImages && !themesImages(renderContext)){
            return DOMPurify.sanitize(data, purifyConfig)
        }

        // Decoded CSS must never be handed back to the HTML sanitizer as <style>
        // text: DOMPurify drops style nodes whose CSS contains '<' (SAFE_FOR_XML),
        // which silently deletes svg data-uris and markup-like content strings.
        // Take the DOM out of the sanitize we already run and swap the elements in
        // place instead, so the CSS never re-enters the HTML parser at all.
        // RETURN_DOM hands back the sanitized <body>, typed as Node. It is null only
        // for empty input, which the guard above already excludes.
        const root = DOMPurify.sanitize(data, {
            ...purifyConfig,
            RETURN_DOM: true,
        }) as HTMLElement | null
        if(!root){
            return ''
        }
        if (!renderContext.hideAllImages) {
            renderContext.deferredInlays?.applyAssetImageHints(root)
        }

        return root
    } finally {
        activeSanitizeHideAllImages = previousHideAllImages
    }
}

// Only actual elements in the sanitized tree can become styles. Attribute text stays inert.
function applyStyles(root: HTMLElement, elements: Element[], context: TrimMarkdownRenderContext,
    styleOf: (payload: string, index: number) => DisplayStyleResult) {
    const occurrences = context.preparedStyles ? new Map<string, number>() : undefined
    for (const [index, el] of elements.entries()) {
        const payload = el.textContent ?? ''
        // Equal payloads can produce different CBS results at different positions.
        const occurrence = occurrences?.get(payload) ?? 0
        occurrences?.set(payload, occurrence + 1)
        const decoded = context.preparedStyles?.get(payload)?.[occurrence] ?? styleOf(payload, index)
        if (context.captureStyles) {
            const saved = context.captureStyles.get(payload)
            if (saved) saved.push(decoded)
            else context.captureStyles.set(payload, [decoded])
        }
        if ('fallback' in decoded) {
            el.replaceWith(root.ownerDocument.createTextNode(decoded.fallback))
            continue
        }
        const style = root.ownerDocument.createElement('style')
        // Escape RAWTEXT end tags before the serialized HTML is parsed again.
        style.textContent = decoded.css.replaceAll(/<\/(?=style)/gi, '<\\/')
        el.replaceWith(style)
    }
    return serializeMarkup(root, context)
}

function serializeMarkup(root: HTMLElement, context: TrimMarkdownRenderContext) {
    // Placeholders are themed on the DOM, so only real image references change.
    if (themesImages(context)) applyHiddenImageTheme(root, context.hiddenImageColors ?? DBState.db?.colorScheme)
    return root.innerHTML
}

const metaCodes = [
    '\u200B', //zero width space
    '\u200C', //zero width non-joiner
    '\u200D', //zero width joiner
    '\uFEFF', //zero width no-break space
    '\u2060', //word joiner
    '\u180E', //mongolian vowel separator
]

const encodedMetadataCache = new Map<string, string>()

function encodeMetadata(modelShortName:string){
    const metadata = '{' + [
        'risuai',
        modelShortName.toLocaleLowerCase().replace(/[^a-z]/g, ''),
    ].join('|') + '}'

    const cached = encodedMetadataCache.get(metadata)
    if(cached !== undefined){
        return cached
    }

    let encodedMetaCode = ''
    for(let i=0;i<metadata.length;i++){
        let byte = (metadata.charCodeAt(i) - 97).toString(6).padStart(2,'0')
        for(let j=0;j<byte.length;j++){
            switch(byte.charAt(j)){
                case '0':{
                    encodedMetaCode += metaCodes[0]
                    break
                }
                case '1':{
                    encodedMetaCode += metaCodes[1]
                    break
                }
                case '2':{
                    encodedMetaCode += metaCodes[2]
                    break
                }
                case '3':{
                    encodedMetaCode += metaCodes[3]
                    break
                }
                case '4':{
                    encodedMetaCode += metaCodes[4]
                    break
                }
                case '5':{
                    encodedMetaCode += metaCodes[5]
                    break
                }
            }
        }
    }

    encodedMetadataCache.set(metadata, encodedMetaCode)
    return encodedMetaCode
}

export function addMetadataToElement(data:string, modelShortName:string, lawApplies = aiWatermarkingLawApplies()){
    if(!lawApplies){
        return data
    }

    const encodedMetaCode = encodeMetadata(modelShortName)
    console.log('Encoded metadata:', encodedMetaCode.length, 'characters')
    console.log('This requires at least', Math.ceil(encodedMetaCode.length / 32), '<p> tags to store')

    let d =  data.replace(/\<p\>/g, (v) => {
        return '<p>' + encodedMetaCode
    })

    return d + encodedMetaCode
}

export function sanitizeSafeMarkdown(html:string, arg:{
    forbidTags?: string[],
} = {}) {
    return DOMPurify.sanitize(html, {
        FORBID_TAGS: ["a", "style", ...(arg.forbidTags || [])],
        FORBID_ATTR: ["style", "href", "class"]
    })
}

const styleRegex = /\<style\>(.+?)\<\/style\>/gms
export function encodeStyle(txt:string){
    return txt.replaceAll(styleRegex, (f, c1) => {
        return "<risu-style>" + Buffer.from(c1).toString('hex') + "</risu-style>"
    })
}
