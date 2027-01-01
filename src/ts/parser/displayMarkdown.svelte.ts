import { untrack } from 'svelte'
import { language } from 'src/lang'
import { CbsHistoryAccessError } from '../cbsHistoryAccess'
import { beginDisplayWork, displayRecoveryTarget } from '../displayRecovery.svelte'
import { getFileImageSource } from '../globalApi.svelte'
import { supportsImageReservation } from '../process/files/imageGeometryRender'
import { DeferredInlayMarkerRegistry } from '../process/files/inlayRenderSource'
import { nextDisplayListenerOrder } from '../process/luaDisplayTimeouts'
import { hasDisplayScripts, staticImageRules } from '../process/nativeDisplayScripts'
import { processScriptFull, type ProcessScriptCaptureContext } from '../process/scripts'
import { DisplayReadRecord, recordChatVariableReads } from '../process/scriptVariableReads'
import type { BoundedLiveChatParserProjection, PreparedDisplaySource } from '../selectedConversationLiveParserProjection'
import { getCurrentCharacter, type character, type StreamingThoughtMode } from '../storage/database.svelte'
import { DBState } from '../stores.svelte'
import { findCharacterbyId, getUserIcon } from '../util'
import { getAssetDistance, resolveAdditionalAsset, resolveEmotionAsset, type AssetLookupIndex } from './assetLookup'
import { hasCbsSyntax } from './cbsSyntax'
import { assetLookupFor, assetRegex, getFileSrcCached, imageCBS, nativeInlaySources, parseAdditionalAssets, parseInlayAssets } from './displayAssets.svelte'
import { displayContextFor, displayPluginModel } from './displayContext'
import { encodeStyle, type PreparedDisplayStyles, type TrimMarkdownRenderContext } from './displaySink'
import { prepareDisplayNatively, renderDisplayNatively, type NativeDisplayContext, type NativeDisplayHost, type NativeDisplayMode, type NativeDisplayRequest,
    type NativeDisplayResult, type NativeDisplayStyles } from './nativeDisplayRender'
import { routesDisplayNatively } from './nativeDisplayRouting'
import type { HiddenImageColors } from './hideImages'
import type { CbsConditions, MarkdownRenderSettings, simpleCharacterArgument } from './parserText'
import { getStreamingThoughtPreview, renderStreamingThoughtPreview } from './streamingThoughtPreview'
import { replaceThoughtBlocks } from './thoughts'

export interface InlinePicture {
    inputs: readonly unknown[]
    html: string
}

export interface ParseMarkdownRenderContext {
    streamingThoughtMode?: StreamingThoughtMode
    signal?: AbortSignal
    deferredInlays?: DeferredInlayMarkerRegistry
    moduleAssets?: readonly (readonly string[])[]
    assetWidth?: number
    hideAllImages?: boolean
    /** Colors of the hidden image placeholder. The current color scheme when missing. */
    hiddenImageColors?: HiddenImageColors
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
    inlinePicture?: { previous?: InlinePicture, remember(picture: InlinePicture): void }
    /** A live pass may change chat state even when a later render step fails. */
    onLiveScripts?: () => void
    /** Finish the original Markdown on a translation miss without running scripts or style CBS again. */
    onUntranslated?: (format: () => Promise<string>, styles?: PreparedDisplayStyles) => void
    /** When the view asked for this render, from `nextDisplayListenerOrder`. */
    displayRequestOrder?: number
}

function openThoughtDepth(data: string): number {
    let depth = 0
    for (const [tag] of data.matchAll(/<\/?Thoughts>/g)) {
        depth = tag === '<Thoughts>' ? depth + 1 : Math.max(0, depth - 1)
    }
    return depth
}

function parseThoughtsAndTools(
    data: string,
    thoughtMode: StreamingThoughtMode = 'off',
) {
    if (thoughtMode === 'recent') {
        const preview = getStreamingThoughtPreview(data)
        if (preview) data = renderStreamingThoughtPreview(preview, language.cot)
    }
    const collapsed = thoughtMode === 'collapsed'
    // A block that is still being streamed runs to the end of the text.
    if (collapsed) data += '</Thoughts>'.repeat(openThoughtDepth(data))
    const result = replaceThoughtBlocks(data, (content) =>
        `<details data-risu-thought${collapsed ? ' data-risu-streaming-thought' : ''}><summary>${language.cot}</summary>${content}</details>`)
    return result.replace(
        /<tool_call>(.+?)<\/tool_call>/gms,
        (full, txt: string) => {
            return `<div class="x-risu-tool-call">🛠️ ${language.toolCalled.replace('{{tool}}', txt.split('\uf100')?.[1] ?? 'unknown')}</div>\n\n`
        },
    )
}

/**
 * Whether the first asset pass reads the media matching settings before it waits, which a reactive caller of the TS
 * stages tracks: it does for a tag it neither hides nor resolves as an emotion or a source image.
 */
function readsMediaFindings(
    data:string,
    char:simpleCharacterArgument|character|undefined,
    renderContext:ParseMarkdownRenderContext,
): boolean {
    if (!char || !$effect.tracking()) return false
    for (const [, type, name] of data.matchAll(assetRegex)) {
        const hidden = renderContext.hideAllImages && imageCBS.includes(type)
        const sourceImage = type === 'source' && ['char', 'user'].includes(name.toLocaleLowerCase())
        if (!hidden && type !== 'emotion' && !sourceImage) return true
    }
    return false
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

/**
 * `evaluate` runs the CBS in the page, where the page has a CBS engine. It throws `CbsHistoryAccessError` where the page
 * does not have the messages.
 */
export async function prepareDisplaySource(
    projection: BoundedLiveChatParserProjection, source: string, markup: boolean, signal: AbortSignal | undefined,
    evaluate?: (cbsConditions: CbsConditions) => string,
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
    if (!evaluate) return { source, text: source, reads, failed: true }
    try {
        return { source, text: untrack(() => evaluate(cbsConditions)), reads }
    } catch (error) {
        if (!(error instanceof CbsHistoryAccessError)) throw error
        return { source, text: source, reads, failed: true }
    }
}

/** What the native display render reads before the host answers anything, as the TS stages read it. */
function nativeDisplayRequest(
    data:string,
    char:simpleCharacterArgument|character|undefined,
    mode:NativeDisplayMode,
    chatID:number,
    renderContext:ParseMarkdownRenderContext,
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
        hideAllImages: renderContext.hideAllImages ?? false,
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

function pictureInputs(request: NativeDisplayRequest, char: simpleCharacterArgument | character, render: ParseMarkdownRenderContext) {
    const { context, character, text, quotes, labels } = request
    if (!context?.chatId || context.transient || !character || !render.scriptContext || !render.parserProjection
        || request.mode !== 'notrim' || request.hideAllImages || request.thoughtMode !== 'off'
        || hasCbsSyntax(text) || /[{}]|<(?:risu-)?style/i.test(text)) return
    const rules = staticImageRules(char, render.scriptContext)
    if (!rules) return
    // Hold scalar values only. A projection or reactive character can keep an entire chat alive.
    const key = [text, context.characterId, context.conversationId, context.index, context.chatId, context.presetId,
        context.message?.role, character.assetWidth, request.imageReservation, labels.cot, labels.toolCalled, labels.error,
        quotes.customQuotes, quotes.unformatQuotes, quotes.blockquoteStyling, quotes.customQuotesData?.length,
        ...(quotes.customQuotesData ?? [])].concat(rules)
    return { key, rules }
}

/** The answers parseAdditionalAssets, parseInlayAssets and the scripts give the TS stages. */
function nativeDisplayHost(
    char:simpleCharacterArgument|character|undefined,
    scripts:NativeDisplayHost['scripts'],
    registry:DeferredInlayMarkerRegistry,
    renderContext:ParseMarkdownRenderContext,
    mediaFindings:boolean,
): NativeDisplayHost {
    if (char && $effect.tracking()) assetLookupFor(char, renderContext)
    let assets: AssetLookupIndex | undefined
    const maxDifference = tracked(mediaFindings, () => {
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
        inlays: (ids) => nativeInlaySources(ids, renderContext.hideAllImages === true),
        registry,
        signal: renderContext.signal,
    }
}

/** What the display of a text asks of the engine of its build. */
export interface DisplayEngine {
    /** Markdown with highlighted code. The HTML is not sanitized. `context` is the row of a conversation the text is shown in. */
    renderMarkdown(data: string, settings?: MarkdownRenderSettings, context?: NativeDisplayContext): Promise<string>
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

/** Read before the first await, so a reactive caller renders again when either one changes. */
function readHiddenImageSettings(
    given:Pick<ParseMarkdownRenderContext, 'hideAllImages' | 'hiddenImageColors'> = {},
) {
    const hideAllImages = given.hideAllImages ?? !!DBState.db?.hideAllImages
    return {
        hideAllImages,
        hiddenImageColors: given.hiddenImageColors ?? (hideAllImages ? { ...DBState.db?.colorScheme } : undefined),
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
        ...readHiddenImageSettings(renderContext),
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
            hiddenImageColors: renderContext.hiddenImageColors,
            // This output is the translation input and cache key, so it keeps the short placeholder path.
            themeHiddenImages: mode !== 'pretranslate',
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
            renderContext.onUntranslated(() => engine.renderMarkdown(data, settings, shownIn), captureStyles)
        }
        return trimmed
    }

    // A message the app core declines renders here, from the script result once the scripts have run.
    let native: NativeDisplayResult | null = null
    let shownIn: NativeDisplayContext | undefined
    let inputs: ReturnType<typeof pictureInputs>
    if (routesDisplayNatively(data)) {
        const mediaFindings = readsMediaFindings(data, char, renderContext)
        const request = nativeDisplayRequest(data, char, mode, chatID, renderContext, cbsConditions)
        shownIn = request.context
        nativeHistory ||= !!shownIn
        if (!renderContext.parserProjection?.liveDelivery || request.context?.live) {
            const { context } = request
            const host = nativeDisplayHost(char, displayScripts, renderContext.deferredInlays!, renderContext, mediaFindings)
            const picture = renderContext.inlinePicture
            if (char && picture) {
                inputs = untrack(() => pictureInputs(request, char, renderContext))
                if (inputs) host.onDynamicContent = () => { inputs = undefined }
                const previous = picture.previous
                if (inputs && previous && inputs.key.length === previous.inputs.length && inputs.key.every((value, index) => value === previous.inputs[index])) {
                    if (recordStored) await recordStored
                    renderContext.signal?.throwIfAborted()
                    picture.remember(previous)
                    renderContext.onNativeMarkup?.()
                    return previous.html
                }
            }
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
            if (inputs && !native.styles && !native.styleHistory
                && !renderContext.deferredInlays?.hasAssetImages && renderContext.deferredInlays?.nextSlot === 0
                && native.html.includes('data:image/') && !/<risu-style\b/i.test(native.html)
                && !inputs.rules.some(value => typeof value === 'string' && /[{}]|<(?:user|char|bot)>/i.test(value))) {
                renderContext.inlinePicture?.remember({ inputs: inputs.key, html: native.html })
            }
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
        data = await engine.renderMarkdown(data, renderContext.markdownSettings, shownIn)
        renderContext.signal?.throwIfAborted()

        if(mode === 'notrim'){
            if(!engine.trimMarkdown) renderContext.onNativeMarkup?.()
            return data
        }
    }
    return trimDisplay(data, /<risu-style\b/i.test(data))
}

// Onboarding HTML can bind clicks and inputs to chat variables. Messages never keep these.
const onboardingVariableBindingAttributes = ['risu-change-var-name', 'risu-change-var-value', 'risu-change-var-mode', 'risu-onboarding-action'] as const

export async function renderOnboardingHTML(
    data:string,
    char:character,
    deferredInlays:DeferredInlayMarkerRegistry,
    evaluate:(text:string) => string | Promise<string>,
    trim:(data:string, context:TrimMarkdownRenderContext) => string | Promise<string>,
    getChatVar?:(key:string) => string,
){
    const hiddenImages = readHiddenImageSettings()
    data = await parseAdditionalAssets(data ?? '', char, 'normal', { ch: -1 }, { deferredInlays, ...hiddenImages })
    data = await evaluate(data)
    data = await parseInlayAssets(data, deferredInlays, hiddenImages.hideAllImages)
    data = encodeStyle(data)
    return trim(data, {
        ...hiddenImages,
        deferredInlays,
        getChatVar,
        variableBindingAttributes: onboardingVariableBindingAttributes,
    })
}
