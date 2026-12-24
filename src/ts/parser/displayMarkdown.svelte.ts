import { untrack } from 'svelte'
import { language } from 'src/lang'
import { CbsHistoryAccessError } from '../cbsHistoryAccess'
import { beginDisplayWork, displayRecoveryTarget } from '../displayRecovery.svelte'
import { getFileImageSource } from '../globalApi.svelte'
import { supportsImageReservation } from '../process/files/imageGeometryRender'
import { DeferredInlayMarkerRegistry, getInlayRenderSources } from '../process/files/inlayRenderSource'
import { nextDisplayListenerOrder } from '../process/luaDisplayTimeouts'
import { hasDisplayScripts } from '../process/nativeDisplayScripts'
import { processScriptFull, type ProcessScriptCaptureContext } from '../process/scripts'
import { DisplayReadRecord, recordChatVariableReads } from '../process/scriptVariableReads'
import type { BoundedLiveChatParserProjection, PreparedDisplaySource } from '../selectedConversationLiveParserProjection'
import { getCurrentCharacter, type character, type StreamingThoughtMode } from '../storage/database.svelte'
import { DBState } from '../stores.svelte'
import { findCharacterbyId, getUserIcon } from '../util'
import { getAssetDistance, resolveAdditionalAsset, resolveEmotionAsset, type AssetLookupIndex } from './assetLookup'
import { hasCbsSyntax } from './cbsSyntax'
import { assetLookupFor, assetRegex, getFileSrcCached, imageCBS, parseAdditionalAssets, parseInlayAssets } from './displayAssets.svelte'
import { displayContextFor, displayPluginModel } from './displayContext'
import { encodeStyle, type PreparedDisplayStyles, type TrimMarkdownRenderContext } from './displaySink'
import { prepareDisplayNatively, renderDisplayNatively, type NativeDisplayHost, type NativeDisplayMode, type NativeDisplayRequest,
    type NativeDisplayResult, type NativeDisplayStyles } from './nativeDisplayRender'
import { routesDisplayNatively } from './nativeDisplayRouting'
import type { CbsConditions, MarkdownRenderSettings, simpleCharacterArgument } from './parserText'
import { getStreamingThoughtPreview, renderStreamingThoughtPreview } from './streamingThoughtPreview'

export interface ParseMarkdownRenderContext {
    streamingThoughtMode?: StreamingThoughtMode
    signal?: AbortSignal
    deferredInlays?: DeferredInlayMarkerRegistry
    moduleAssets?: readonly (readonly string[])[]
    assetWidth?: number
    hideAllImages?: boolean
    legacyMediaFindings?: boolean
    assetMaxDifference?: number
    characterImageSource?: string
    userImageSource?: string
    scriptContext?: ProcessScriptCaptureContext
    parserProjection?: BoundedLiveChatParserProjection
    markdownSettings?: MarkdownRenderSettings
    returnCSSError?: boolean
    projectedChatID?: number
    /** Collects the chat variables this render reads. */
    variableReads?: DisplayReadRecord
    /** A notrim caller sanitizes the native HTML later, after any translation. */
    onNativeMarkup?: (styles?: NativeDisplayStyles) => void
    /** A live pass may change chat state even when a later render step fails. */
    onLiveScripts?: () => void
    /** Finish the original Markdown on a translation miss without running scripts or style CBS again. */
    onUntranslated?: (format: () => Promise<string>, styles?: PreparedDisplayStyles) => void
    /** When the view asked for this render, from `nextDisplayListenerOrder`. */
    displayRequestOrder?: number
}

function parseThoughtsAndTools(
    data: string,
    thoughtMode: StreamingThoughtMode = 'off',
) {
    if (thoughtMode === 'recent') {
        const preview = getStreamingThoughtPreview(data)
        if (preview) data = renderStreamingThoughtPreview(preview, language.cot)
    }
    let result = '',
        i = 0
    while (i < data.length) {
        // Jump between tags instead of copying one character at a time.
        const start = data.indexOf('<Thoughts>', i)
        if (start === -1) {
            result += data.substring(i)
            break
        }
        result += data.substring(i, start)
        i = start
        let j = i + 10,
            depth = 1
        while (depth > 0) {
            j = data.indexOf('<', j)
            if (j === -1) {
                j = data.length
                break
            }
            if (data.startsWith('<Thoughts>', j)) depth++
            else if (data.startsWith('</Thoughts>', j)) depth--
            j++
        }
        if (depth === 0 || thoughtMode === 'collapsed') {
            const contentEnd = depth === 0 ? j - 1 : data.length
            result += `<details data-risu-thought${thoughtMode === 'collapsed' ? ' data-risu-streaming-thought' : ''}><summary>${language.cot}</summary>${data.substring(i + 10, contentEnd)}</details>`
            i = depth === 0 ? j + 10 : data.length
            continue
        }
        result += data[i++]
    }
    return result.replace(
        /<tool_call>(.+?)<\/tool_call>/gms,
        (full, txt: string) => {
            return `<div class="x-risu-tool-call">🛠️ ${language.toolCalled.replace('{{tool}}', txt.split('\uf100')?.[1] ?? 'unknown')}</div>\n\n`
        },
    )
}

interface FirstAssetPassReads {
    hideAllImages: boolean
    mediaFindings: boolean
}

/**
 * The settings the first asset pass reads before it waits, which a reactive caller of the TS stages tracks:
 * `hideAllImages` for any tag, and the media matching settings for a tag it neither hides nor resolves as an emotion
 * or a source image.
 */
function firstAssetPassReads(
    data:string,
    char:simpleCharacterArgument|character|undefined,
    renderContext:ParseMarkdownRenderContext,
): FirstAssetPassReads {
    const reads = { hideAllImages: false, mediaFindings: false }
    if (!char || !$effect.tracking()) return reads
    for (const [, type, name] of data.matchAll(assetRegex)) {
        reads.hideAllImages = true
        const hidden = untrack(() => renderContext.hideAllImages ?? DBState.db.hideAllImages) && imageCBS.includes(type)
        const sourceImage = type === 'source' && ['char', 'user'].includes(name.toLocaleLowerCase())
        if (!hidden && type !== 'emotion' && !sourceImage) {
            reads.mediaFindings = true
            break
        }
    }
    return reads
}

function tracked<T>(track:boolean, read:() => T): T {
    return track ? read() : untrack(read)
}

export async function prepareLiveDisplay(
    projection: BoundedLiveChatParserProjection,
    prepare: (projection: BoundedLiveChatParserProjection, source: string, markup: boolean, signal?: AbortSignal) => Promise<PreparedDisplaySource>,
    signal?: AbortSignal,
) {
    signal?.throwIfAborted()
    if (!projection.context.transientReply) return null
    const message = projection.messages[projection.projectedChatID]
    if (!message || !routesDisplayNatively(message.data)) return null
    return prepare(projection, message.data, false, signal)
}

/** `evaluate` runs the CBS in the page. It throws `CbsHistoryAccessError` where the page does not have the messages. */
export async function prepareDisplaySource(
    projection: BoundedLiveChatParserProjection, source: string, markup: boolean, signal: AbortSignal | undefined,
    evaluate: (cbsConditions: CbsConditions) => string,
): Promise<PreparedDisplaySource> {
    const { chatID, projectedChatID, context: scriptContext } = projection
    const renderContext = { parserProjection: projection, scriptContext }
    const cbsConditions: CbsConditions = {
        firstmsg: chatID < 0, chatRole: chatID < 0 ? 'char' : projection.messages[projectedChatID]?.role,
    }
    const context = displayContextFor(scriptContext.parserContext.character, chatID, renderContext, cbsConditions)
    const prepared = context && await prepareDisplayNatively(context, displayPluginModel(renderContext), signal,
        projection.liveDelivery && !markup ? undefined : { text: source, markup })
    const reads = new DisplayReadRecord()
    if (prepared) {
        for (const key of prepared.reads) reads.note(key)
        if (prepared.untracked) reads.markUntracked()
        return { source, text: prepared.text, reads }
    }
    reads.markUntracked()
    try {
        return { source, text: untrack(() => evaluate(cbsConditions)), reads }
    } catch (error) {
        if (!(error instanceof CbsHistoryAccessError)) throw error
        return { source, text: source, reads }
    }
}

/** What the native display render reads before the host answers anything, as the TS stages read it. */
function nativeDisplayRequest(
    data:string,
    char:simpleCharacterArgument|character|undefined,
    mode:NativeDisplayMode,
    chatID:number,
    renderContext:ParseMarkdownRenderContext,
    reads:FirstAssetPassReads,
    cbsConditions:CbsConditions,
): NativeDisplayRequest {
    return {
        text: data,
        mode,
        context: char ? displayContextFor(char, chatID, renderContext, cbsConditions) : undefined,
        character: char ? {
            assetWidth: renderContext.assetWidth ?? DBState.db.assetWidth ?? null,
            chatId: chatID,
            chaId: char.chaId,
            // Untracked, as parseAdditionalAssets reads them after its first wait.
            ...untrack(() => {
                if (renderContext.characterImageSource !== undefined) {
                    return { characterImage: renderContext.characterImageSource, userImage: renderContext.userImageSource ?? null, sourcesThrow: false }
                }
                const current = getCurrentCharacter()
                return { characterImage: current?.image ?? null, userImage: getUserIcon() ?? null, sourcesThrow: !current }
            }),
        } : null,
        hideAllImages: tracked(reads.hideAllImages, () => renderContext.hideAllImages ?? DBState.db.hideAllImages ?? false),
        imageReservation: supportsImageReservation(),
        thoughtMode: renderContext.streamingThoughtMode ?? 'off',
        labels: { cot: language.cot, toolCalled: language.toolCalled, error: language.error },
        // Untracked, as renderHighlightableMarkdown reads them after a wait.
        quotes: untrack(() => {
            const settings: MarkdownRenderSettings = renderContext.markdownSettings ?? DBState.db
            return {
                customQuotes: settings.customQuotes ?? false,
                customQuotesData: settings.customQuotesData ?? null,
                unformatQuotes: settings.unformatQuotes ?? false,
                blockquoteStyling: settings.blockquoteStyling ?? false,
            }
        }),
    }
}

/** The answers parseAdditionalAssets, parseInlayAssets and the scripts give the TS stages. */
function nativeDisplayHost(
    char:simpleCharacterArgument|character|undefined,
    scripts:NativeDisplayHost['scripts'],
    registry:DeferredInlayMarkerRegistry,
    renderContext:ParseMarkdownRenderContext,
    reads:FirstAssetPassReads,
): NativeDisplayHost {
    if (char && $effect.tracking()) assetLookupFor(char, renderContext)
    let assets: AssetLookupIndex | undefined
    const maxDifference = tracked(reads.mediaFindings, () => {
        const exactOnly = (renderContext.legacyMediaFindings ?? DBState.db.legacyMediaFindings) === true
        return exactOnly ? -1 : (renderContext.assetMaxDifference ?? DBState.db.assetMaxDifference)
    })
    return {
        assetMaxDifference: maxDifference,
        pluginModel: displayPluginModel(renderContext),
        lookup: (tag, name) => {
            if (!char) return null
            // Page lookups can see edits to asset tuples before the selected index refreshes.
            assets ??= assetLookupFor(char, renderContext, true)()
            name = name.toLocaleLowerCase()
            return tag === 'emotion'
                ? resolveEmotionAsset(assets, name)
                : resolveAdditionalAsset(assets, name, maxDifference, getAssetDistance)
        },
        url: async (path, image) => {
            const source = image ? await getFileImageSource(path) : null
            if (source) registry.rememberAssetImage(source)
            return source?.url ?? await getFileSrcCached(path)
        },
        scripts,
        inlays: (ids) => getInlayRenderSources(ids, true),
        registry,
        signal: renderContext.signal,
    }
}

/** What the display of a text asks of the engine of its build. */
export interface DisplayEngine {
    /** Markdown with highlighted code. The HTML is not sanitized. */
    renderMarkdown(data: string, settings?: MarkdownRenderSettings): Promise<string>
    trimNativeMarkdown(data: string, context: TrimMarkdownRenderContext, reads?: DisplayReadRecord, signal?: AbortSignal,
        styles?: NativeDisplayStyles): Promise<string>
    /** Scopes styles in the page. Without it the app core scopes the styles of every text. */
    trimMarkdown?(data: string, context: TrimMarkdownRenderContext): string
}

export async function renderDisplayMarkdown(
    engine:DisplayEngine,
    data:string,
    charArg:(character|simpleCharacterArgument | string),
    mode:'normal'|'back'|'pretranslate'|'notrim',
    chatID:number,
    cbsConditions:CbsConditions,
    renderContext:ParseMarkdownRenderContext,
) {
    renderContext.signal?.throwIfAborted()
    // Rendering the selected chat is display work, which a recovery record covers. A reactive
    // caller does not depend on the record or the selection it names.
    const characterId = typeof charArg === 'string' ? charArg : charArg?.chaId
    const displayWork = untrack(() => beginDisplayWork(characterId
        ? displayRecoveryTarget(() => getCurrentCharacter(), characterId)
        : null))
    try {
        return await parseMarkdownForDisplay(engine, data, charArg, mode, chatID, cbsConditions, renderContext, displayWork.ready)
    } finally {
        displayWork.release()
    }
}

async function parseMarkdownForDisplay(
    engine:DisplayEngine,
    data:string,
    charArg:(character|simpleCharacterArgument | string),
    mode:'normal'|'back'|'pretranslate'|'notrim',
    chatID:number,
    cbsConditions:CbsConditions,
    renderContext:ParseMarkdownRenderContext,
    recordStored:Promise<void> | null,
) {
    renderContext = {
        ...renderContext,
        deferredInlays: renderContext.deferredInlays ?? new DeferredInlayMarkerRegistry(),
        displayRequestOrder: renderContext.displayRequestOrder ?? nextDisplayListenerOrder(),
    }
    const prepareStyleHistory = renderContext.scriptContext?.parserContext.prepareHistory
    let firstParsed = ''
    const additionalAssetMode = (mode === 'back') ? 'back' : 'normal'
    let char = (typeof(charArg) === 'string') ? (findCharacterbyId(charArg)) : (charArg)
    // The app core reads the conversation of this row. A stage it cannot run is left out: the page would load every message for it.
    let nativeHistory = !!renderContext.scriptContext?.parserContext.displayHistory
    const displayScripts: NativeDisplayHost['scripts'] = async (text, nativeDisplay) => {
        if (nativeHistory && !nativeDisplay) return text
        if (!renderContext.scriptContext || nativeDisplay?.history.pass === 'ordered') renderContext.onLiveScripts?.()
        return (await processScriptFull(char, text, 'editdisplay', chatID, cbsConditions, {
            captureContext: renderContext.scriptContext,
            cache: renderContext.scriptContext || native?.kind === 'declined' ? 'bypass' : 'normal',
            projectedChatID: renderContext.projectedChatID,
            rowPart: mode === 'back',
            signal: renderContext.signal,
            variableReads: renderContext.variableReads,
            displayRequestOrder: renderContext.displayRequestOrder,
            nativeDisplay,
        })).data
    }
    const trimDisplay = async (data:string, styleHistory:boolean) => {
        const styles = native?.kind === 'done' ? native.styles : undefined
        const trimInPage = native?.kind === 'done' ? undefined : engine.trimMarkdown
        if (trimInPage && prepareStyleHistory && styleHistory && !nativeHistory) {
            const context = renderContext.scriptContext!
            const historyAccess = await prepareStyleHistory(data, chatID, false)
            renderContext = { ...renderContext, scriptContext: { ...context,
                parserContext: { ...context.parserContext, historyAccess } } }
        }
        const captureStyles: PreparedDisplayStyles | undefined = mode === 'pretranslate' && renderContext.onUntranslated && styleHistory
            ? new Map() : undefined
        const context: TrimMarkdownRenderContext = {
            captureStyles,
            hideAllImages: renderContext.hideAllImages,
            returnCSSError: renderContext.returnCSSError,
            parserContext: renderContext.scriptContext?.parserContext,
            chatID,
            projectedChatID: renderContext.projectedChatID,
            cbsConditions,
            deferredInlays: renderContext.deferredInlays,
        }
        const trimmed = trimInPage
            ? recordChatVariableReads(renderContext.variableReads, () => trimInPage(data, context))
            : await engine.trimNativeMarkdown(data, context, renderContext.variableReads, renderContext.signal, styles)
        if (mode === 'pretranslate' && renderContext.onUntranslated) {
            const settings = renderContext.markdownSettings
            renderContext.onUntranslated(() => engine.renderMarkdown(data, settings), captureStyles)
        }
        return trimmed
    }

    // A message the app core declines renders here, from the script result once the scripts have run.
    let native: NativeDisplayResult | null = null
    if (routesDisplayNatively(data)) {
        const reads = firstAssetPassReads(data, char, renderContext)
        const request = nativeDisplayRequest(data, char, mode, chatID, renderContext, reads, cbsConditions)
        nativeHistory ||= !!request.context
        if (!renderContext.parserProjection?.liveDelivery || request.context?.live) {
            const { context } = request
            const host = nativeDisplayHost(char, displayScripts, renderContext.deferredInlays!, renderContext, reads)
            // Nothing of the conversation decides how such a text looks, so it does not wait for the store, which is busy after a send.
            if (char && context && !context.transient && !hasCbsSyntax(data) && !/<(?:risu-)?style/i.test(data)
                && !untrack(() => hasDisplayScripts(char, renderContext.scriptContext))) {
                native = await renderDisplayNatively({ ...request, context: undefined, character: null }, host, recordStored)
            }
            if (native?.kind !== 'done') native = await renderDisplayNatively(request, host, recordStored)
        }
    }
    if(native?.kind === 'done'){
        let transferred = false
        try {
            if (native.trim) return await trimDisplay(native.html, native.styleHistory)
            if (renderContext.onNativeMarkup) {
                renderContext.onNativeMarkup(native.styles)
                transferred = true
            }
            return native.html
        } finally {
            if (!transferred) native.styles?.cancel()
        }
    }
    const scripted = native?.scripted

    if(scripted){
        firstParsed = scripted.firstParsed
        data = scripted.data
    }
    else if(char){
        // Started before waiting for the record, so a reactive caller still tracks the assets it reads.
        [data] = await Promise.all([parseAdditionalAssets(data, char, additionalAssetMode, {
            ch: chatID
        }, renderContext, !!native), recordStored])
        renderContext.signal?.throwIfAborted()
        firstParsed = data
    }
    else if (recordStored) await recordStored

    if(char && !scripted){
        data = await displayScripts(data)
    }

    renderContext.signal?.throwIfAborted()
    if(firstParsed !== data && char){
        data = await parseAdditionalAssets(data, char, additionalAssetMode, {
            ch: chatID
        }, renderContext, !!native)
        renderContext.signal?.throwIfAborted()
    }

    data = await parseInlayAssets(data ?? '', renderContext.deferredInlays, renderContext.hideAllImages)
    renderContext.signal?.throwIfAborted()

    data = parseThoughtsAndTools(data, renderContext.streamingThoughtMode)

    data = encodeStyle(data)
    if(mode === 'normal' || mode === 'notrim'){
        data = await engine.renderMarkdown(data, renderContext.markdownSettings)
        renderContext.signal?.throwIfAborted()

        if(mode === 'notrim'){
            if(!engine.trimMarkdown) renderContext.onNativeMarkup?.()
            return data
        }
    }
    return trimDisplay(data, /<risu-style\b/i.test(data))
}

// Onboarding HTML can bind clicks and inputs to chat variables. Messages never keep these.
const onboardingVariableBindingAttributes = ['risu-change-var-name', 'risu-change-var-value'] as const

export async function renderOnboardingHTML(
    data:string,
    char:character,
    deferredInlays:DeferredInlayMarkerRegistry,
    evaluate:(text:string) => string | Promise<string>,
    trim:(data:string, context:TrimMarkdownRenderContext) => string | Promise<string>,
){
    data = await parseAdditionalAssets(data ?? '', char, 'normal', { ch: -1 }, { deferredInlays })
    data = await evaluate(data)
    data = await parseInlayAssets(data, deferredInlays)
    data = encodeStyle(data)
    return trim(data, {
        deferredInlays,
        variableBindingAttributes: onboardingVariableBindingAttributes,
    })
}
