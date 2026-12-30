import { invoke } from '@tauri-apps/api/core'
import type { LanguageFn } from 'highlight.js'
import hljs from 'highlight.js/lib/core'
import katex from 'katex'
import { appVer } from '../appVersion'
import type { BoundedLiveChatParserProjection } from '../selectedConversationLiveParserProjection'
import { isMetadataOnlySelectedConversation } from '../storage/selectedConversationLifecycle'
import { getHistoryMessage, resolveHistoryWindowChat } from '../process/historyWindowIndex'
import { localTimeZone } from '../process/localTimeZone'
import type { LLMModel } from '../model/types'
import type { character, Message } from '../storage/database.svelte'
import type { CapturedDisplayHistory, DisplayHistory, DisplayHistoryReads, DisplayHistorySource } from './displayHistory'
import type { CbsConditions, ParseMarkdownRenderContext, simpleCharacterArgument } from './parser.svelte'
import { caseUnicode } from '../process/caseUnicode'
import type { DeferredInlayMarkerRegistry, InlayRenderSource } from '../process/files/inlayRenderSource'
import { graphemeSegmenterUnicode } from './streamingThoughtPreview'
import { read, wire, type WireText } from '../wireText'

export { read, wire, type WireText }

export function wireOrNull(value: string | null | undefined): WireText | null {
    return value === null || value === undefined ? null : wire(value)
}

type DisplayStyle<T> = { css: T } | { fallback: T } | { decoded: T }
export type NativeStyleTable = DisplayStyle<string>[]
export interface NativeDisplayStyles {
    resolve(payloads: string[], returnCssError: boolean): Promise<{ styles: NativeStyleTable, reads: string[], untracked: boolean }>
    cancel(): void
}

function readStyle(entry: DisplayStyle<WireText>): DisplayStyle<string> {
    if ('css' in entry) return { css: read(entry.css) }
    if ('fallback' in entry) return { fallback: read(entry.fallback) }
    return { decoded: read(entry.decoded) }
}

/** A detached render can share the decoded payload. The caller evaluates any CBS for each surviving element. */
export async function nativeDisplayStyles(payloads: string[], returnCssError: boolean): Promise<NativeStyleTable | undefined> {
    const keys = [...new Set(payloads)]
    try {
        const entries = await renderCommand<DisplayStyle<WireText>[] | null>('render_display_styles', {
            payloads: keys.map(wire), returnCssError,
        })
        if (entries?.length !== keys.length) return
        const table = new Map(keys.map((key, i) => [key, readStyle(entries[i])]))
        return payloads.map(key => table.get(key)!)
    } catch {
        return
    }
}

function cancelSession(session: number) {
    void invoke('render_display_cancel', { session }).catch(() => {})
}

function pendingStyles(session: number, captured?: CapturedDisplayHistory, signal?: AbortSignal): NativeDisplayStyles {
    let pending = true
    function cancel() {
        if (!pending) return
        pending = false
        signal?.removeEventListener('abort', cancel)
        cancelSession(session)
    }
    signal?.addEventListener('abort', cancel, { once: true })
    return {
        cancel,
        async resolve(payloads, returnCssError) {
            if (!pending) throw new Error('Display style session closed')
            try {
                const request = renderCommand<{ styles?: DisplayStyle<WireText>[], reads: WireText[], untracked: boolean, history?: DisplayHistoryReads } | null>(
                    'render_display_styles', { session, payloads: payloads.map(wire), returnCssError }, signal)
                const result = await (captured ? request.catch(() => null) : request)
                signal?.throwIfAborted()
                if (result?.styles?.length !== payloads.length) {
                    if (!captured) throw new Error('Display style rendering failed')
                    // The row still shows, without the styles that could not be read.
                    captured.read({ all: true })
                    return { styles: payloads.map(() => ({ fallback: '' })), reads: [], untracked: true }
                }
                pending = false
                signal?.removeEventListener('abort', cancel)
                captured?.read(result.history)
                return { styles: result.styles.map(readStyle), reads: result.reads.map(read), untracked: result.untracked }
            } finally {
                cancel()
            }
        },
    }
}

export interface NativeDisplayContext {
    characterId: string
    conversationId: string
    presetId?: string
    index: number
    /** Undefined for a greeting, and for a row the view knows only by its index. */
    message?: Readonly<Message>
    chatId?: string
    transient?: Message
    live?: BoundedLiveChatParserProjection['liveDelivery']
    followedReply?: BoundedLiveChatParserProjection['followedReply']
    scriptstate?: Record<string, unknown>
    currentTime?: number
    messageTimestamp?: number
    history: DisplayHistorySource
}

export function nativeDisplayContext(
    char: character | simpleCharacterArgument | undefined,
    index: number,
    context: ParseMarkdownRenderContext,
    conditions: CbsConditions,
    selected: character | undefined,
    preset: () => string | undefined,
    openHistory: (characterId: string, conversationId: string) => DisplayHistorySource,
): NativeDisplayContext | undefined {
    const parser = context.scriptContext?.parserContext
    if (context.scriptContext && !parser?.displayHistory) return
    const owner = parser?.character ?? selected
    if (!char || owner?.chaId !== char.chaId || !Number.isSafeInteger(index) || index < -1) return
    const chat = parser ? owner.chats[owner.chatPage] : resolveHistoryWindowChat(owner.chats?.[owner.chatPage])
    if (!chat?.id) return
    // Its messages cannot be read here. Only the store knows them.
    const unloaded = isMetadataOnlySelectedConversation(chat)
    if (!unloaded && !chat.message) return
    const projection = context.parserProjection
    if (projection && (projection.characterId !== char.chaId || projection.conversationId !== chat.id || projection.chatID !== index)) return
    const message = index < 0 ? undefined : projection ? projection.messages[projection.projectedChatID]
        : unloaded ? undefined : parser ? chat.message[context.projectedChatID ?? index] : getHistoryMessage(chat, index)
    if (index >= 0 && !message && !projection && !unloaded) return
    if (message && conditions.chatRole && conditions.chatRole !== message.role) return
    if (index < 0 && conditions.chatRole && conditions.chatRole !== 'char') return
    if (conditions.firstmsg != null && conditions.firstmsg !== (index < 0)) return
    const transient = context.scriptContext?.transientReply ? message : undefined
    const { chaId: characterId } = char
    const history = parser?.displayHistory ?? openHistory(characterId, chat.id)
    // Listeners write to the open conversation. A projection holds the variables from when it was made.
    const live = history.pass !== 'detached' && selected?.chaId === characterId
        ? selected.chats.find(({ id }) => id === chat.id) : undefined
    return {
        characterId, conversationId: chat.id, presetId: preset(), index, message, chatId: message?.chatId, transient,
        live: transient ? projection?.liveDelivery : undefined,
        followedReply: transient ? projection?.followedReply : undefined,
        scriptstate: (live ?? chat).scriptstate,
        currentTime: parser?.currentTime,
        messageTimestamp: message?.time,
        history,
    }
}

type ScriptReply = { text: string, variables: [string, string | null][] }
/** The last value a listener left in a chat variable. */
export type NativeDisplayVariable = { name: string, value?: unknown }
type ScriptResult<T> = {
    text: T
    edits: { index: number, data: T }[]
    emotions: [T, T][]
    reads: T[]
    untracked: boolean
    variables?: { name: T, value?: unknown }[]
    /** The page replaces the names of dynamic assets in the text. */
    dynamicAssets?: boolean
    /** What the app core has no display support for and left out. */
    skipped?: string[]
    timedOut?: boolean
    /** A regex script went past a limit and was left out. */
    regexTimedOut?: boolean
}

export type NativeDisplayRunner = Pick<NativeDisplayContext, 'characterId' | 'conversationId' | 'index' | 'message' | 'history'> & ((input: {
    live: boolean
    scripts: { regexExcluded: boolean, displayRecovery: boolean, pluginEditDisplay: number }
    previousId?: string | null
    scriptstate?: Record<string, unknown>
    /** When the view asked for this display, in epoch milliseconds. */
    requestedAt?: number
    /** Keeps what the listeners wrote so far, before a page script runs. */
    commit(variables: NativeDisplayVariable[]): void
    avatar(owner: 'character' | 'persona'): Promise<string>
    plugin(text: string): Promise<ScriptReply>
}) => Promise<ScriptResult<string> | null>)

export type NativeScriptStep = { kind: 'plugin', text: WireText, variables?: { name: WireText, value?: unknown }[] }
    | { kind: 'avatar', avatar: 'character' | 'persona' }
    | ({ kind: 'done', history?: DisplayHistoryReads } & ScriptResult<WireText>)

const readVariables = (variables: { name: WireText, value?: unknown }[] = []): NativeDisplayVariable[] =>
    variables.map(({ name, value }) => ({ name: read(name), value }))

/** Answers the steps of the display scripts until they are done, or until `resume` returns null. */
export async function answerScriptSteps(
    step: NativeScriptStep | null, { commit, avatar, plugin }: Parameters<NativeDisplayRunner>[0], captured: CapturedDisplayHistory,
    resume: (reply: Record<string, unknown>) => Promise<NativeScriptStep | null>, signal?: AbortSignal,
): Promise<ScriptResult<string> | null> {
    while (step) {
        signal?.throwIfAborted()
        if (step.kind === 'done') {
            captured.read(step.history)
            return {
                text: read(step.text),
                edits: step.edits.map(({ index, data }) => ({ index, data: read(data) })),
                emotions: step.emotions.map(([key, value]) => [read(key), read(value)]),
                reads: step.reads.map(read),
                untracked: step.untracked,
                variables: readVariables(step.variables),
                dynamicAssets: step.dynamicAssets,
                skipped: step.skipped,
                timedOut: step.timedOut,
                regexTimedOut: step.regexTimedOut,
            }
        }
        let reply: Record<string, unknown>
        if (step.kind === 'avatar') {
            const value = await avatar(step.avatar).then(text => ({ text: wire(text) }), error => ({ error: wire(String(error?.message ?? error)) }))
            reply = { kind: step.kind, ...value }
        } else {
            commit(readVariables(step.variables))
            const result = await plugin(read(step.text))
            reply = {
                kind: step.kind, text: wire(result.text),
                variables: result.variables.map(([name, value]) => [wire(name), wireOrNull(value)]),
            }
        }
        signal?.throwIfAborted()
        step = await resume(reply)
    }
    return null
}

export type NativeDisplayMode = 'normal' | 'back' | 'pretranslate' | 'notrim'

/** What `parseMarkdownForDisplay` reads for one render, before the host answers anything. */
export interface NativeDisplayRequest {
    text: string
    mode: NativeDisplayMode
    context?: NativeDisplayContext
    character: {
        assetWidth: number | null
        chatId: number
        chaId: string
        characterImage: string | null
        userImage: string | null
        /** No character is selected and the render context holds no image source, so TS throws on a `source` tag. */
        sourcesThrow: boolean
    } | null
    hideAllImages: boolean
    imageReservation: boolean
    thoughtMode: 'off' | 'recent' | 'collapsed'
    labels: { cot: string, toolCalled: string, error: string }
    quotes: {
        customQuotes: boolean
        customQuotesData: readonly string[] | null
        unformatQuotes: boolean
        blockquoteStyling: boolean
    }
}

/** The app's answers to the render's requests. */
export interface NativeDisplayHost {
    assetMaxDifference?: number
    pluginModel?: LLMModel
    onDynamicContent?(): void
    /** `resolveEmotionAsset` for `emotion`, `resolveAdditionalAsset` for the other tags. */
    lookup(tag: string, name: string): { srcPaths: string[], ext?: string } | null | undefined
    /** The URL of an asset path; for an `image` request, the image source when there is one. */
    url(path: string, image: boolean): Promise<string>
    /** The `editdisplay` scripts on `text`. */
    scripts(text: string, nativeDisplay?: NativeDisplayRunner): Promise<string>
    inlays(ids: string[]): Promise<ReadonlyMap<string, InlayRenderSource | null>>
    registry: DeferredInlayMarkerRegistry
    signal?: AbortSignal
}

export type NativeDisplayResult =
    | { kind: 'done', html: string, trim: boolean, styleHistory: boolean, styles?: NativeDisplayStyles }
    /** The page renders the message in TS, from `scripted` when the scripts already ran. */
    | { kind: 'declined', reason: string, scripted: { firstParsed: string, data: string } | null }

type Step =
    | { kind: 'assetLookups', pass: number, lookups: { tag: string, name: WireText }[] }
    | { kind: 'assetUrls', pass: number, requests: { path: WireText, image: boolean }[] }
    | { kind: 'scripts', text: WireText }
    | { kind: 'inlays', ids: WireText[] }
    | { kind: 'math', tex: WireText[] }
    | { kind: 'highlights', blocks: { language: string, code: WireText }[] }
    | { kind: 'done', html: WireText, registrations: { slot: number, id: WireText }[], trim: boolean, styleHistory: boolean }

type Response = { session: number | null, step: Step | { kind: 'scriptStep', value: NativeScriptStep } } | { declined: string } | { failed: string }
type CompletedScripts = Extract<NativeScriptStep, { kind: 'done' }>
type Continued = { script: Omit<CompletedScripts, 'text'> & { text?: WireText }, response: Response }

// Hold one epoch for this document, including requests that reach the native queue after a reload.
let epoch: Promise<number> | undefined
function rendererEpoch() {
    return epoch ??= Promise.resolve().then(() => invoke<number>('render_display_epoch')).catch(error => {
        epoch = undefined
        throw error
    })
}

// Each active command reserves 64 MiB. Leave room in the 256 MiB pool for paused sessions.
// Release before calling a host, which may itself render a row.
let active = 0
const waiting: (() => void)[] = []
async function renderCommand<T>(command: string, args: Record<string, unknown>, signal?: AbortSignal): Promise<T> {
    if (active < 3) active++
    else await new Promise<void>(resolve => waiting.push(resolve))
    try {
        signal?.throwIfAborted()
        return await invoke<T>(command, args)
    } finally {
        const next = waiting.shift()
        if (next) next()
        else active--
    }
}

function pluginModelInfo(model?: LLMModel) {
    if (!model) return
    const { id, name, shortName, internalID, format, provider, tokenizer, flags } = model
    return { id, name, shortName, internalID, format, provider, tokenizer, flags }
}

export function displayHost(currentTime = Date.now(), timestamp?: number, pluginModel?: LLMModel) {
    const messageDate = timestamp && Number.isFinite(timestamp) ? new Date(timestamp) : undefined
    return {
        viewportWidth: window.innerWidth, viewportHeight: window.innerHeight, browserLanguage: navigator.language,
        appVersion: appVer, tauri: true, currentTime, timeZone: localTimeZone(currentTime),
        pluginModel: pluginModelInfo(pluginModel),
        messageTime: messageDate && { timestamp, date: messageDate.toLocaleDateString(), time: messageDate.toLocaleTimeString() },
    }
}

export const js = { caseUnicode: caseUnicode(), segmenter: graphemeSegmenterUnicode() }

// The languages renderHighlightableMarkdown loads, under the names it registers them by.
const highlightLanguages: Record<string, () => Promise<{ default: LanguageFn }>> = {
    bash: () => import('highlight.js/lib/languages/bash'),
    cpp: () => import('highlight.js/lib/languages/cpp'),
    csharp: () => import('highlight.js/lib/languages/csharp'),
    css: () => import('highlight.js/lib/languages/css'),
    dart: () => import('highlight.js/lib/languages/dart'),
    xml: () => import('highlight.js/lib/languages/xml'),
    java: () => import('highlight.js/lib/languages/java'),
    javascript: () => import('highlight.js/lib/languages/javascript'),
    json: () => import('highlight.js/lib/languages/json'),
    lua: () => import('highlight.js/lib/languages/lua'),
    markdown: () => import('highlight.js/lib/languages/markdown'),
    python: () => import('highlight.js/lib/languages/python'),
    rust: () => import('highlight.js/lib/languages/rust'),
    shell: () => import('highlight.js/lib/languages/shell'),
    typescript: () => import('highlight.js/lib/languages/typescript'),
    plaintext: () => import('highlight.js/lib/languages/plaintext'),
    yaml: () => import('highlight.js/lib/languages/yaml'),
}

/** The KaTeX result of a formula, or null when it does not parse. */
export function renderMath(tex: string): string | null {
    try {
        return katex.renderToString(tex, { displayMode: false, throwOnError: true, output: 'mathml' })
    } catch (error) {
        console.error('KaTeX render error:', error)
        return null
    }
}

export async function highlight(language: string, code: string): Promise<string | null> {
    try {
        if (!hljs.getLanguage(language)) {
            const load = highlightLanguages[language]
            if (!load) return null
            hljs.registerLanguage(language, (await load()).default)
        }
        return hljs.highlight(code, { language, ignoreIllegals: true }).value
    } catch {
        return null
    }
}

/**
 * `history` for this row. A detached reply that takes the last message's place is read after the messages before it, and one
 * that stored messages follow is an unsaved message among them.
 */
function wireHistory({ transient, live, followedReply, index }: NativeDisplayContext, { revision, totalMessages, edits, lease }: DisplayHistory) {
    if (followedReply) {
        const { replaces } = followedReply
        return {
            revision, totalMessages: replaces ? totalMessages : totalMessages + 1, lease,
            edits: [...edits, { start: index, deleteCount: replaces ? 1 : 0, messages: [transient!] }],
        }
    }
    const replaces = transient && !live && index === totalMessages - 1
    return {
        revision, totalMessages: replaces ? index : totalMessages, lease,
        edits: replaces ? [...edits, { start: index, deleteCount: 1, messages: [] }] : edits,
    }
}

export function wireContext(source: NativeDisplayContext, history: DisplayHistory) {
    const { characterId, conversationId, presetId, index, chatId, transient, live, followedReply, scriptstate } = source
    const { revision, totalMessages, edits, lease } = wireHistory(source, history)
    return {
        characterId, conversationId, presetId, index, chatId, scriptstate, revision, totalMessages, nativeHistory: { edits, lease },
        ...(live ? { live } : { transient: followedReply ? undefined : transient }),
    }
}

// Omit the text only when the native delivery already contains this exact input.
function displayText(context: NativeDisplayContext | undefined, text: string) {
    return context?.live && context.transient?.data === text ? {} : { text: wire(text) }
}

function checkDelivery(context: NativeDisplayContext | undefined, reason: string) {
    if (context?.live && reason === 'display-live') throw new DOMException('Live display superseded', 'AbortError')
}

// The conversation moved on, or the app core had no room, before the pass did anything. Asked again, it can succeed.
const races = new Set(['display-stale', 'display-edits', 'revision', 'display-memory', 'display-session', 'display-history'])

/** Waits before asking again after a decline, or returns false when asking again is of no use. */
export async function asksAgain(reason: string, attempt: number, signal?: AbortSignal): Promise<boolean> {
    if (!races.has(reason) || attempt >= (reason === 'display-memory' ? 10 : 5)) return false
    await new Promise(resolve => setTimeout(resolve, Math.min(500, 20 * 2 ** attempt)))
    signal?.throwIfAborted()
    return true
}

/** Tells the user that a text stays without its scripts when `reason` says that the app core had no room for them. */
export async function noticeNoRoom(reason: string, context: Pick<NativeDisplayContext, 'characterId' | 'conversationId'> | undefined): Promise<void> {
    if (!context || (reason !== 'display-memory' && reason !== 'budget')) return
    const { noticeDisplayScriptsLeftOut } = await import('../process/scriptTimeoutNotice')
    noticeDisplayScriptsLeftOut(context.characterId, context.conversationId)
}

type PreparedText<T> = { text: T, reads: T[], untracked: boolean }

/** The CBS of `source`, a message's text or markup around it, or of the reply that `context` delivers. */
export async function prepareDisplayNatively(
    context: NativeDisplayContext, pluginModel?: LLMModel, signal?: AbortSignal, source?: { text: string, markup: boolean },
): Promise<PreparedText<string> | null> {
    signal?.throwIfAborted()
    if (!context.live && !source) return null
    const epoch = await rendererEpoch().catch(() => null)
    signal?.throwIfAborted()
    if (epoch == null || !Number.isSafeInteger(epoch)) return null
    for (let attempt = 0; ; attempt++) {
        const captured = context.history.capture() ?? await context.history.settle(signal)
        if (!captured) return null
        const result = await renderCommand<PreparedText<WireText> & { history?: DisplayHistoryReads } | { declined: string } | { failed: string }>(
            'render_display_prepare', { request: {
                epoch, context: wireContext(context, captured.history),
                host: displayHost(context.currentTime, context.messageTimestamp, pluginModel),
                ...(source && { text: wire(source.text) }), markup: source?.markup ?? false,
            } }, signal,
        ).catch(() => null)
        signal?.throwIfAborted()
        if (result && 'text' in result) {
            captured.read(result.history)
            return { text: read(result.text), reads: result.reads.map(read), untracked: result.untracked }
        }
        const reason = !result ? 'invoke' : 'declined' in result ? result.declined : result.failed
        checkDelivery(context, reason)
        if (!await asksAgain(reason, attempt, signal)) {
            captured.read({ all: true })
            await noticeNoRoom(reason, context)
            return null
        }
    }
}

function wireRequest(request: NativeDisplayRequest, firstSlot: number | null, epoch: number, history?: DisplayHistory, assetMaxDifference?: number) {
    const { character, quotes } = request
    return {
        ...displayText(request.context, request.text),
        mode: request.mode,
        character: character && {
            assetWidth: character.assetWidth,
            chatId: character.chatId,
            chaId: wire(character.chaId),
            characterImage: wireOrNull(character.characterImage),
            userImage: wireOrNull(character.userImage),
            sourcesThrow: character.sourcesThrow,
        },
        hideAllImages: request.hideAllImages,
        firstSlot,
        imageReservation: request.imageReservation,
        thoughtMode: request.thoughtMode,
        cot: wire(request.labels.cot),
        toolCalled: wire(request.labels.toolCalled),
        error: wire(request.labels.error),
        quotes: {
            customQuotes: quotes.customQuotes,
            customQuotesData: quotes.customQuotesData?.map(wire) ?? null,
            unformatQuotes: quotes.unformatQuotes,
            blockquoteStyling: quotes.blockquoteStyling,
        },
        js, epoch, context: request.context && history ? {
            ...wireContext(request.context, history), assetMaxDifference, legacyMediaFindings: assetMaxDifference === -1,
        } : undefined,
    }
}

/**
 * `parseMarkdownForDisplay` up to `trimMarkdown` in the app core. A row of a conversation is asked for again while the
 * conversation moves on under it, until its scripts have run.
 */
export async function renderDisplayNatively(
    request: NativeDisplayRequest,
    host: NativeDisplayHost,
    ready: Promise<void> | null = null,
): Promise<NativeDisplayResult> {
    const [epoch] = await Promise.all([rendererEpoch().catch(() => null), ready])
    host.signal?.throwIfAborted()
    if (epoch == null || !Number.isSafeInteger(epoch)) return { kind: 'declined', reason: 'display-session', scripted: null }
    const history = request.context?.history
    if (!history) return renderOnce(request, host, epoch)
    for (let attempt = 0; ; attempt++) {
        const current = history.capture()
        // A delayed save can display the old stored rules until the row is asked for again.
        if (!current) host.onDynamicContent?.()
        const captured = current ?? await history.settle(host.signal)
        if (!captured) return { kind: 'declined', reason: 'display-unsaved', scripted: null }
        const result = await renderOnce(request, host, epoch, captured)
        if (result.kind === 'done' || result.scripted) return result
        if (!await asksAgain(result.reason, attempt, host.signal)) {
            // Any later change can let the row render whole.
            captured.read({ all: true })
            await noticeNoRoom(result.reason, request.context)
            return result
        }
    }
}

/** The render asks for one answer at a time and the host gives it. A decline after the scripts continues from their result. */
async function renderOnce(
    request: NativeDisplayRequest, host: NativeDisplayHost, epoch: number, captured?: CapturedDisplayHistory,
): Promise<NativeDisplayResult> {
    const sources = new Map<string, InlayRenderSource>()
    const firstSlot = host.registry.nextSlot
    let scripted: { firstParsed: string, data: string } | null = null
    let session: number | null = null
    // Ends a pass that is still running, also while a listener holds it.
    const cancel = () => {
        if (session !== null) cancelSession(session)
        session = null
    }
    host.signal?.addEventListener('abort', cancel, { once: true })
    const declined = (reason: string): NativeDisplayResult => ({ kind: 'declined', reason, scripted })
    let continued: Response | undefined
    const call = async (command: string, args: Record<string, unknown>): Promise<Response | null> => {
        const response: Response | Continued | null = continued ?? await renderCommand<Response | Continued>(command, args, host.signal).catch(() => null)
        continued = undefined
        if (!response) return null
        if ('script' in response) {
            const { script, response: next } = response
            if (script.dynamicAssets || (script.text == null && (!('step' in next) || next.step.kind !== 'done'))) {
                throw new Error('Invalid inline picture response')
            }
            // Apply the reads and writes before handing off the markup. A finished render only sent the image in its HTML.
            continued = next
            return { session, step: { kind: 'scriptStep', value: { ...script, text: script.text ?? '' } } }
        }
        if (!('step' in response)) {
            checkDelivery(request.context, 'declined' in response ? response.declined : response.failed)
        }
        return response
    }
    let scriptDecline: { reason: string, started: boolean } | undefined
    const runScripts = async (input: Parameters<NativeDisplayRunner>[0]): Promise<ScriptResult<string> | null> => {
        const { live, scripts, previousId, scriptstate, requestedAt } = input
        // An earlier row can have changed the conversation while this one waited for its turn.
        const current = live ? request.context!.history.capture() : null
        if (live && !current) host.onDynamicContent?.()
        const { history } = current ?? captured!
        const { revision, totalMessages, edits } = request.context?.followedReply ? wireHistory(request.context, history) : history
        let started = false
        const advance = async (reply: Record<string, unknown>) => {
            const response = await call('render_display_resume', { session, reply }) ?? { failed: 'invoke' }
            host.signal?.throwIfAborted()
            if (!('step' in response)) {
                scriptDecline = { reason: 'declined' in response ? response.declined : response.failed, started }
                return null
            }
            if (response.session !== session || response.step.kind !== 'scriptStep') throw new Error('Invalid display script response')
            const step = response.step.value
            if (step.kind !== 'done') started = true
            if (step.kind !== 'done' || step.history || step.untracked || step.reads.length || step.variables?.length
                || step.edits.length || step.emotions.length || step.dynamicAssets || step.skipped?.length
                || step.timedOut || step.regexTimedOut || scripts.displayRecovery || scripts.regexExcluded) host.onDynamicContent?.()
            return step
        }
        const step = await advance({
            kind: 'runScripts', live, scripts, previousId: wireOrNull(previousId), scriptstate, requestedAt, inlineImages: true,
            host: displayHost(request.context?.currentTime, request.context?.messageTimestamp, host.pluginModel),
            ...(current && { history: { revision, totalMessages, edits } }),
        })
        return answerScriptSteps(step, input, current ?? captured!, (value) => advance({ kind: 'scriptReply', value }), host.signal)
    }
    const answer = async (step: Exclude<Step, { kind: 'done' }>) => {
        switch (step.kind) {
            case 'assetLookups':
                return {
                    kind: step.kind,
                    found: step.lookups.map(({ tag, name }) => {
                        const found = host.lookup(tag, read(name))
                        return found ? { srcPaths: found.srcPaths.map(wire), ext: wireOrNull(found.ext) } : null
                    }),
                }
            case 'assetUrls':
                return { kind: step.kind, urls: (await Promise.all(step.requests.map(({ path, image }) => host.url(read(path), image)))).map(wire) }
            case 'scripts': {
                const firstParsed = read(step.text)
                const target = request.context
                const runner = target && Object.assign(runScripts, {
                    characterId: target.characterId, conversationId: target.conversationId, index: target.index,
                    message: target.message, history: target.history,
                })
                const data = await host.scripts(firstParsed, runner)
                // A pass that stopped after a page script ran does not run again. Its input is shown.
                if (!scriptDecline || scriptDecline.started) scripted = { firstParsed, data }
                return continued ? null : { kind: step.kind, ...displayText(target, data) }
            }
            case 'inlays': {
                const found = await host.inlays(step.ids.map(read))
                const inlays = []
                for (const [id, source] of found) {
                    if (!source) continue
                    sources.set(id, source)
                    inlays.push({ id: wire(id), type: source.type, mime: wire(source.mime), width: source.width ?? null, height: source.height ?? null })
                }
                return { kind: step.kind, inlays }
            }
            case 'math':
                return { kind: step.kind, values: step.tex.map((tex) => wireOrNull(renderMath(read(tex)))) }
            case 'highlights': {
                const values = []
                for (const { language, code } of step.blocks) values.push(wireOrNull(await highlight(language, read(code))))
                return { kind: step.kind, values }
            }
        }
    }
    try {
        let response = await call('render_display_start', {
            request: wireRequest(request, firstSlot, epoch, captured?.history, host.assetMaxDifference),
        })
        for (;;) {
            if (response && 'step' in response) session = response.session
            host.signal?.throwIfAborted()
            if (!response) return declined('invoke')
            if (!('step' in response)) return declined('declined' in response ? response.declined : response.failed)
            const step = response.step
            if (step.kind === 'scriptStep') throw new Error('Unexpected display script response')
            if (step.kind === 'done') {
                // The slots are in the HTML, so they must be the ones the registry hands out now, each for an inlay
                // the render was given; the registry takes none of them otherwise.
                const registrations = step.registrations.map(({ slot, id }) => {
                    const key = read(id)
                    return { slot, id: key, source: sources.get(key) }
                })
                if (host.registry.nextSlot !== firstSlot
                    || registrations.some(({ slot, source }, index) => firstSlot === null || slot !== firstSlot + index || !source)) {
                    return declined('display-slots')
                }
                for (const { id, source } of registrations) host.registry.register(id, source!)
                const html = read(step.html)
                const styles = session === null ? undefined : pendingStyles(session, captured, host.signal)
                session = null
                return { kind: 'done', html, trim: step.trim, styleHistory: step.styleHistory, styles }
            }
            if (step.kind !== 'scripts') host.onDynamicContent?.()
            const reply = await answer(step)
            host.signal?.throwIfAborted()
            if (scriptDecline) {
                if (scriptDecline.started) {
                    captured?.read({ all: true })
                    await noticeNoRoom(scriptDecline.reason, request.context)
                }
                return declined(scriptDecline.reason)
            }
            response = await call('render_display_resume', { session, reply })
        }
    } finally {
        host.signal?.removeEventListener('abort', cancel)
        cancel()
    }
}
