import { get } from "svelte/store";
import { planChatParserHistory } from '../chatParserHistory';
import { CbsHistoryAccessError, type CbsHistoryAccess } from '../cbsHistoryAccess';
import { Mutex } from '../mutex';
import { CharEmotion, CurrentTriggerIdStore, selectedCharID } from "../stores.svelte";
import { type Chat, type character, type customscript, type Database, type loreBook, type Message, getDatabase, getCurrentCharacter, getCurrentChat } from "../storage/database.svelte";
import { exportRegex } from "./editorJsonExport";
import { getStartupExclusions } from "../storage/deviceSettings";
import { isStartupExcluded } from "../storage/recoveryMode.svelte";
import type { alertData } from "../alert";
import { assetRegex, type CbsConditions, risuChatParser as risuChatParserOrg, type simpleCharacterArgument } from "../parser/parser.svelte";
import type { NativeDisplayRunner, NativeDisplayVariable } from "../parser/nativeDisplayRender";
import type { DisplayHistorySource } from "../parser/displayHistory";
import { getUserIcon } from "../util";
import { getModuleAssets, getModuleRegexScripts, type RisuModule } from "./modules";
import { HypaProcesser } from "./memory/hypamemory";
import { runLuaEditTrigger } from "./scriptings";
import { pluginV2 } from "../plugins/plugins.svelte";
import { runTrigger } from "./triggers";
import { ByteBudgetLru } from "../util/byteBudgetLru";
import { canExecuteRegexPlanInWorker, getRegexExecutionPlan, type RegexExecutionPlanEntry, type RegexExecutionResult } from "./regexExecutionPlan";
import { projectDisplayCbsContext } from './displayCbsCompiler';
import { isRegexWorkerAvailable } from "./regexWorkerClient";
import { RegexExecutor, RegexRuleSkippedError, regexRuleKey } from './regexExecutor';
import { generationRegexTimeoutScope, type RegexTimeoutScope } from './regexTimeoutScope';
import { getGenerationRegexScope } from './generationState';
import type { RegexOperationResults } from './regexOperations';
import { tryExecuteNativeRegexBatch } from "./nativeRegexBatch";
import { getRuntimePerformanceBudgets, subscribeRuntimePerformanceProfile } from "../runtimePerformanceProfile";
import { createConversationOperationContext, type ConversationOperationContext, type ConversationCommitObserver } from "./conversationOperationContext";
import { createScriptConversationAccess } from "./scriptConversationAccess";
import { getPersistentDataRuntime, peekActiveConversationSession } from "../storage/persistentDataRuntime.svelte";
import { isMetadataOnlySelectedConversation } from "../storage/selectedConversationLifecycle";
import {
    ConversationSessionInactiveError,
    ConversationSessionStaleError,
    requireCurrentConversationSession,
    type ActiveConversationPin,
    type ActiveConversationSession,
    type MessageLocator,
} from "../storage/activeConversationSession";
import {
    getChatVarFromConversation,
    getChatVar,
    setChatVarOnConversation,
} from "../parser/chatVar.svelte";
import { findActiveHistoryWindow, getHistoryMessage, resolveHistoryWindowChat, toWindowIndex } from "./historyWindowIndex";
import { recordAmbientChatVariableReads, recordChatVariableReads, DisplayReadRecord } from "./scriptVariableReads";
import { findCharacterById } from "./scriptCharacterLookup";
import { beginDisplayScriptRun, getDisplayRegexTimeoutScope, noticeRegexTimeout, noticeScriptTimeout } from "./scriptTimeoutNotice";
import { nextDisplayListenerOrder } from "./luaDisplayTimeouts";
import { displayRecoveryTarget, isDisplayRecoveryMarked } from "../displayRecovery.svelte";
import { openHistoryWindowCopy, writeHistoryWindowMessage, type HistoryWindowCopy } from "./historyWindowWrite";
import type { GenerationScriptPosition } from "./generationOutputPhase";
import { isConversationStop } from "./conversationStop";
import { untilAborted } from "../abortSignals";

export type ScriptMode = 'editinput'|'editoutput'|'editprocess'|'editdisplay'

export interface ProcessScriptOptions {
    onConversationCommit?: ConversationCommitObserver
    outputPosition?: GenerationScriptPosition
    cache?: 'normal' | 'bypass'
    signal?: AbortSignal
    /** true forces the Worker path, false opts out, undefined offloads whenever a Worker is available. */
    regexWorker?: boolean
    regexGeneration?: object
    regexScope?: RegexTimeoutScope
    captureContext?: ProcessScriptCaptureContext
    nativeDisplay?: NativeDisplayRunner
    invocationContext?: ProcessScriptInvocationContext
    projectedChatID?: number
    promptOperationScope?: PromptScriptOperationScope
    /** Full history gives scripts a filtered ordinal, but inject writes the source row. */
    promptInjectIndex?: number
    /** Collects the chat variables a display row's pipeline reads. */
    variableReads?: DisplayReadRecord
    /** When the view asked for this display, from `nextDisplayListenerOrder`. */
    displayRequestOrder?: number
    /** Holds Lua handler errors for the caller to show, instead of showing them now. */
    luaErrors?: alertData[]
}

export interface ProcessScriptInvocationContext {
    database: Database
    character: character
    chat: Chat
    parser: Parameters<typeof risuChatParserOrg>[1]
    moduleRegexScripts: readonly customscript[]
    inject(index: number, data: string): void
    prepareHistory?: ProcessScriptCaptureContext['parserContext']['prepareHistory']
}

export interface ProcessScriptCaptureContext {
    transientReply?: true
    presetRegex: readonly customscript[]
    moduleRegexScripts: readonly customscript[]
    moduleAssets: readonly (readonly [string, string, string])[]
    dynamicAssets: boolean
    dynamicAssetsEditDisplay: boolean
    parserContext: {
        database: Database
        character: character
        chara?: character | string
        userName: string
        personaPrompt: string
        modules: RisuModule[]
        moduleLorebooks: loreBook[]
        selectedCharID: number
        chatVariables: Record<string, string>
        globalChatVariables: Record<string, string>
        currentTime: number
        triggerId?: string
        historyOffset?: number
        historyAccess?: CbsHistoryAccess
        prepareHistory?(source: string, chatID: number, complete: boolean): Promise<CbsHistoryAccess>
        /** Set when the app core reads the messages, so nothing here holds more than the page itself needs. */
        displayHistory?: DisplayHistorySource
    }
}

export async function processScript(
    char: character,
    data: string,
    mode: ScriptMode,
    cbsConditions: CbsConditions = {},
    options: ProcessScriptOptions = {},
) {
    return (await processScriptFull(char, data, mode, -1, cbsConditions, options)).data
}

export { exportRegex }
export { importRegex } from './regexImport'

let bestMatchCache = new Map<string, string>()
let processScriptCache = createScriptCache()

interface CachedScriptResult {
    data: string
    /** Chat variables the cached regex work read, replayed into the row that reuses it. */
    reads: readonly string[]
    untrackedReads: boolean
}

function createScriptCache() {
    const budgets = getRuntimePerformanceBudgets()
    return new ByteBudgetLru<string, CachedScriptResult>(
        budgets.scriptResultCacheBytes,
        (key, result) => 2 * (
            key.length + result.data.length +
            result.reads.reduce((total, read) => total + read.length, 0)
        ),
        budgets.scriptResultCacheEntries,
    )
}

subscribeRuntimePerformanceProfile(() => {
    processScriptCache = createScriptCache()
})

function generateScriptCacheKey(
    scripts: customscript[],
    data: string,
    mode: ScriptMode,
    chatID = -1,
    cbsConditions: CbsConditions = {},
    parseCbs = (value: string) => risuChatParser(value, { chatID, cbsConditions }),
) {
    let hash = data + '|||' + mode + '|||';
    for (const script of scripts) {
        if(script.type !== mode){
            continue
        }
        hash += `${script.flag?.includes('<cbs>') ? parseCbs(script.in) : script.in}|||${script.out}${chatID}|||${script.flag ?? ''}|||${script.ableFlag ? 1 : 0}`;
    }
    return hash;
}

function cacheScript(hash:string, data:string, reads:DisplayReadRecord){
    processScriptCache.set(hash, { data, reads: [...reads.keys], untrackedReads: reads.untracked })
}

function getScriptCache(hash:string){
    return processScriptCache.get(hash)
}

export function resetScriptCache(){
    processScriptCache = createScriptCache()
}

const HISTORY_SENSITIVE_CBS_NAMES = new Set([
    'previouscharchat', 'lastcharmessage', 'previoususerchat', 'lastusermessage',
    'lorebook', 'worldinfo', 'userhistory', 'usermessages', 'user_history',
    'charhistory', 'charmessages', 'char_history', 'authornote', 'author_note',
    'firstmsgindex', 'firstmessageindex', 'first_msg_index', 'messagetime',
    'message_time', 'messagedate', 'message_date', 'messageunixtimearray',
    'message_unixtime_array', 'messageidleduration', 'message_idle_duration',
    'idleduration', 'idle_duration', 'role', 'lastmessage', 'lastmessageid',
    'lastmessageindex', 'previouschatlog', 'previous_chat_log', 'history',
    'messages', 'pick', 'rollp', 'rollpick', 'getvar', 'addvar', 'setvar',
    'setdefaultvar',
    'personality', 'description', 'scenario', 'exampledialogue', 'examplemessage',
    'example_dialogue', 'persona', 'userpersona', 'mainprompt', 'systemprompt',
    'main_prompt', 'jb', 'jailbreak', 'globalnote', 'systemnote', 'ujb',
])

export interface ScriptConversationOwner {
    database: Database
    character: character | null
    session: ActiveConversationSession | null
    chat: Chat | null
    version: number | null
    selectedCharacterId: string
    /** Set when a send builds from a history window, whose writes go through the window. */
    historyWindowConversationId?: string
}

function captureScriptConversationOwner(
    char: character | simpleCharacterArgument,
    requirePromptOwnerMatch = false,
): ScriptConversationOwner {
    const db = getDatabase()
    const selectedCharacter = db.characters[get(selectedCharID)] ?? null
    if (requirePromptOwnerMatch && selectedCharacter !== char) {
        throw new ConversationSessionInactiveError()
    }
    const selectedCharacterId = selectedCharacter?.chaId ?? char.chaId
    const session = peekActiveConversationSession()
    let chat: Chat | null = null
    try {
        chat = getCurrentChat() ?? null
    } catch {
        chat = null
    }
    if (
        session?.isActive &&
        chat &&
        session.matchesConversation(selectedCharacterId, chat)
    ) {
        return {
            database: db,
            character: selectedCharacter,
            session,
            chat,
            version: session.version,
            selectedCharacterId: session.characterId,
        }
    }
    if (requirePromptOwnerMatch && session) {
        throw new ConversationSessionInactiveError()
    }
    return {
        database: db,
        character: selectedCharacter,
        session: null,
        chat,
        version: null,
        selectedCharacterId,
    }
}

function requireScriptConversationOwner(owner: ScriptConversationOwner): void {
    const db = getDatabase()
    if (db !== owner.database) throw new ConversationSessionInactiveError()
    if (owner.historyWindowConversationId !== undefined) {
        // The window outlives a promotion of its conversation, so only the selection is checked.
        const character = db.characters[get(selectedCharID)]
        if (
            character?.chaId !== owner.selectedCharacterId ||
            character.chats[character.chatPage]?.id !== owner.historyWindowConversationId
        ) {
            throw new ConversationSessionInactiveError()
        }
        return
    }
    if (
        owner.character &&
        findCharacterById(db.characters, owner.selectedCharacterId, get(selectedCharID)) !==
            owner.character &&
        !owner.session?.matchesConversation(owner.selectedCharacterId, getCurrentChat())
    ) {
        throw new ConversationSessionInactiveError()
    }
    if (owner.session) {
        requireCurrentConversationSession(owner.session, peekActiveConversationSession())
        if (!owner.session.canContinueGenerationFrom(owner.version!)) {
            throw new ConversationSessionStaleError(owner.version!, owner.session.version)
        }
        if (owner.chat !== getCurrentChat()) throw new ConversationSessionInactiveError()
        return
    }
    const currentCharacterId = db.characters[get(selectedCharID)]?.chaId
    if (
        currentCharacterId !== owner.selectedCharacterId ||
        (owner.chat !== null && owner.chat !== getCurrentChat())
    ) {
        throw new ConversationSessionInactiveError()
    }
}

function containsCbs(value: string, names: ReadonlySet<string>): boolean {
    for (const match of value.matchAll(/(?:{{|<)\s*#?\/?\s*([^}:|>\s]+)/gi)) {
        if (names.has(match[1].toLowerCase())) return true
    }
    return false
}

type ConversationAccess = 'none' | 'read-only' | 'mutating'

/**
 * Script parses run without `runVar`, so setvar-family tags stay unexecuted and only
 * `inject` edits the conversation.
 */
function classifyConversationAccess(
    plan: ReturnType<typeof getRegexExecutionPlan>,
    data: string,
): ConversationAccess {
    const readsConversation = (value: string) => {
        if (containsCbs(value, HISTORY_SENSITIVE_CBS_NAMES)) return true
        const history = planChatParserHistory({ source: value })
        return history.requiresFullHistory || history.requirements.length > 0 || history.absoluteMessageIndices.length > 0
    }
    let access: ConversationAccess = readsConversation(data)
        ? 'read-only'
        : 'none'
    for (const entry of plan.entries) {
        if (entry.actions.includes('inject') || entry.replacement.startsWith('@@inject')) {
            return 'mutating'
        }
        if (
            entry.actions.includes('repeat_back') ||
            entry.replacement.startsWith('@@repeat_back') ||
            (entry.dynamicPattern && readsConversation(entry.pattern)) ||
            readsConversation(entry.replacement)
        ) {
            access = 'read-only'
        }
    }
    return access
}

/**
 * Whether an editprocess run for `char` can change something besides the text it returns: a plugin handler, or a
 * regex script that injects into the conversation or sets an emotion.
 */
export function editProcessHasEffects(char: character | simpleCharacterArgument): boolean {
    if (pluginV2.editprocess.size > 0) return true
    const scripts = [
        ...(getDatabase().presetRegex ?? []),
        ...char.customscript,
        ...getModuleRegexScripts(),
    ]
    return getRegexExecutionPlan(scripts, 'editprocess').entries.some((entry) =>
        entry.actions.includes('inject') ||
        entry.replacement.startsWith('@@inject') ||
        entry.replacement.startsWith('@@emo '))
}

export class PromptScriptOperationScope {
    private operation: ConversationOperationContext | null = null
    private compatibilityPin: ActiveConversationPin | null
    private closed = false

    constructor(
        private readonly owner: ScriptConversationOwner,
        readonly usesPluginCompatibility: boolean,
    ) {
        this.compatibilityPin = usesPluginCompatibility && owner.session
            ? owner.session.acquirePin('compatibility')
            : null
    }

    get database(): Database {
        return this.owner.database
    }

    getOwner(): ScriptConversationOwner {
        this.assertOpen()
        return this.owner
    }

    parse(
        char: character | simpleCharacterArgument,
        data: string,
        parserArgument: Parameters<typeof risuChatParserOrg>[1] = {},
    ): string {
        this.assertOwnerCurrent()
        const scripts = [
            ...(this.owner.database.presetRegex ?? []),
            ...char.customscript,
            ...getModuleRegexScripts(),
        ]
        const access = classifyConversationAccess(
            getRegexExecutionPlan(scripts, 'editprocess'),
            data,
        )
        if (access === 'mutating' && !this.usesPluginCompatibility) {
            this.ensureOperation()
        }
        const database = this.operation?.createDatabaseView(this.owner.database) ??
            this.owner.database
        const chat = this.operation?.chat ?? this.owner.chat
        return risuChatParserOrg(data, {
            ...parserArgument,
            db: database,
            selectedCharacterId: this.owner.selectedCharacterId,
            getChatVar: chat
                ? (key: string) => getChatVarFromConversation(
                    database,
                    this.owner.selectedCharacterId,
                    chat,
                    key,
                )
                : undefined,
            setChatVar: access === 'mutating' && chat
                ? (key: string, value: string) => {
                    setChatVarOnConversation(chat, key, value)
                }
                : undefined,
        })
    }

    operationFor(access: ConversationAccess): ConversationOperationContext | null {
        this.assertOwnerCurrent()
        if (access === 'mutating' && !this.usesPluginCompatibility) {
            this.ensureOperation()
        }
        return this.operation
    }

    adoptMessageId(locator: MessageLocator | undefined, messageId: string | undefined): void {
        if (!locator || !messageId || !this.operation) return
        this.operation.adoptMessageId(locator, messageId)
    }

    assertOwnerCurrent(): void {
        this.assertOpen()
        requireScriptConversationOwner(this.owner)
    }

    finish(): void {
        this.assertOwnerCurrent()
        const operation = this.operation
        this.operation = null
        this.closed = true
        try {
            if (operation) operation.commit(peekActiveConversationSession())
        } finally {
            this.releaseCompatibilityPin()
        }
    }

    finishAfterError(): void {
        if (this.closed) return
        const operation = this.operation
        this.operation = null
        this.closed = true
        try {
            if (!operation) return
            if (operation.hasPendingMutations()) {
                operation.commit(peekActiveConversationSession())
            } else {
                operation.release()
            }
        } finally {
            this.releaseCompatibilityPin()
        }
    }

    release(): void {
        if (this.closed) return
        this.closed = true
        this.operation?.release()
        this.operation = null
        this.releaseCompatibilityPin()
    }

    private ensureOperation(): void {
        if (this.operation || !this.owner.session || !this.owner.chat) return
        this.operation = createConversationOperationContext(
            this.owner.session,
            this.owner.chat,
        )
    }

    private assertOpen(): void {
        if (this.closed) throw new Error('Prompt script operation scope is closed')
    }

    private releaseCompatibilityPin(): void {
        this.compatibilityPin?.release()
        this.compatibilityPin = null
    }
}

export function createPromptScriptOperationScope(
    char: character | simpleCharacterArgument,
    options: {
        pluginCompatibility?: boolean
        /** The window chat of a send that builds from a history window. */
        historyWindow?: { chat: Chat, conversationId: string }
    } = {},
): PromptScriptOperationScope {
    if (options.historyWindow) {
        const database = getDatabase()
        const selectedCharacter = database.characters[get(selectedCharID)] ?? null
        if (selectedCharacter !== char) throw new ConversationSessionInactiveError()
        return new PromptScriptOperationScope({
            database,
            character: selectedCharacter,
            session: null,
            chat: options.historyWindow.chat,
            version: null,
            selectedCharacterId: char.chaId,
            historyWindowConversationId: options.historyWindow.conversationId,
        }, options.pluginCompatibility === true)
    }
    return new PromptScriptOperationScope(
        captureScriptConversationOwner(char, true),
        options.pluginCompatibility === true,
    )
}

const liveDisplayScriptMutexes = new WeakMap<ActiveConversationSession, Mutex>()

export async function processScriptFull(
    char: character | simpleCharacterArgument,
    data: string,
    mode: ScriptMode,
    chatID = -1,
    cbsConditions: CbsConditions = {},
    options: ProcessScriptOptions = {},
) {
    const endDisplayRun = mode === 'editdisplay' ? beginDisplayScriptRun() : undefined
    try {
        const displayGeneration = mode === 'editdisplay' && !options.captureContext
            ? getGenerationRegexScope(char.chaId, getCurrentChat()?.id) : undefined
        const scope = options.regexScope ?? (mode === 'editdisplay'
            ? displayGeneration ?? getDisplayRegexTimeoutScope()
            : (options.regexGeneration ?? options.signal)
                ? generationRegexTimeoutScope((options.regexGeneration ?? options.signal)!) : undefined)
        return await processScriptFullWithOwner(char, data, mode, chatID, cbsConditions, { ...options, regexScope: scope })
    } finally {
        endDisplayRun?.()
    }
}

async function processScriptFullWithOwner(
    char: character | simpleCharacterArgument,
    data: string,
    mode: ScriptMode,
    chatID: number,
    cbsConditions: CbsConditions,
    options: ProcessScriptOptions,
) {
    options.signal?.throwIfAborted()
    if (mode === 'editdisplay' && options.displayRequestOrder === undefined) {
        options = { ...options, displayRequestOrder: nextDisplayListenerOrder() }
    }
    if (mode === 'editdisplay' && options.nativeDisplay && !options.promptOperationScope && !options.invocationContext) {
        return processNativeDisplay(char, data, options, options.nativeDisplay)
    }
    const run = () => processScriptFullImpl(char, data, mode, chatID, cbsConditions, options)
    if (
        mode !== 'editdisplay' ||
        options.captureContext ||
        options.promptOperationScope
    ) {
        return run()
    }
    const owner = captureScriptConversationOwner(char)
    const session = owner.session
    if (!session || !owner.chat) {
        options.variableReads?.markUntracked()
        return run()
    }
    let mutex = liveDisplayScriptMutexes.get(session)
    if (!mutex) {
        mutex = new Mutex()
        liveDisplayScriptMutexes.set(session, mutex)
    }
    let invalidated = false
    const unsubscribe = session.subscribe((event) => {
        if (
            !event ||
            (!event.displayVariableUpdate &&
                !session.canContinueGenerationFrom(event.previousVersion))
        ) {
            invalidated = true
        }
    })
    try {
        // Protect the whole live script pipeline. A Lua-only lock still lets the
        // next row change variables while this row awaits plugins or regex work.
        return await mutex.runExclusive(async () => {
            options.signal?.throwIfAborted()
            requireCurrentConversationSession(
                session,
                peekActiveConversationSession(),
            )
            if (invalidated) {
                throw new ConversationSessionStaleError(
                    owner.version!,
                    session.version,
                )
            }
            // Earlier display-owned variable commits are expected while waiting.
            requireScriptConversationOwner({ ...owner, version: session.version })
            // Display pipelines of this conversation run one at a time, so reads by its
            // Lua listeners and display triggers belong to this row.
            const stopRecording = options.variableReads
                ? recordAmbientChatVariableReads(options.variableReads)
                : null
            try {
                return await run()
            } finally {
                stopRecording?.()
            }
        })
    } finally {
        unsubscribe()
    }
}

// Native display passes of the open conversation that can change it run one at a time, so that each reads what the last one wrote.
let displayTurns: { conversation: string, mutex: Mutex } | undefined

/** The display scripts in the app core. It reads the conversation itself, so a pass it cannot run never moves here. */
async function processNativeDisplay(
    char: character | simpleCharacterArgument,
    data: string,
    options: ProcessScriptOptions,
    run: NativeDisplayRunner,
) {
    if (run.history.pass !== 'ordered') return runNativeDisplay(char, data, options, run)
    const conversation = JSON.stringify([run.characterId, run.conversationId])
    if (displayTurns?.conversation !== conversation) displayTurns = { conversation, mutex: new Mutex() }
    return displayTurns.mutex.runExclusive(() => runNativeDisplay(char, data, options, run))
}

async function runNativeDisplay(
    char: character | simpleCharacterArgument,
    data: string,
    options: ProcessScriptOptions,
    run: NativeDisplayRunner,
) {
    const live = run.history.pass !== 'detached'
    // The conversation does not hold a streaming reply yet.
    const streaming = options.captureContext?.transientReply === true
    // The conversation can change between complete and partly loaded while the pass waits.
    const current = () => {
        options.signal?.throwIfAborted()
        const owner = captureScriptConversationOwner(char)
        const { chat } = owner
        if (owner.selectedCharacterId !== run.characterId || chat?.id !== run.conversationId) throw new ConversationSessionInactiveError()
        return { ...owner, chat }
    }
    options.signal?.throwIfAborted()
    const owner = live ? current() : undefined
    const displayRecovery = isDisplayRecoveryMarked(displayRecoveryTarget(() => getCurrentCharacter(), char.chaId))
    const plugins = live && !displayRecovery ? [...pluginV2.editdisplay] : []
    let pluginIndex = 0
    let compatibilityPin: ActiveConversationPin | undefined
    let runningHook: Promise<string | null | undefined> | undefined
    const commit = (variables: NativeDisplayVariable[] = []) => {
        if (live && variables.length) setDisplayVariables(current(), variables)
    }
    try {
        const result = await run({
            live,
            scripts: {
                regexExcluded: isStartupExcluded('regex', getStartupExclusions()),
                displayRecovery,
                pluginEditDisplay: plugins.length,
            },
            previousId: live ? get(CurrentTriggerIdStore) : options.captureContext?.parserContext.triggerId,
            scriptstate: owner && { ...owner.chat.scriptstate },
            requestedAt: options.displayRequestOrder,
            commit,
            avatar: (kind) => displayAvatar(kind, run.characterId),
            plugin: async (text) => {
                const plugin = plugins[pluginIndex++]
                if (!plugin) throw new Error('Unexpected display plugin')
                const { chat, session } = current()
                compatibilityPin ??= session?.acquirePin('compatibility')
                // A plugin hook can read chat variables without notice.
                options.variableReads?.markUntracked()
                const before = { ...chat.scriptstate }
                runningHook = Promise.resolve(plugin(text))
                // A hook that does not answer must not keep the finished reply from its own display.
                const answer = await (streaming && options.signal ? untilAborted(runningHook, options.signal) : runningHook) ?? text
                runningHook = undefined
                const after = { ...current().chat.scriptstate }
                const variables: [string, string | null][] = []
                for (const key of new Set([...Object.keys(before), ...Object.keys(after)])) {
                    if (!key.startsWith('$') || after[key] === before[key]) continue
                    variables.push([key.slice(1), after[key] == null ? null : String(after[key])])
                }
                return { text: answer, variables }
            },
        })
        options.signal?.throwIfAborted()
        if (!result) return { data, emoChanged: false }
        for (const key of result.reads) options.variableReads?.note(key)
        if (result.untracked) options.variableReads?.markUntracked()
        if (result.skipped?.length) console.warn('Display steps left out:', result.skipped)
        if (result.timedOut) noticeScriptTimeout(true)
        commit(result.variables)
        // Each @@inject targets this same row. Its final value is one edit.
        const injected = result.edits.at(-1)
        if (live && injected && !streaming) await editDisplayRow(current(), run, injected.data, options)
        for (const [name, image] of result.emotions) recordScriptEmotion(char.chaId, [name, image, Date.now()])
        const text = result.dynamicAssets
            ? await matchDynamicAssets(char, result.text, options.captureContext?.moduleAssets ?? getModuleAssets(), new Map(), options.signal)
            : result.text
        return { data: text, emoChanged: result.emotions.length > 0 }
    } finally {
        const release = () => compatibilityPin?.release()
        // The hook may still read the whole conversation.
        if (runningHook) void runningHook.then(release, release)
        else release()
    }
}

type DisplayOwner = ScriptConversationOwner & { chat: Chat }

/** Display writes neither end a send nor render the rows again. */
function setDisplayVariables({ chat, session }: DisplayOwner, variables: NativeDisplayVariable[]) {
    if (session && !session.isTransactionActive) {
        session.updateChatVariables(new Map(variables.map(({ name, value }) => [name, value as string])), { origin: 'display' })
        return
    }
    for (const { name, value } of variables) setChatVarOnConversation(chat, name, value as string)
}

/** Writes the `@@inject` text of a row, unless the row has changed since the view asked for its display. */
async function editDisplayRow({ chat, database, session, selectedCharacterId }: DisplayOwner, run: NativeDisplayRunner, data: string, options: ProcessScriptOptions) {
    const { index, message } = run
    const shown = (row: Readonly<Message> | undefined) =>
        !!row && (!message || (row.chatId === message.chatId && row.data === message.data))
    if (session) {
        if (!shown(getHistoryMessage(chat, index))) return
        const access = createScriptConversationAccess(chat, database, { origin: 'display', onCommitted: options.onConversationCommit })
        if (!access) throw new ConversationSessionInactiveError()
        access.editMessage(index, (row) => { row.data = data })
        access.commit()
        return
    }
    const window = findActiveHistoryWindow(selectedCharacterId, chat.id)
    if (window && index >= window.absoluteStartIndex) {
        if (!writeHistoryWindowMessage(window, index, (row) => shown(row) ? { ...row, data } : row)) throw new ConversationSessionInactiveError()
        return
    }
    if (!isMetadataOnlySelectedConversation(chat)) {
        const row = getHistoryMessage(chat, index)
        if (shown(row)) row!.data = data
        return
    }
    const runtime = getPersistentDataRuntime()
    const target = runtime.captureSelectedConversationTarget()
    const row = runtime.getActiveConversationViewportSource()?.snapshot().rowAt(index)?.message ?? message
    if (!target || !shown(row)) return
    const controller = await runtime.captureWindowedMessageMutation(target, index, row!)
    try {
        if (!options.signal?.aborted) controller?.bindTarget?.(0)?.replace({ ...row!, data })
    } finally {
        controller?.release()
    }
}

/** The inlay a listener shows for `getCharacterImage` and `getPersonaImage`, or no text without an image. */
async function displayAvatar(kind: 'character' | 'persona', characterId: string): Promise<string> {
    const name = kind === 'persona' ? getUserIcon() : findCharacterById(getDatabase().characters, characterId, get(selectedCharID))?.image
    if (!name) return ''
    const [{ readImage }, { writeInlayImage }] = await Promise.all([import('../globalApi.svelte'), import('./files/inlays')])
    return `{{inlayed::${await writeInlayImage(new Image(), { name, id: name, data: await readImage(name) })}}}`
}

async function processScriptFullImpl(char:character|simpleCharacterArgument, data:string, mode:ScriptMode, chatID = -1, cbsConditions:CbsConditions = {}, options:ProcessScriptOptions = {}){
    options.signal?.throwIfAborted()
    const captureContext = options.captureContext
    const invocation = options.invocationContext
    if (invocation && mode !== 'editprocess') throw new Error('Owned script invocations require editprocess mode')
    const promptOperationScope = captureContext ? undefined : options.promptOperationScope
    const db = captureContext?.parserContext.database ?? invocation?.database ?? promptOperationScope?.database ?? getDatabase()
    // A chat that froze the app while its display ran opens without the Modify Display step.
    const displayRecovery = mode === 'editdisplay' &&
        isDisplayRecoveryMarked(displayRecoveryTarget(() => getCurrentCharacter(), char.chaId))
    if (!captureContext && !displayRecovery) {
        data = await runLuaEditTrigger(
            char,
            mode,
            data,
            { index: chatID },
            undefined,
            options.onConversationCommit,
            options.signal,
            options.displayRequestOrder,
            options.luaErrors,
        )
        options.signal?.throwIfAborted()
    }

    if(mode === 'editdisplay' && (!captureContext || captureContext.transientReply) && !displayRecovery){
        const preview = captureContext?.transientReply ? captureContext.parserContext : undefined
        const currentChar = preview?.character ?? getCurrentCharacter()
        try{
            const perf = performance.now()
            const d = await runTrigger(currentChar, 'display', {
                chat: preview ? currentChar.chats[currentChar.chatPage] : getCurrentChat(),
                displayMode: true,
                displayData: data,
                regexScope: options.regexScope,
                transientDisplay: preview ? { parser: preview, signal: options.signal } : undefined,
            })

            data = d?.displayData ?? data
            console.log('Trigger time', performance.now() - perf)
        }
        catch(e){
            console.error(e)
        }
    }
    options.signal?.throwIfAborted()

    const conversationOwner = captureContext || invocation
        ? null
        : promptOperationScope?.getOwner() ?? captureScriptConversationOwner(char)
    const usesPluginCompatibility = !captureContext && !displayRecovery &&
        (conversationOwner !== null || invocation !== undefined) && pluginV2[mode].size > 0
    const compatibilityPin = usesPluginCompatibility &&
        !promptOperationScope?.usesPluginCompatibility && conversationOwner?.session
        ? conversationOwner.session.acquirePin('compatibility')
        : null
    try {
        if (usesPluginCompatibility) {
            // A plugin hook can read chat variables without notice.
            options.variableReads?.markUntracked()
            for(const plugin of pluginV2[mode]){
                const res = await plugin(data)
                options.signal?.throwIfAborted()
                if(res !== null && res !== undefined){
                    data = res
                }
            }
        }
        // Lua and plugin listeners have already run for this snapshot. Only a history
        // read invalidated by another session edit needs the regex pass again.
        const context = { db, conversationOwner, compatibilityPin, displayRecovery }
        for (;;) {
            options.signal?.throwIfAborted()
            const result = await applyScriptRegex(char, data, mode, chatID, cbsConditions, options, context)
            if (result !== null) return result
        }
    } finally {
        compatibilityPin?.release()
    }
}

async function applyScriptRegex(
    char: character | simpleCharacterArgument, data: string, mode: ScriptMode, chatID: number,
    cbsConditions: CbsConditions, options: ProcessScriptOptions,
    { db, conversationOwner, compatibilityPin, displayRecovery }: {
        db: Database, conversationOwner: ScriptConversationOwner | null,
        compatibilityPin: ActiveConversationPin | null, displayRecovery: boolean,
    },
) {
    const captureContext = options.captureContext
    const invocation = options.invocationContext
    const promptOperationScope = captureContext ? undefined : options.promptOperationScope
    let preparedHistory = captureContext?.parserContext.historyAccess ?? invocation?.parser?.historyAccess
    const prepareHistory = captureContext?.parserContext.prepareHistory ?? invocation?.prepareHistory
    let historyPreparationError: unknown
    const prepareFor = async (value: string) => {
        if (!prepareHistory) return
        try { preparedHistory = await prepareHistory(value, chatID, false) }
        catch (error) { historyPreparationError = error; throw error }
        options.signal?.throwIfAborted()
    }
    let emoChanged = false
    let scripts: customscript[]
    let plan: ReturnType<typeof getRegexExecutionPlan>
    let conversationOperation: ConversationOperationContext | null = null
    let conversationAccess: ConversationAccess = 'none'
    let readPin: ActiveConversationPin | null = null
    let windowCopy: HistoryWindowCopy | null = null
    try {
        if (options.outputPosition) {
            const position = options.outputPosition
            const ready = !position.refresh || await position.refresh()
            const index = ready ? position.index() : null
            if (index === null) return { data, emoChanged }
            chatID = index
            conversationOwner = captureScriptConversationOwner(char)
        }
        const globalRegexOff = isStartupExcluded(
            'regex',
            getStartupExclusions(),
        )
        scripts = globalRegexOff
            ? [...char.customscript]
            : [
                  ...(captureContext?.presetRegex ?? db.presetRegex ?? []),
                  ...char.customscript,
                  ...(captureContext?.moduleRegexScripts ?? invocation?.moduleRegexScripts ?? getModuleRegexScripts()),
              ]
        if (displayRecovery) scripts = []
        plan = getRegexExecutionPlan(scripts, mode)
        conversationAccess = captureContext || invocation
            ? 'none'
            : classifyConversationAccess(plan, data)
        const needsConversationOperation = conversationAccess === 'mutating'
        const historyWindow = needsConversationOperation && !captureContext && !promptOperationScope
            && (mode === 'editinput' || mode === 'editoutput')
            ? findActiveHistoryWindow(char.chaId, getCurrentChat()?.id)
            : null
        if (historyWindow && conversationOwner) {
            windowCopy = openHistoryWindowCopy(historyWindow, options.onConversationCommit)
            conversationOwner = {
                ...conversationOwner,
                session: null,
                version: null,
                chat: windowCopy.chat,
                historyWindowConversationId: windowCopy.chat.id,
            }
        }
        if (conversationAccess !== 'none' && conversationOwner) {
            requireScriptConversationOwner(conversationOwner)
        }
        conversationOperation = promptOperationScope?.operationFor(conversationAccess) ?? null
        readPin = conversationAccess === 'read-only' && !conversationOperation &&
            !compatibilityPin && !promptOperationScope?.usesPluginCompatibility &&
            conversationOwner?.session
            ? conversationOwner.session.acquirePin('compatibility')
            : null
        if (
            !promptOperationScope && !conversationOperation && needsConversationOperation &&
            conversationOwner?.session && conversationOwner.chat
        ) {
            conversationOperation = createConversationOperationContext(
                conversationOwner.session,
                conversationOwner.chat,
                options.onConversationCommit,
            )
        }
    } catch (error) {
        conversationOperation?.release()
        readPin?.release()
        throw error
    }
    const needsConversationOperation = conversationAccess === 'mutating'
    const ownsConversationOperation = conversationOperation !== null &&
        promptOperationScope === undefined
    const operationDatabase = conversationOperation?.createDatabaseView(db) ?? (windowCopy && conversationOwner
        ? { ...db, characters: db.characters.map((character) => character.chaId === conversationOwner!.selectedCharacterId
            ? { ...character, chats: character.chats.map((chat) => chat.id === windowCopy!.chat.id ? windowCopy!.chat : chat) }
            : character) }
        : db)
    const operationChat = invocation?.chat ?? conversationOperation?.chat ?? conversationOwner?.chat ?? null
    const parsedReads = new DisplayReadRecord()
    const parseReads = {
        note(key: string) {
            parsedReads.note(key)
            options.variableReads?.note(key)
        },
        markUntracked() {
            parsedReads.markUntracked()
            options.variableReads?.markUntracked()
        },
    }
    const parseCbs = (value: string) => recordChatVariableReads(parseReads, () => captureContext
        ? risuChatParserOrg(value, {
            chatID,
            projectedChatID: options.projectedChatID,
            historyOffset: captureContext.parserContext.historyOffset,
            historyAccess: preparedHistory,
            cbsConditions,
            db: captureContext.parserContext.database,
            chara: captureContext.parserContext.chara ?? captureContext.parserContext.character,
            userName: captureContext.parserContext.userName,
            personaPrompt: captureContext.parserContext.personaPrompt,
            modules: captureContext.parserContext.modules,
            moduleLorebooks: captureContext.parserContext.moduleLorebooks,
            selectedCharID: captureContext.parserContext.selectedCharID,
            selectedCharacterId: captureContext.parserContext.character.chaId,
            chatVariables: captureContext.parserContext.chatVariables,
            globalChatVariables: captureContext.parserContext.globalChatVariables,
            currentTime: captureContext.parserContext.currentTime,
            triggerId: captureContext.parserContext.triggerId,
            role: cbsConditions.chatRole,
        })
        : invocation ? risuChatParserOrg(value, { ...invocation.parser, historyAccess: preparedHistory, chatID, cbsConditions, role: undefined, runVar: false, rmVar: false, tokenizeAccurate: false })
        : risuChatParserOrg(value, {
            chatID,
            cbsConditions,
            db: operationDatabase,
            selectedCharacterId: conversationOwner?.selectedCharacterId,
            getChatVar: conversationAccess !== 'none' && operationChat && conversationOwner
                ? (key: string) => getChatVarFromConversation(
                    operationDatabase,
                    conversationOwner.selectedCharacterId,
                    operationChat,
                    key,
                )
                : undefined,
            setChatVar: needsConversationOperation && operationChat
                ? (key: string, value: string) => {
                    setChatVarOnConversation(operationChat, key, value)
                }
                : undefined,
        }))
    let conversationOperationCommitted = false
    const retryableRead = !!options.outputPosition && conversationAccess === 'read-only' && !!conversationOwner?.session
    let pendingEmotions: [string, string, number][] | undefined
    const finish = <T>(result: T): T | null => {
        options.signal?.throwIfAborted()
        invocation?.parser?.historyAccess?.assertComplete()
        preparedHistory?.assertComplete()
        if (windowCopy) {
            if (!windowCopy.commit() && options.outputPosition?.index() == null) {
                throw new ConversationSessionInactiveError()
            }
            windowCopy = null
        }
        if (conversationOperation && ownsConversationOperation) {
            try {
                conversationOperation.commit(peekActiveConversationSession(), {
                    origin: mode === 'editdisplay' ? 'display' : undefined,
                })
            } catch (error) {
                if (!isConversationStop(error) || options.outputPosition?.index() == null) throw error
            }
            conversationOperationCommitted = true
        }
        else if (conversationAccess === 'read-only' && conversationOwner) {
            try {
                requireScriptConversationOwner(conversationOwner)
            } catch (error) {
                if (error instanceof ConversationSessionStaleError && options.outputPosition?.index() != null) return null
                throw error
            }
        }
        if (pendingEmotions) for (const emotion of pendingEmotions) recordScriptEmotion(char.chaId, emotion)
        return result
    }

    try {
    if (prepareHistory) await prepareFor([data,
        ...scripts.filter((script) => script.type === mode && script.flag?.includes('<cbs>')).map((script) => script.in),
    ].join('\n'))
    data = parseCbs(data)
    // A history-dependent replacement can change with the session even for the same input and index.
    const useResultCache = options.cache !== 'bypass' && !retryableRead
    const hash = useResultCache
        ? generateScriptCacheKey(scripts, data, mode, chatID, cbsConditions, parseCbs)
        : undefined
    if(!useResultCache){
        for(const script of scripts){
            if(script.type === mode && script.flag?.includes('<cbs>')){
                parseCbs(script.in)
            }
        }
    }
    if(hash !== undefined){
        const cached = getScriptCache(hash)
        if(cached !== undefined){
            for(const key of cached.reads){
                options.variableReads?.note(key)
            }
            if (cached.untrackedReads) options.variableReads?.markUntracked()
            return finish({data: cached.data, emoChanged: false})
        }
    }
    
    if(scripts.length === 0){
        if(hash !== undefined){
            cacheScript(hash, data, parsedReads)
        }
        return finish({data, emoChanged})
    }

    const parse = parseCbs
    const parseReplacement = (value: string) => {
        if (prepareHistory) return prepareFor(value).then(() => { data = parse(value) })
        data = parse(value)
    }

    const executor = new RegexExecutor({
        skipPlainCbs: !prepareHistory,
        displayCbs: mode === 'editdisplay' && !prepareHistory ? {
            project: (keys) => recordChatVariableReads({ note() {}, markUntracked() {} }, () =>
                projectDisplayCbsContext(keys, (key) =>
                    captureContext ? captureContext.parserContext.chatVariables[key] ?? 'null'
                        : conversationAccess !== 'none' && operationChat && conversationOwner
                            ? getChatVarFromConversation(operationDatabase, conversationOwner.selectedCharacterId, operationChat, key)
                            : getChatVar(key),
                )),

            record: (keys) => { for (const key of keys) parseReads.note(key) },
        } : undefined,
        signal: options.signal, scope: options.regexScope, worker: options.regexWorker,
        onTimeout: noticeRegexTimeout, skipTimedOutRules: mode === 'editdisplay',
    })

    async function executeScript(entry:RegexExecutionPlanEntry){
        const script = entry.script
        
        if(script.in === ''){
            return
        }

        const outScript = entry.replacement
        const flag = entry.flags
        const pattern = entry.dynamicPattern ? parse(entry.pattern) : entry.pattern
        const key = regexRuleKey(entry)
        const regex = <K extends keyof RegexOperationResults>(kind: K, input = data, replacement?: string) =>
            executor.scriptOperation({ kind, input, pattern, flags: flag, replacement }, key)

            if(outScript.startsWith('@@') || entry.actions.length > 0){
                if(await regex('test')){
                    if(outScript.startsWith('@@emo ')){
                        const emoName = script.out.substring(6).trim()
                        if(char.type !== 'simple'){
                            for(const emo of char.emotionImages){
                                if(emo[0] === emoName){
                                    const emos:[string, string,number] = [emo[0], emo[1], Date.now()]
                                    if (retryableRead) (pendingEmotions ??= []).push(emos)
                                    else recordScriptEmotion(char.chaId, emos)
                                    emoChanged = true
                                    break
                                }
                            }
                        }
                    }
                    else if((outScript.startsWith('@@inject') || entry.actions.includes('inject')) && chatID !== -1){
                        const replaced = await regex('replace', data, '')
                        if (invocation) {
                            invocation.inject(chatID, data)
                        } else if (captureContext?.transientReply) {
                            const character = captureContext.parserContext.character
                            const row = character.chats[character.chatPage].message[options.projectedChatID ?? chatID]
                            if (row) row.data = data
                        } else if (!captureContext) {
                            const selchar = operationDatabase.characters.find(
                                (candidate) => candidate.chaId === conversationOwner?.selectedCharacterId,
                            )
                            if (!selchar) throw new ConversationSessionInactiveError()
                            const chat = selchar.chats[selchar.chatPage]
                            const historyWindow = conversationOperation || windowCopy
                                ? null
                                : findActiveHistoryWindow(selchar.chaId, chat.id)
                            if (windowCopy) {
                                const index = toWindowIndex(chat, chatID)
                                if (chat.message[index]) chat.message[index].data = data
                            }
                            else if (!historyWindow) chat.message[options.promptInjectIndex ?? chatID].data = data
                            else if (!writeHistoryWindowMessage(historyWindow, chatID, (message) => ({ ...message, data }))) {
                                throw new ConversationSessionInactiveError()
                            }
                        }
                        data = replaced
                    }
                    else if(
                        outScript.startsWith('@@move_top') || outScript.startsWith('@@move_bottom') ||
                        entry.actions.includes('move_top') || entry.actions.includes('move_bottom')
                    ){
                        const matchAll = await regex('matches')
                        data = await regex('replace', data, '')
                        for(const matched of matchAll){
                            if(matched){
                                const inData = matched[0]
                                let out = outScript.replace('@@move_top ', '').replace('@@move_bottom ', '')
                                    .replace(/(?<!\$)\$[0-9]+/g, (v)=>{
                                        const index = parseInt(v.substring(1))
                                        if(index < matched.length){
                                            return matched[index]
                                        }
                                        return v
                                    })
                                    .replace(/\$\&/g, inData)
                                    .replace(/(?<!\$)\$<([^>]+)>/g, (v) => {
                                        const groupName = parseInt(v.substring(2, v.length - 1))
                                        if(matched.groups && matched.groups[groupName]){
                                            return matched.groups[groupName]
                                        }
                                        return v
                                    })
                                if(outScript.startsWith('@@move_top') || entry.actions.includes('move_top')){
                                    data = out + '\n' +data
                                }
                                else{
                                    data = data + '\n' + out
                                }
                            }
                        }
                    }
                    else{
                        return parseReplacement(await regex('replace', data, outScript))
                    }
                }
                else{
                    if((outScript.startsWith('@@repeat_back') || entry.actions.includes('repeat_back'))  && chatID !== -1){
                        const v = outScript.split(' ', 2)[1]
                        const selchar = invocation?.character ?? (captureContext
                            ? operationDatabase.characters[captureContext.parserContext.selectedCharID]
                            : operationDatabase.characters.find(
                                (candidate) => candidate.chaId === conversationOwner?.selectedCharacterId,
                            ))
                        if (!selchar) throw new ConversationSessionInactiveError()
                        const chat = resolveHistoryWindowChat(selchar.chats[selchar.chatPage])
                        let lastChat = chat.fmIndex === -1 ? selchar.firstMessage : selchar.alternateGreetings[chat.fmIndex]
                        const historyChatID = toWindowIndex(chat, options.projectedChatID ?? chatID)
                        let pointer = historyChatID - 1
                        while(pointer >= 0){
                            if(chat.message[pointer].role === chat.message[historyChatID].role){
                                lastChat = chat.message[pointer].data
                                break
                            }
                            pointer--
                        }

                        const r = await regex('match', lastChat)
                        if(!v){
                            data = data + r[0]
                        }
                        else if(r[0]){
                            switch(v){
                                case 'end':
                                    data = data + r[0]
                                    break
                                case 'start':
                                    data = r[0] + data
                                    break
                                case 'end_nl':
                                    data = data + "\n" + r[0]
                                    break
                                case 'start_nl':
                                    data = r[0] + "\n" + data
                                    break
                            }

                        }                        
                    }
                }
            }
            else{
                return parseReplacement(await regex('replace', data, outScript))
            }
    }

    let result: RegexExecutionResult | undefined
    if ((options.regexWorker ?? isRegexWorkerAvailable()) && mode === 'editoutput'
        && !prepareHistory && canExecuteRegexPlanInWorker(plan, data)) {
        try {
            result = await tryExecuteNativeRegexBatch(plan, data, { signal: options.signal })
            options.signal?.throwIfAborted()
        } catch (error) {
            options.signal?.throwIfAborted()
            console.error(error)
        }
    }
    result ??= await executor.execute(plan, data, async (value, ruleInput) => {
        data = ruleInput
        try { await parseReplacement(value) }
        catch (error) {
            options.signal?.throwIfAborted()
            if (error instanceof CbsHistoryAccessError || error === historyPreparationError) throw error
            console.error(error)
        }
        return data
    }, async (entry, input) => {
        data = input
        try {
            if (prepareHistory && entry.dynamicPattern) await prepareFor(entry.pattern)
            await executeScript(entry)
        } catch (error) {
            options.signal?.throwIfAborted()
            if (error instanceof CbsHistoryAccessError || error === historyPreparationError) throw error
            if (error instanceof RegexRuleSkippedError) data = input
            else console.error(error)
        }
        return data
    })
    data = result.data
    for (const error of result.errors) console.error(error.error)

    const dynamicAssets = captureContext?.dynamicAssets ?? db.dynamicAssets
    const dynamicAssetsEditDisplay = captureContext?.dynamicAssetsEditDisplay ?? db.dynamicAssetsEditDisplay
    if(dynamicAssets && (char.type === 'simple' || char.type === 'character') && char.additionalAssets && char.additionalAssets.length > 0){
        if((!dynamicAssetsEditDisplay && mode === 'editdisplay')
            || mode === 'editinput' || mode === 'editprocess'){
            if(hash !== undefined){
                cacheScript(hash, data, parsedReads)
            }
            return finish({data, emoChanged})
        }
        data = await matchDynamicAssets(char, data, captureContext?.moduleAssets ?? getModuleAssets(),
            options.cache === 'bypass' ? new Map() : bestMatchCache, options.signal)
    }

    if(hash !== undefined){
        cacheScript(hash, data, parsedReads)
    }

    return finish({data, emoChanged})
    } catch (error) {
        try {
            if (!options.signal?.aborted && windowCopy) {
                if (!windowCopy.commit()) throw new ConversationSessionInactiveError()
                windowCopy = null
            }
            if (
                !options.signal?.aborted &&
                ownsConversationOperation &&
                conversationOperation?.hasPendingMutations()
            ) {
                conversationOperation.commit(peekActiveConversationSession(), {
                    origin: mode === 'editdisplay' ? 'display' : undefined,
                })
                conversationOperationCommitted = true
            } else if (conversationAccess === 'read-only' && conversationOwner) {
                requireScriptConversationOwner(conversationOwner)
            }
        } catch (cleanupError) {
            console.error(cleanupError)
        }
        throw error
    } finally {
        if (ownsConversationOperation && conversationOperation && !conversationOperationCommitted) {
            conversationOperation.release()
        }
        readPin?.release()
    }
}

/** Puts the closest known name into each asset tag whose name no asset has. */
async function matchDynamicAssets(
    char: character | simpleCharacterArgument,
    data: string,
    moduleAssets: readonly (readonly string[])[],
    assetMatches: Map<string, string>,
    signal?: AbortSignal,
): Promise<string> {
    const assetNames = [...(char.additionalAssets ?? []), ...moduleAssets].map((asset) => asset[0])
    const processer = new HypaProcesser()
    await processer.addText(assetNames)
    signal?.throwIfAborted()
    for(const match of data.matchAll(assetRegex)){
        const type = match[1]
        const assetName = match[2]
        const cacheKey = char.chaId + '::' + assetName
        if(type !== 'emotion' && type !== 'source'){
            if(assetMatches.has(cacheKey)){
                data = data.replaceAll(match[0], `{{${type}::${assetMatches.get(cacheKey)}}}`)
            }
            else if(!assetNames.includes(assetName)){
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

export function recordScriptEmotion(characterId: string, emotion: [string, string, number]) {
    const emotions = get(CharEmotion)
    const history = emotions[characterId] ??= []
    if (history.length > 4) history.shift()
    history.push(emotion)
    CharEmotion.set(emotions)
}


const rgx = /(?:{{|<)(.+?)(?:}}|>)/gm
export const risuChatParser = risuChatParserOrg
