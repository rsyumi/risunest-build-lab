import { invoke } from '@tauri-apps/api/core'
import { untrack } from 'svelte'
import { get } from 'svelte/store'
import { language } from '../../lang'
import { getPageModelInfo } from '../model/modellist'
import {
    answerScriptSteps, asksAgain, displayHost, highlight, js, noticeNoRoom, read, renderMath, wire, wireContext, wireOrNull, type NativeDisplayContext,
    type NativeDisplayRunner, type NativeScriptStep, type WireText,
} from '../parser/nativeDisplayRender'
import type { LLMModel } from '../model/types'
import type { CbsConditions, MarkdownRenderSettings, risuChatParser } from '../parser/parser.svelte'
import { isTauri } from '../platform'
import { selectConversationModules } from '../process/moduleSelection'
import type { ChatVariableReadRecorder } from '../process/scriptVariableReads'
import { getEffectivePresetId, type character, type Chat, type Database, type Message } from '../storage/database.svelte'
import { getStartupExclusions } from '../storage/deviceSettings'
import {
    captureSelectedConversationAuthority, flushPendingDataLocally, peekActiveConversationSession, peekDisplayRecordRevision,
} from '../storage/persistentDataRuntime.svelte'
import { isStartupExcluded } from '../storage/recoveryMode.svelte'
import { CurrentTriggerIdStore, DBState, selectedCharID } from '../stores.svelte'

/**
 * Evaluates text outside a send and outside the chat screen. In the app the core evaluates it against the stored
 * records; the values the page has not saved yet go with the request. The web build runs the TypeScript engine.
 */

/** Records of one evaluation that win over what the store and the page hold. Only the app reads them. */
export interface TextOverrides {
    userName?: string
    personaPrompt?: string
    scriptstate?: Chat['scriptstate']
    /** Replacements applied in order, after the edits the page has not saved yet. A null `deleteCount` is every message from `start` on. */
    messages?: MessageEdit[]
}

export interface MessageEdit { start: number, deleteCount: number | null, messages: readonly Message[] }

/** What a text is evaluated against. Without a `characterId` no character is selected. */
export interface TextTarget {
    /** The settings, character and conversation as the page holds them: the live database or a copy a screen edits. */
    database: Database
    characterId?: string
    conversationId?: string
    presetId?: string
    /** Reads this store revision only, and fails as `stale` once the store has left it. */
    revision?: number
    /** The time that several evaluations share. */
    currentTime?: number
    overrides?: TextOverrides
}

type ParserArguments = NonNullable<Parameters<typeof risuChatParser>[1]>

export interface TextInput {
    text: string
    /** The absolute index of the message the text belongs to. */
    index?: number
    role?: string
    /** The name `{{char}}` shows when no character is selected. */
    charaName?: string
    runVar?: boolean
    rmVar?: boolean
    visualize?: boolean
    conditions?: CbsConditions
    /** Records the chat variables the text reads. */
    reads?: ChatVariableReadRecorder
    /** What only the TypeScript engine needs, such as a prepared history. */
    web?: ParserArguments
}

export interface TextOptions { consistantChar?: boolean, tokenizeAccurate?: boolean }

/** `writes` are the chat variables a `runVar` text sets, to apply in order: each `setChatVar` call on the web, the last value of each variable natively. */
export interface EvaluatedText { text: string, writes: [string, string | null][] }

export type EditProcessInput = Pick<TextInput, 'text' | 'index' | 'conditions'>

export interface EditProcessResult {
    text: string
    /** The `@@inject` edits the caller applies. The web engine has applied its own already. */
    edits: { index: number, data: string }[]
    /** The name and image of each `@@emo` match, for the caller to show. The web engine has recorded its own already. */
    emotions: [string, string][]
}

export interface ActivatedLore {
    depth: number
    pos: string
    prompt: string
    role: 'system' | 'user' | 'assistant'
    order: number
    tokens: number
    priority: number
    source: string
    inject: { operation: 'append' | 'prepend' | 'replace', location: string, param: string, lore: boolean } | null
}

export interface LoreActivation {
    actives: ActivatedLore[]
    matchLog: { prompt: string, source: string, activated: string }[]
}

export type TextFailureCode = 'stale' | 'missing' | 'unsupported' | 'limit' | 'rejected' | 'failed'

export class TextServiceError extends Error {
    constructor(readonly code: TextFailureCode, readonly detail: string | null) {
        super(language.risuNest.textServiceFailed)
    }
}

const webEngine = () => import('./webEngine')

/** The selected conversation. `database` is a copy whose settings a screen edits, when it is not the live one. */
export function selectedTextTarget(database: Database = DBState.db): TextTarget {
    return untrack(() => {
        const character = database.characters?.[get(selectedCharID)]
        return {
            database,
            characterId: character?.chaId,
            conversationId: character?.chats?.[character.chatPage]?.id,
            presetId: getEffectivePresetId(DBState.db),
        }
    })
}

/** `risuChatParser` for each text in order. A later text reads what an earlier `runVar` text wrote. */
export async function evaluateTexts(texts: TextInput[], target = selectedTextTarget(), options: TextOptions = {}): Promise<EvaluatedText[]> {
    if (!texts.length) return []
    if (!isTauri) return (await webEngine()).evaluateTexts(texts, target, options)
    const times = new Map<number, ReturnType<typeof localeTime>>()
    const reply = await withRecords(target, async (records, host) => {
        for (;;) {
            const reply = await command<CbsReply>('text_cbs', {
                target: records, host, consistentChar: options.consistantChar ?? false, tokenizeAccurate: options.tokenizeAccurate ?? false,
                texts: texts.map((input, position) => ({
                    text: wire(input.text), index: input.index, role: wireOrNull(input.role), charaName: wireOrNull(input.charaName),
                    runVar: input.runVar ?? false, rmVar: input.rmVar ?? false, visualize: input.visualize ?? false,
                    ...wireConditions(input.conditions), messageTime: times.get(position),
                })),
            })
            if ('texts' in reply) return reply
            for (const [position, timestamp] of reply.messageTimes) {
                if (times.has(position)) throw new TextServiceError('failed', 'locale-format')
                times.set(position, localeTime(timestamp))
            }
        }
    })
    return reply.texts.map(({ text, writes, reads, untracked }, position) => {
        const recorder = texts[position].reads
        if (recorder) {
            for (const name of reads) recorder.note(read(name))
            if (untracked) recorder.markUntracked()
        }
        return { text: read(text), writes: readWrites(writes) }
    })
}

/** `risuChatParser` for a text that writes no variables. */
export async function evaluateText(text: string, options: Omit<TextInput, 'text' | 'runVar'> & TextOptions & { target?: TextTarget } = {}): Promise<string> {
    const { target, consistantChar, tokenizeAccurate, ...input } = options
    return (await evaluateTexts([{ ...input, text }], target, { consistantChar, tokenizeAccurate }))[0].text
}

/** `processScriptFull(character, text, 'editprocess', index, conditions)`, with the plugin hooks first. */
export async function runEditProcess(input: EditProcessInput, target = selectedTextTarget()): Promise<EditProcessResult> {
    if (!isTauri) return (await webEngine()).runEditProcess(input, target)
    let { text } = input
    const { pluginV2 } = await import('../plugins/plugins.svelte')
    for (const plugin of pluginV2.editprocess) text = await plugin(text) ?? text
    const reply = await runScripts(target, text, { index: input.index, ...wireConditions(input.conditions) })
    return {
        text: read(reply.text),
        edits: reply.edits.map(([index, data]) => ({ index, data: read(data) })),
        emotions: reply.emotions.map(([name, image]) => [read(name), read(image)]),
    }
}

/**
 * `processScriptFull(character, text, 'editdisplay')` for a text that belongs to no message and has no character of its
 * own, such as a translated summary: the `display` triggers of the selected character, the plugin hooks, then the scripts
 * of the preset and the modules. A text of a message uses `displayScriptRunner`.
 */
export async function runEditDisplay(text: string, target = selectedTextTarget(), signal?: AbortSignal): Promise<string> {
    if (!isTauri) return (await webEngine()).runEditDisplay(text, signal)
    const { pluginV2 } = await import('../plugins/plugins.svelte')
    const run = async (text: string, display: 'all' | 'triggers' | 'scripts') => {
        signal?.throwIfAborted()
        const reply = await runScripts(target, text, { display })
        signal?.throwIfAborted()
        return read(reply.text)
    }
    if (!pluginV2.editdisplay.size) return run(text, 'all')
    text = await run(text, 'triggers')
    for (const plugin of pluginV2.editdisplay) {
        text = await plugin(text) ?? text
        signal?.throwIfAborted()
    }
    return run(text, 'scripts')
}

async function runScripts(target: TextTarget, text: string, request: Record<string, unknown>) {
    let messageTime: ReturnType<typeof localeTime> | undefined
    const reply = await withRecords(target, async (records, host) => {
        for (;;) {
            const reply = await command<ScriptsReply>('text_scripts', {
                target: records, host, text: wire(text), ...request,
                regexExcluded: isStartupExcluded('regex', getStartupExclusions()), messageTime,
            })
            if ('text' in reply) return reply
            if (messageTime) throw new TextServiceError('failed', 'locale-format')
            messageTime = localeTime(reply.messageTimes[0][1])
        }
    })
    if (reply.skipped) (await import('../process/scriptTimeoutNotice')).noticeRegexTimeout()
    return reply
}

/**
 * The `nativeDisplay` option that makes `processScriptFull` run the `editdisplay` scripts on `text`, which belongs to the
 * message of `context` but is not its display, such as one translated part of it. Only the app has it. It returns null, and
 * the text stays as it is, when the core cannot run the scripts.
 */
export function displayScriptRunner(text: string, context: NativeDisplayContext, pluginModel?: LLMModel, signal?: AbortSignal): NativeDisplayRunner {
    const { characterId, conversationId, index, message, history } = context
    const run = async (input: Parameters<NativeDisplayRunner>[0]) => {
        const { live, scripts, previousId, scriptstate, requestedAt } = input
        for (let attempt = 0; ; attempt++) {
            const captured = history.capture() ?? await history.settle(signal)
            if (!captured) return null
            let session: number | null = null
            let started = false
            const advance = async (reply: Promise<DisplayReply>) => {
                const { session: waiting, step } = await reply
                session = waiting
                if (step.kind !== 'done') started = true
                return step
            }
            try {
                const step = await advance(command('text_display', {
                    context: wireContext(context, captured.history), text: wire(text), live, scripts, previousId: wireOrNull(previousId),
                    host: displayHost(context.currentTime, context.messageTimestamp, pluginModel), scriptstate, requestedAt,
                }))
                return await answerScriptSteps(step, input, captured, (reply) => advance(call('text_display_resume', { session, reply })), signal)
            } catch (error) {
                signal?.throwIfAborted()
                if (!(error instanceof TextServiceError)) throw error
                // A pass whose page scripts ran does not run again.
                const reason = error.code === 'stale' ? 'display-stale' : error.code === 'limit' ? 'budget' : error.detail ?? ''
                if (started || !await asksAgain(reason, attempt, signal)) {
                    captured.read({ all: true })
                    await noticeNoRoom(reason, context)
                    return null
                }
            }
        }
    }
    return Object.assign(run, { characterId, conversationId, index, message, history })
}

/**
 * `loadLoreBookV3Prompt` over the target conversation. The variables of `@@keep_activate_after_match` and
 * `@@dont_activate_after_match` are set in the live conversation, as they are in a send.
 */
export async function activateLore(target = selectedTextTarget()): Promise<LoreActivation> {
    if (!isTauri) return (await webEngine()).activateLore()
    const { tokenize } = await import('../tokenizer')
    const lore = await withRecords(target, async (records, host) => {
        const first = await command<LoreReply>('text_lore', { target: records, host })
        if ('actives' in first) return first
        const tokens: number[] = []
        for (const text of first.count) tokens.push(await tokenize(read(text)))
        const second = await command<LoreReply>('text_lore', {
            target: { ...records, revision: first.revision }, host, counted: { tokens, draws: first.draws },
        })
        if (!('actives' in second)) throw new TextServiceError('failed', 'lore-count')
        return second
    }, true)
    if (lore.skipped) (await import('../process/scriptTimeoutNotice')).noticeRegexTimeout()
    const writes = readWrites(lore.writes)
    if (writes.length) {
        const { setSelectedChatVariable } = await import('../process/selectedChatVariables')
        for (const [name, value] of writes) setSelectedChatVariable(name, value ?? '')
    }
    return {
        // In the order of the TypeScript function, which `/test_lorebook` prints.
        actives: lore.actives.map(({ depth, pos, prompt, role, order, tokens, priority, source, inject }) => ({
            depth: depth ?? NaN, pos: read(pos), prompt: read(prompt), role, order: order ?? NaN, tokens, priority: priority ?? NaN,
            source: read(source),
            inject: inject && { operation: inject.operation, location: read(inject.location), param: read(inject.param), lore: inject.lore },
        })),
        matchLog: lore.matchLog.map(({ prompt, source, activated }) => ({ prompt: read(prompt), source: read(source), activated: read(activated) })),
    }
}

/**
 * `renderMarkdown` for each text, with `inline` as the content of an element, without paragraphs. The HTML is not
 * sanitized: a caller that shows it passes it through DOMPurify first.
 */
export async function renderMarkdownTexts(texts: string[], options: { inline?: boolean } = {}): Promise<string[]> {
    if (!isTauri) return (await webEngine()).renderMarkdownTexts(texts, options)
    return renderMarkdownNatively(texts, options)
}

/** `parseMarkdownSafe` for each text: HTML that can be shown. */
export async function renderSafeMarkdown(texts: string[], options: { forbidTags?: string[] } = {}): Promise<string[]> {
    const [{ sanitizeSafeMarkdown }, html] = await Promise.all([import('../parser/parser.svelte'), renderMarkdownTexts(texts)])
    return html.map((value) => sanitizeSafeMarkdown(value, options))
}

/** `postTranslationParse`: the Markdown of a translated message. The HTML is not sanitized. */
export async function renderPostTranslation(text: string, settings?: MarkdownRenderSettings): Promise<string> {
    if (!isTauri) return (await webEngine()).renderPostTranslation(text, settings)
    return (await renderMarkdownNatively([text], { highlight: true, postTranslation: true }, settings))[0]
}

/** The Markdown of a message with its code highlighted, for a message the display session declined. The HTML is not sanitized. Only the app has it. */
export async function renderHighlightedMarkdown(text: string, settings?: MarkdownRenderSettings): Promise<string> {
    return (await renderMarkdownNatively([text], { highlight: true }, settings))[0]
}

/** The Markdown of release notes. HTML, tables and what else they do not use stays literal text. */
export async function renderReleaseNotes(markdown: string): Promise<string> {
    if (!isTauri) return (await webEngine()).renderReleaseNotes(markdown)
    return (await renderMarkdownNatively([markdown], { releaseNotes: true }))[0]
}

type WireWrites = [WireText, WireText | null][]
type MessageTimesReply = { messageTimes: [number, number][] }
type CbsReply = { revision: number, texts: { text: WireText, writes: WireWrites, reads: WireText[], untracked: boolean }[] } | MessageTimesReply
type ScriptsReply = {
    revision: number, text: WireText, edits: [number, WireText][], emotions: [WireText, WireText][], skipped: boolean
} | MessageTimesReply
type DisplayReply = { session: number | null, step: NativeScriptStep }
type WireLore = Omit<ActivatedLore, 'pos' | 'prompt' | 'source' | 'inject' | 'depth' | 'order' | 'priority'> & {
    pos: WireText, prompt: WireText, source: WireText, depth: number | null, order: number | null, priority: number | null
    inject: Omit<ActivatedLore['inject'], 'location' | 'param'> & { location: WireText, param: WireText } | null
}
type LoreReply = { revision: number, count: WireText[], draws: number[] } | {
    revision: number, actives: WireLore[], matchLog: { prompt: WireText, source: WireText, activated: WireText }[], writes: WireWrites, skipped: boolean
}

export const command = <T>(name: string, request: Record<string, unknown>) => call<T>(name, { request })

async function call<T>(name: string, args: Record<string, unknown>): Promise<T> {
    try {
        return await invoke<T>(name, args)
    } catch (error) {
        const failure = error as { code?: TextFailureCode, name?: string | null } | null
        throw new TextServiceError(failure?.code ?? 'failed', failure?.name ?? null)
    }
}

const readWrites = (writes: WireWrites): [string, string | null][] =>
    writes.map(([name, value]) => [read(name), value === null ? null : read(value)])

const wireConditions = (conditions?: CbsConditions) => ({
    firstMessage: conditions?.firstmsg, chatRole: wireOrNull(conditions?.chatRole),
})

function localeTime(timestamp: number) {
    const date = new Date(timestamp)
    return { timestamp, date: date.toLocaleDateString(), time: date.toLocaleTimeString() }
}

/** The root, preset and character fields an evaluation reads, which go with a request while the page has unsaved changes. */
const UNSAVED_SETTINGS = [
    'username', 'personaPrompt', 'personas', 'selectedPersona', 'globalChatVariables', 'jailbreakToggle', 'language',
    'customModels', 'authorNotePresets', 'enabledModules', 'dynamicAssets', 'dynamicAssetsEditDisplay', 'loreBookDepth',
    'loreBookToken', 'mainPrompt', 'jailbreak', 'globalNote', 'maxContext', 'aiModel', 'subModel', 'promptTemplate',
    'templateDefaultVariables', 'moduleIntergration', 'customPromptTemplateToggle', 'customFlags', 'enableCustomFlags', 'presetRegex',
] as const satisfies readonly (keyof Database)[]
const UNSAVED_CHARACTER = [
    'type', 'chaId', 'name', 'nickname', 'personality', 'desc', 'scenario', 'exampleMessage', 'firstMessage',
    'alternateGreetings', 'firstMsgIndex', 'defaultVariables', 'emotionImages', 'additionalAssets', 'prebuiltAssetCommand',
    'prebuiltAssetExclude', 'globalLore', 'loreSettings', 'modules', 'customscript', 'triggerscript', 'customModuleToggle',
] as const satisfies readonly (keyof character)[]

/** A field the page has cleared goes as null, so that the stored value does not come back. */
const pick = (source: object, names: readonly string[]) =>
    Object.fromEntries(names.map((name) => [name, (source as Record<string, unknown>)[name] ?? null]))

/** The message edits that the store does not have yet, on the revision they apply to. */
function unsavedMessages(characterId: string, chat: Chat): { revision: number, messages: MessageEdit[] } | null {
    const edits = (ranges: readonly MessageEdit[]) => ranges.map(({ start, deleteCount, messages }) => ({ start, deleteCount, messages }))
    const session = peekActiveConversationSession()
    if (session?.matchesConversation(characterId, chat)) {
        if (session.contentVersion <= session.persistedVersion) return null
        // Without tracked ranges the page's messages replace every stored one.
        const messages = session.residencyFallbackActive ? [{ start: 0, deleteCount: null, messages: chat.message }] : edits(session.pendingMutations)
        return messages.length ? { revision: session.storeRevision, messages } : null
    }
    const authority = captureSelectedConversationAuthority()
    if (!authority?.overlay || authority.characterId !== characterId || authority.conversationId !== chat.id) return null
    const messages = edits(authority.overlay.captureJournalRanges())
    return messages.length ? { revision: authority.overlay.revision, messages } : null
}

/**
 * The records of a request, and whether they fix a revision the caller did not ask for. `withModules` also sends the unsaved
 * modules of the conversation, which hold its lore and can be large.
 */
function captureRecords(target: TextTarget, withModules: boolean) {
    const { database, characterId, conversationId, presetId, overrides } = target
    const character = characterId ? database.characters.find((candidate) => candidate.chaId === characterId) : undefined
    const chat = character?.chats?.find((candidate) => candidate.id === conversationId)
    const saved = database === DBState.db && !!characterId && !!conversationId
        && peekDisplayRecordRevision(characterId, conversationId) !== null
    const messages = !characterId || !chat ? null : unsavedMessages(characterId, chat)
    const unsaved = JSON.stringify({
        settings: saved ? pick(database, ['globalChatVariables']) : {
            ...pick(database, UNSAVED_SETTINGS),
            // The core selects them again, with the module a bound persona embeds.
            ...(withModules && { modules: selectConversationModules(database, chat?.modules, character?.modules, null) }),
        },
        character: saved || !character ? undefined : pick(character, UNSAVED_CHARACTER),
        conversation: chat && {
            ...pick(chat, saved ? ['GLGlobalVariables'] : ['GLGlobalVariables', 'fmIndex', 'note', 'localLore', 'modules', 'bindedPersona', 'authorNotePreset']),
            scriptstate: overrides?.scriptstate ?? chat.scriptstate ?? null,
        },
        messages: messages || overrides?.messages ? [...messages?.messages ?? [], ...overrides?.messages ?? []] : undefined,
        userName: overrides?.userName,
        personaPrompt: overrides?.personaPrompt,
    })
    return {
        records: { characterId, conversationId: chat && conversationId, presetId, revision: target.revision ?? messages?.revision, unsaved },
        retry: target.revision === undefined && !!messages,
    }
}

/**
 * Captures the page's records without tracking them, and again when a save overtakes unsaved messages. A record that is
 * not stored yet, such as a chat that was just made, is saved first.
 */
async function withRecords<T>(
    target: TextTarget, run: (records: ReturnType<typeof captureRecords>['records'], host: ReturnType<typeof textHost>) => Promise<T>,
    withModules = false,
): Promise<T> {
    let saved = target.revision !== undefined
    for (let left = 3; ; left--) {
        const [{ records, retry }, host] = untrack(() => [captureRecords(target, withModules), textHost(target)] as const)
        try {
            return await run(records, host)
        } catch (error) {
            if (!(error instanceof TextServiceError)) throw error
            if (error.code === 'missing' && !saved) {
                saved = true
                await flushPendingDataLocally('text-service').catch(() => { throw error })
                continue
            }
            if (!retry || left <= 0 || error.code !== 'stale') throw error
            // The save that moved the store publishes its revision to the page next.
            await new Promise((resolve) => setTimeout(resolve))
        }
    }
}

function textHost({ database, currentTime }: TextTarget) {
    const model = getPageModelInfo(database.aiModel, database)
    const { tauri: _tauri, messageTime: _messageTime, ...host } = displayHost(currentTime, undefined, model)
    return { ...host, triggerId: wireOrNull(get(CurrentTriggerIdStore)) }
}

type MarkdownReply = { kind: 'html', html: WireText } | { kind: 'math', tex: WireText[] }
    | { kind: 'highlights', blocks: { language: string, code: WireText }[] }

/** The core renders the Markdown and asks for the KaTeX and highlight.js parts of the texts that have any. */
async function renderMarkdownNatively(
    texts: string[], options: { highlight?: boolean, postTranslation?: boolean, releaseNotes?: boolean, inline?: boolean }, settings?: MarkdownRenderSettings,
): Promise<string[]> {
    const quotes = untrack(() => {
        const { customQuotes, customQuotesData, unformatQuotes, blockquoteStyling } = settings ?? DBState.db
        return {
            customQuotes: customQuotes ?? false, customQuotesData: customQuotesData?.map(wire) ?? null,
            unformatQuotes: unformatQuotes ?? false, blockquoteStyling: blockquoteStyling ?? false,
        }
    })
    const html = new Array<string>(texts.length)
    let pending = texts.map((text, position) => ({
        position, item: { text: wire(text) } as { text: WireText, math?: (WireText | null)[], highlights?: (WireText | null)[] },
    }))
    while (pending.length) {
        const replies = await command<MarkdownReply[]>('text_markdown', {
            texts: pending.map(({ item }) => item), ...options, error: wire(language.error), quotes, js,
        })
        const next: typeof pending = []
        for (const [at, reply] of replies.entries()) {
            const { position, item } = pending[at]
            if (reply.kind === 'html') {
                html[position] = read(reply.html)
                continue
            }
            if (reply.kind === 'math') item.math = reply.tex.map((tex) => wireOrNull(renderMath(read(tex))))
            else {
                item.highlights = []
                for (const { language, code } of reply.blocks) item.highlights.push(wireOrNull(await highlight(language, read(code))))
            }
            next.push({ position, item })
        }
        pending = next
    }
    return html
}
