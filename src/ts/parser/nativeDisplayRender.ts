import { invoke } from '@tauri-apps/api/core'
import type { LanguageFn } from 'highlight.js'
import hljs from 'highlight.js/lib/core'
import katex from 'katex'
import { appVer } from '../appVersion'
import type { CbsHistoryAccess } from '../cbsHistoryAccess'
import type { BoundedLiveChatParserProjection } from '../selectedConversationLiveParserProjection'
import { isMetadataOnlySelectedConversation } from '../storage/selectedConversationLifecycle'
import { getHistoryMessage, historyLength, resolveHistoryWindowChat } from '../process/historyWindowIndex'
import { displayTimeZone } from '../process/localTimeZone'
import type { LLMModel } from '../model/types'
import type { ActiveConversationSession } from '../storage/activeConversationSession'
import type { character, Message } from '../storage/database.svelte'
import type { CbsConditions, ParseMarkdownRenderContext, simpleCharacterArgument } from './parser.svelte'
import { caseUnicode } from '../process/caseUnicode'
import type { DeferredInlayMarkerRegistry, InlayRenderSource } from '../process/files/inlayRenderSource'
import { graphemeSegmenterUnicode } from './streamingThoughtPreview'

/** A string as the native render takes and returns it: UTF-16 units when it holds an isolated surrogate. */
export type WireText = string | { u: number[] }

const isolatedSurrogate = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/

export function wire(value: string): WireText {
    if (!isolatedSurrogate.test(value)) return value
    const u = new Array<number>(value.length)
    for (let index = 0; index < value.length; index++) u[index] = value.charCodeAt(index)
    return { u }
}

export function read(value: WireText): string {
    if (typeof value === 'string') return value
    let text = ''
    for (let index = 0; index < value.u.length; index += 8192) text += String.fromCharCode(...value.u.slice(index, index + 8192))
    return text
}

export function wireOrNull(value: string | null | undefined): WireText | null {
    return value === null || value === undefined ? null : wire(value)
}

type DisplayStyle<T> = { css: T } | { fallback: T } | { decoded: T }
export type NativeStyleTable = DisplayStyle<string>[]
export interface NativeDisplayStyles {
    resolve(payloads: string[], returnCssError: boolean, history?: CbsHistoryAccess): Promise<{ styles: NativeStyleTable, reads: string[], untracked: boolean }>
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

function preparedHistory(history: CbsHistoryAccess, transientIndex?: number) {
    // Native display supplies the transient row separately from the prepared prefix.
    const prepared: number[] = []
    for (const [index] of history.preparedRows()) {
        if (index !== transientIndex) prepared.push(index)
    }
    return {
        prepared,
        searches: Array.from(history.preparedSearches?.() ?? []),
    }
}

// A style can introduce a history lookup after scripts or translation have produced the markup.
function styleHistory(context?: NativeDisplayContext, history?: CbsHistoryAccess) {
    if (!context?.prepared || context.revision == null || !history) return
    if (history.dependencies.all) return { complete: true }
    const prepared = context.prepared
    const requested = preparedHistory(history, context.transient ? context.index : undefined)
    if (requested.prepared.some(index => index !== context.index && !prepared.includes(index))
        || requested.searches.some(key => !context.searches?.includes(key))) return requested
}

function pendingStyles(session: number, context?: NativeDisplayContext, signal?: AbortSignal): NativeDisplayStyles {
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
        async resolve(payloads, returnCssError, history) {
            if (!pending) throw new Error('Display style session closed')
            try {
                const result = await renderCommand<{ styles: DisplayStyle<WireText>[], reads: WireText[], untracked: boolean } | null>(
                    'render_display_styles', {
                        session, payloads: payloads.map(wire), returnCssError, ...styleHistory(context, history),
                    }, signal)
                signal?.throwIfAborted()
                if (result?.styles.length !== payloads.length) throw new Error('Display style rendering failed')
                pending = false
                signal?.removeEventListener('abort', cancel)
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
    revision?: number
    recordsCurrent?: () => boolean
    totalMessages: number
    index: number
    chatId?: string
    transient?: Message
    live?: BoundedLiveChatParserProjection['liveDelivery']
    scriptstate?: Record<string, unknown>
    prepared?: number[]
    searches?: string[]
    currentTime?: number
    messageTimestamp?: number
    liveVersion?: {
        session: ActiveConversationSession
        contentVersion: number
        wasDirty: boolean
        target?: Message
    }
}

export function nativeDisplayContext(
    char: character | simpleCharacterArgument | undefined,
    index: number,
    context: ParseMarkdownRenderContext,
    conditions: CbsConditions,
    selected: character | undefined,
    preset: () => string | undefined,
    peekSession?: () => ActiveConversationSession | null,
    peekRevision?: (characterId: string, conversationId: string) => number | null,
): NativeDisplayContext | undefined {
    if (!char || selected?.chaId !== char.chaId || !Number.isSafeInteger(index) || index < -1) return
    const projection = context.parserProjection
    if (projection?.pendingHistory || (!projection && context.scriptContext)) return
    const chat = resolveHistoryWindowChat(selected.chats?.[selected.chatPage])
    if (!chat?.id) return
    if (projection) {
        if (projection.characterId !== char.chaId || projection.conversationId !== chat.id || projection.chatID !== index) return
    } else if (isMetadataOnlySelectedConversation(chat) || !chat.message) return
    const message = index < 0 ? undefined : projection ? projection.messages[projection.projectedChatID] : getHistoryMessage(chat, index)
    if (index >= 0 && !message) return
    if (conditions.chatRole && conditions.chatRole !== (message?.role ?? 'char')) return
    if (conditions.firstmsg != null && conditions.firstmsg !== (index < 0)) return
    const parser = projection?.context.parserContext
    const transient = projection?.context.transientReply ? message : undefined
    const live = transient ? projection?.liveDelivery : undefined
    const history = parser?.historyAccess
    const session = !projection ? peekSession?.() : null
    const { chaId: characterId } = char
    const conversationId = chat.id
    const presetId = preset()
    const revision = peekRevision?.(characterId, conversationId)
    return {
        characterId, conversationId, presetId,
        revision: projection?.revision ?? revision ?? undefined,
        recordsCurrent: peekRevision && (() => revision != null && (!projection || projection.revision === revision)
            && preset() === presetId && peekRevision(characterId, conversationId) === revision),
        totalMessages: projection ? projection.totalMessages - (transient && !live?.replaceTail ? 1 : 0) : historyLength(chat),
        index,
        chatId: message?.chatId,
        transient,
        live,
        scriptstate: parser?.character.chats[parser.character.chatPage]?.scriptstate,
        ...(history && !history.dependencies.all ? preparedHistory(history, transient ? index : undefined) : {}),
        currentTime: parser?.currentTime,
        messageTimestamp: message?.time,
        liveVersion: session?.matchesConversation(char.chaId, chat) ? {
            session, contentVersion: session.contentVersion, wasDirty: session.contentVersion > session.persistedVersion, target: message,
        } : undefined,
    }
}

type ScriptReply = { text: string, variables: [string, string | null][] }
type ScriptResult<T> = {
    text: T
    edits: { index: number, data: T }[]
    emotions: [T, T][]
    reads: T[]
    untracked: boolean
}

export type NativeDisplayRunner = Pick<NativeDisplayContext, 'characterId' | 'conversationId' | 'chatId' | 'index' | 'liveVersion' | 'recordsCurrent'> & ((input: {
    live: boolean
    scripts: { regexExcluded: boolean, displayRecovery: boolean, pluginEditDisplay: number }
    previousId?: string | null
    scriptstate?: Record<string, unknown>
    lua(text: string): Promise<ScriptReply>
    plugin(text: string): Promise<ScriptReply>
}) => Promise<ScriptResult<string> | null>)

type ScriptStep = { kind: 'lua' | 'plugin', text: WireText } | ({ kind: 'done' } & ScriptResult<WireText>)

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

type Response = { session: number | null, step: Step | { kind: 'scriptStep', value: ScriptStep } } | { declined: string } | { failed: string }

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

let zone: { year: number, name: string, offsets: ReturnType<typeof displayTimeZone> } | undefined

function pluginModelInfo(model?: LLMModel) {
    if (!model?.id.startsWith('pluginmodel:::')) return
    const { id, name, shortName, internalID, format, provider, tokenizer, flags } = model
    return { id, name, shortName, internalID, format, provider, tokenizer, flags }
}

export function displayHost(currentTime = Date.now(), timestamp?: number, pluginModel?: LLMModel) {
    const messageDate = timestamp && Number.isFinite(timestamp) ? new Date(timestamp) : undefined
    const year = new Date(currentTime).getUTCFullYear()
    const name = Intl.DateTimeFormat().resolvedOptions().timeZone
    if (zone?.year !== year || zone.name !== name) zone = { year, name, offsets: displayTimeZone(year) }
    return {
        viewportWidth: window.innerWidth, viewportHeight: window.innerHeight, browserLanguage: navigator.language,
        appVersion: appVer, tauri: true, currentTime, timeZone: zone.offsets,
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

export function wireContext(source: NativeDisplayContext) {
    // Session identity stays in this document. Time values belong to the script host.
    const { currentTime: _time, messageTimestamp: _timestamp, liveVersion: _version, recordsCurrent: _current,
        transient, live, ...context } = source
    if (live) return { ...context, live }
    return { ...context, transient }
}

// Omit the text only when the native delivery already contains this exact input.
function displayText(context: NativeDisplayContext | undefined, text: string) {
    return context?.live && context.transient?.data === text ? {} : { text: wire(text) }
}

function checkDelivery(context: NativeDisplayContext | undefined, reason: string) {
    if (context?.live && reason === 'display-live') throw new DOMException('Live display superseded', 'AbortError')
}

type PreparedText<T> = { text: T, reads: T[], untracked: boolean }

export async function prepareDisplayNatively(
    context: NativeDisplayContext, pluginModel?: LLMModel, signal?: AbortSignal,
): Promise<PreparedText<string> | null> {
    signal?.throwIfAborted()
    if (!context.live) return null
    const epoch = await rendererEpoch().catch(() => null)
    signal?.throwIfAborted()
    if (epoch == null || !Number.isSafeInteger(epoch) || context.recordsCurrent?.() === false) return null
    const result = await renderCommand<PreparedText<WireText> | { declined: string } | { failed: string }>(
        'render_display_prepare', { request: {
            epoch, context: wireContext(context), host: displayHost(context.currentTime, context.messageTimestamp, pluginModel),
        } }, signal,
    ).catch(() => null)
    signal?.throwIfAborted()
    if (!result) return null
    if (!('text' in result)) {
        checkDelivery(context, 'declined' in result ? result.declined : result.failed)
        return null
    }
    if (context.recordsCurrent?.() === false) throw new DOMException('Live display records changed', 'AbortError')
    return { text: read(result.text), reads: result.reads.map(read), untracked: result.untracked }
}

function wireRequest(request: NativeDisplayRequest, firstSlot: number | null, epoch: number, assetMaxDifference?: number) {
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
        js, epoch, context: request.context ? {
            ...wireContext(request.context), assetMaxDifference, legacyMediaFindings: assetMaxDifference === -1,
        } : undefined,
    }
}

/**
 * `parseMarkdownForDisplay` up to `trimMarkdown` in the app core: the render asks for one answer at a time and the
 * host gives it. After a callback we must finish the script pass or report its failure. A later renderer decline
 * can continue from the completed script result.
 */
export async function renderDisplayNatively(
    request: NativeDisplayRequest,
    host: NativeDisplayHost,
    ready: Promise<void> | null = null,
): Promise<NativeDisplayResult> {
    const sources = new Map<string, InlayRenderSource>()
    const firstSlot = host.registry.nextSlot
    let scripted: { firstParsed: string, data: string } | null = null
    let session: number | null = null
    const declined = (reason: string): NativeDisplayResult => ({ kind: 'declined', reason, scripted })
    const call = async (command: string, args: Record<string, unknown>): Promise<Response | null> => {
        const response = await renderCommand<Response>(command, args, host.signal).catch(() => null)
        if (response && !('step' in response)) {
            checkDelivery(request.context, 'declined' in response ? response.declined : response.failed)
        }
        return response
    }
    const staleAssets = Symbol('display-records-changed')
    let stored = false
    let scriptDecline: string | undefined
    const runScripts = async (input: Parameters<NativeDisplayRunner>[0]): Promise<ScriptResult<string> | null> => {
        const { live, scripts, previousId, scriptstate, lua, plugin } = input
        let reply: Record<string, unknown> = {
            kind: 'runScripts', live, scripts, previousId: wireOrNull(previousId), scriptstate,
            host: displayHost(request.context?.currentTime, request.context?.messageTimestamp, host.pluginModel),
        }
        let started = false
        for (;;) {
            const response = await call('render_display_resume', { session, reply }) ?? { failed: 'invoke' }
            host.signal?.throwIfAborted()
            if (!('step' in response)) {
                const reason = 'declined' in response ? response.declined : response.failed
                if (started) throw new Error(reason)
                scriptDecline = reason
                return null
            }
            if (response.session !== session || response.step.kind !== 'scriptStep') throw new Error('Invalid display script response')
            const step = response.step.value
            if (step.kind === 'done') {
                return {
                    text: read(step.text),
                    edits: step.edits.map(({ index, data }) => ({ index, data: read(data) })),
                    emotions: step.emotions.map(([key, value]) => [read(key), read(value)]),
                    reads: step.reads.map(read),
                    untracked: step.untracked,
                }
            }
            started = true
            const result = await (step.kind === 'lua' ? lua : plugin)(read(step.text))
            host.signal?.throwIfAborted()
            reply = { kind: 'scriptReply', value: {
                kind: step.kind, text: wire(result.text),
                variables: result.variables.map(([name, value]) => [wire(name), wireOrNull(value)]),
            } }
        }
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
                    characterId: target.characterId, conversationId: target.conversationId, chatId: target.chatId, index: target.index,
                    liveVersion: target.liveVersion,
                    recordsCurrent: () => {
                        // Under the script lock, discard a stale first pass before any live effect.
                        if (stored && target.recordsCurrent?.() === false) {
                            stored = false
                            if (firstParsed !== request.text) throw staleAssets
                        }
                        return stored
                    },
                })
                const data = await host.scripts(firstParsed, runner)
                scripted = { firstParsed, data }
                return { kind: step.kind, ...displayText(target, data) }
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
        const [epoch] = await Promise.all([rendererEpoch().catch(() => null), ready])
        host.signal?.throwIfAborted()
        if (epoch == null || !Number.isSafeInteger(epoch)) return declined('display-session')
        stored = request.context?.recordsCurrent?.() !== false
        if (!stored && request.context?.live) return declined('display-records-changed')
        const start = stored ? request : { ...request, context: undefined }
        let response = await call('render_display_start', { request: wireRequest(start, firstSlot, epoch, host.assetMaxDifference) })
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
                const styles = session === null ? undefined : pendingStyles(session, start.context, host.signal)
                session = null
                return { kind: 'done', html, trim: step.trim, styleHistory: step.styleHistory, styles }
            }
            const reply = await answer(step)
            host.signal?.throwIfAborted()
            if (scriptDecline) return declined(scriptDecline)
            response = await call('render_display_resume', { session, reply })
        }
    } catch (error) {
        if (error === staleAssets) return declined('display-records-changed')
        throw error
    } finally {
        if (session !== null) cancelSession(session)
    }
}
