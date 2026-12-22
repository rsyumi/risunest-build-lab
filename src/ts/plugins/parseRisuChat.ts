import rfdc from 'rfdc'
import { get } from 'svelte/store'
import { DBState, selectedCharID } from '../stores.svelte'
import type { CbsConditions } from '../parser/parser.svelte'
import { getChatVarFromConversation, setChatVarOnConversation } from '../parser/chatVar.svelte'
import { planChatParserHistory, type CbsHistoryPlan } from '../chatParserHistory'
import type { CbsHistoryAccess } from '../cbsHistoryAccess'
import { createLiveChatParserIndirections } from '../liveDisplayParserLease'
import { isTauri } from '../platform'
import { captureResidentCbsHistory, prepareCbsHistory } from '../prepareCbsHistory'
import { getModuleLorebooks, getModuleRegexScripts, getModules } from '../process/modules'
import type { ConversationMutation, ConversationWindowQuery, PersistentRevisionReader } from '../storage/persistentDataStore'
import type { NativeGenerationPatchScope } from '../storage/nativeGeneration'
import { captureNativeOutputRow, withNativeOutputVariables } from '../process/generationRequestPhase'
import { findActiveHistoryWindow } from '../process/historyWindowIndex'
import { writeHistoryWindowMessage } from '../process/historyWindowWrite'
import { setConversationChatVariable } from '../process/selectedChatVariables'
import { requestScriptDisplayRefresh } from '../process/scriptDisplayRefresh'
import { recordScriptEmotion } from '../process/scriptEmotion'
import { evaluateTexts, runEditProcess, TextServiceError, type TextTarget } from '../text/textService'
import { processScriptFull, risuChatParser } from '../text/webParser'
import { getPersonaPrompt, getUserName } from '../util'
import { cloneConversationMetadata, isMetadataOnlySelectedConversation } from '../storage/selectedConversationLifecycle'
import { assertPersistentMutationAllowed, getPersistentStorageAuthorityEpoch, getPersistentDataRuntime, peekActiveConversationSession } from '../storage/persistentDataRuntime.svelte'
import { RevisionConflictError } from '../storage/persistentDataStore'
import { getEffectivePresetId, type character as Character, type Chat, type customscript, type Message } from '../storage/database.svelte'

const clone = rfdc()
const variablePhases = new Map<string, Promise<void>>()

/** Whether a prompt script runs `@@action`, written in its output or in its flags. */
const runsAction = (script: customscript, action: string) => script.type === 'editprocess' && (script.out.startsWith('@@' + action)
    || !!script.ableFlag && [...(script.flag ?? '').matchAll(/<(.+?)>/g)].some(([, items]) => items.split(',').some((item) => item.trim() === action)))

export interface ParseRisuChatOptions {
    messageIndex?: number
    role?: string
    processRegex?: boolean
    runVar?: boolean
    rmVar?: boolean
    tokenizeAccurate?: boolean
    cbsConditions?: CbsConditions
}

export class PluginParserTargetChangedError extends Error {
    constructor() {
        super('The parseRisuChat conversation is no longer available')
        this.name = 'PluginParserTargetChangedError'
    }
}

export async function parseRisuChat(text: string, options?: ParseRisuChatOptions, signal?: AbortSignal): Promise<string> {
    signal?.throwIfAborted()
    // Capture before the first await. A navigation never retargets this invocation.
    const sourceCharacter = DBState.db.characters[get(selectedCharID)]
    if (!sourceCharacter) throw new Error('No character selected')
    const sourceChat = sourceCharacter.chats?.[sourceCharacter.chatPage]
    if (!sourceChat) throw new Error('No active chat found')
    const run = (scope?: NativeGenerationPatchScope) => parseAtTarget(sourceCharacter, sourceChat, text, options, signal, scope)
    return options?.runVar ? withNativeOutputVariables(sourceCharacter.chaId, sourceChat.id ?? '', signal, run) : run()
}

async function parseAtTarget(
    sourceCharacter: Character, sourceChat: Chat, text: string, options?: ParseRisuChatOptions,
    signal?: AbortSignal, scope?: NativeGenerationPatchScope,
): Promise<string> {
    const sourceDatabase = DBState.db
    const epoch = getPersistentStorageAuthorityEpoch()
    const characterId = sourceCharacter.chaId
    const conversationId = sourceChat.id
    const captureOutput = () => conversationId ? captureNativeOutputRow(characterId, conversationId, signal) : undefined
    const output = captureOutput()
    const assertOutputCurrent = () => {
        if (output && captureOutput() !== output) throw new PluginParserTargetChangedError()
    }
    const chat = { ...cloneConversationMetadata(sourceChat), message: [] } as Chat
    // The app core reads the records itself. Only the web build evaluates over copies of them.
    const character = isTauri ? { ...sourceCharacter, chats: [clone(chat)], chatPage: 0 } : clone({ ...sourceCharacter, chats: [chat], chatPage: 0 })
    const database = isTauri ? sourceDatabase : clone({ ...sourceDatabase, characters: [character] })
    if (!isTauri) database.characters[0] = character
    const invocationChat = character.chats[0]
    const personaPrompt = getPersonaPrompt()
    const userName = getUserName()
    const presetId = isTauri ? getEffectivePresetId(sourceDatabase) : undefined
    const modules = isTauri ? [] : clone(getModules())
    const moduleLorebooks = isTauri ? [] : clone(getModuleLorebooks())
    const moduleRegexScripts = isTauri ? getModuleRegexScripts() : clone(getModuleRegexScripts())
    const scripts = options?.processRegex
        ? [...(database.presetRegex ?? []), ...(character.customscript ?? []), ...moduleRegexScripts] : []
    const repeatsBack = scripts.some((script) => runsAction(script, 'repeat_back'))
    const injects = scripts.some((script) => runsAction(script, 'inject'))
    const parserIndirections = isTauri ? undefined : createLiveChatParserIndirections(database, character, invocationChat, personaPrompt)
    const planFor = (source: string): CbsHistoryPlan => {
        const plan = isTauri ? { requiresFullHistory: false, absoluteMessageIndices: [], requirements: [] }
            : planChatParserHistory({ source, indirections: parserIndirections, unsafeDependencies: repeatsBack ? ['repeat-back'] : [] })
        return chatID >= 0 && injects ? { ...plan, absoluteMessageIndices: [...plan.absoluteMessageIndices, chatID] } : plan
    }
    const chatID = options?.messageIndex ?? -1
    const windowed = isMetadataOnlySelectedConversation(sourceChat)
    const runtime = windowed ? getPersistentDataRuntime() : null
    const authority = runtime?.captureSelectedConversationAuthority()
    const outputSession = scope && !windowed ? peekActiveConversationSession() : null
    const assertWritable = () => {
        if (!scope) return
        signal?.throwIfAborted()
        scope.assertCurrent()
        assertOutputCurrent()
        if (!output) throw new PluginParserTargetChangedError()
        if (outputSession) {
            if (outputSession !== peekActiveConversationSession() || !outputSession.canAdoptPersistedMetadata
                || !outputSession.matchesConversation(characterId, sourceChat)) throw new PluginParserTargetChangedError()
        } else {
            const current = runtime?.captureSelectedConversationAuthority()
            if (!current || current.sessionToken !== authority?.sessionToken || current.characterId !== characterId
                || current.conversationId !== conversationId || current.sessionVersion !== current.persistedSessionVersion)
                throw new PluginParserTargetChangedError()
        }
    }
    const viewport = runtime?.getActiveConversationViewportSource()
    const projection = authority?.overlay?.captureProjection()
    const injectSlot = chatID >= 0 && chatID !== output?.index && injects ? projection?.row(chatID) : null
    const committedMessages = windowed
        ? authority?.totalMessages
        : sourceChat.message.length
    if (committedMessages === undefined) throw new PluginParserTargetChangedError()
    const totalMessages = committedMessages + (output && !output.replaceTail ? 1 : 0)
    if (output && (!totalMessages || output.index !== totalMessages - 1)) throw new PluginParserTargetChangedError()
    const continuedMessage = (stored: Message | undefined) => {
        if (!output?.replaceTail || !stored?.chatId || stored.chatId !== output.message.chatId)
            throw new PluginParserTargetChangedError()
        return { ...stored, data: output.message.data }
    }
    if (!Number.isInteger(chatID) || chatID < -1 || chatID >= totalMessages) {
        throw new Error(`Invalid messageIndex: ${chatID}`)
    }
    const pendingVariables = new Map<string, string>()
    const pendingMessages = new Map<number, { expected: Message; data: string }>()
    const matchesMessage = (actual: Message | undefined, expected: Message) => actual
        && actual.chatId === expected.chatId && (actual.chatId || actual.data === expected.data)
    let mutationError: unknown
    const findResidentChat = () => DBState.db.characters.find((candidate) => candidate.chaId === characterId)
            ?.chats?.find((candidate) => conversationId ? candidate.id === conversationId : candidate === sourceChat)
    const residentChat = () => {
        assertPersistentMutationAllowed(epoch)
        return findResidentChat()
    }
    const setVariable = (key: string, value: string) => {
        try {
            signal?.throwIfAborted()
            if (output && !scope) throw new PluginParserTargetChangedError()
            const current = scope ? undefined : residentChat()
            const session = peekActiveConversationSession()
            const selected = DBState.db.characters[get(selectedCharID)]
            if (current && !isMetadataOnlySelectedConversation(current)
                && (session?.matchesConversation(characterId, current)
                    || (selected?.chaId === characterId && selected.chats[selected.chatPage] === current))) {
                setConversationChatVariable(characterId, current, key, value)
            } else pendingVariables.set(key, value)
            setChatVarOnConversation(invocationChat, key, value)
        } catch (error) {
            mutationError = error
            throw error
        }
    }
    async function uniqueStoredIndex(reader: Pick<PersistentRevisionReader, 'readConversationWindow'>, id: string) {
        const occurrence = async (anchorOccurrence: 'first' | 'last') => {
            const result = await reader.readConversationWindow({ characterId, conversationId, anchorMessageId: id, anchorOccurrence, before: 0, after: 0 })
            return result?.value.messages[0]?.chatId === id ? result.value.startIndex : null
        }
        const first = await occurrence('first')
        return first !== null && await occurrence('last') === first ? first : null
    }
    async function commitPending() {
        if (!pendingVariables.size && !pendingMessages.size) return
        assertPersistentMutationAllowed(epoch)
        const variables = new Map(pendingVariables)
        const messages = new Map(pendingMessages)
        pendingVariables.clear()
        pendingMessages.clear()
        const revision = await getPersistentDataRuntime().commitPreparedUnitIntent('plugin-parse-risu-chat', async (reader) => {
            assertPersistentMutationAllowed(epoch)
            assertWritable()
            // Only a native output patch compares the stored values.
            const metadata = await reader.readConversationSelection(characterId, conversationId, [],
                scope ? [...variables.keys()].map(key => '$' + key) : [])
            if (!metadata) throw new PluginParserTargetChangedError()
            assertWritable()
            if (scope && [...variables].every(([key, value]) => metadata.scriptstate['$' + key] === value)) return null
            const conversations: Extract<ConversationMutation, { type: 'replace-range' }>[] = []
            for (const [index, { expected, data }] of messages) {
                let storedIndex = injectSlot && 'storedIndex' in injectSlot ? injectSlot.storedIndex : index
                if (authority && reader.revision !== authority.storeRevision) {
                    const original = await leasePromise
                    if (!original || !expected.chatId || await uniqueStoredIndex(original, expected.chatId) !== storedIndex)
                        throw new PluginParserTargetChangedError()
                    const relocated = await uniqueStoredIndex(reader, expected.chatId)
                    if (relocated === null) throw new PluginParserTargetChangedError()
                    storedIndex = relocated
                }
                const result = await reader.readConversationWindow({ characterId, conversationId, startIndex: storedIndex, limit: 1 })
                const message = result?.value.messages[0]
                if (!matchesMessage(message, expected)) {
                    throw new PluginParserTargetChangedError()
                }
                conversations.push({ type: 'replace-range' as const, characterId, conversationId,
                    start: storedIndex, deleteCount: 1, messages: [{ ...message, data }] })
            }
            if (variables.size) {
                if (!conversations.length) conversations.push({ type: 'replace-range', characterId, conversationId, start: 0, deleteCount: 0, messages: [] })
                const set = [...variables].map(([key, value]): [string, unknown] => ['$' + key, value])
                conversations.at(-1)!.patch = metadata.scriptstatePresent && !metadata.scriptstateIsMap
                    ? { set: [['scriptstate', Object.fromEntries(set)]], delete: [] }
                    : { set: [], delete: [], scriptstate: { set, delete: [] } }
            }
            return { unitMutations: [], conversations }
        }, undefined, scope ? {
            nativeGenerationPatch: { ...scope, assertCurrent: assertWritable, mergePendingMessage: (_before, _after, current) => current },
            committed() {},
            retire() {},
        } : undefined)
        if (revision === null) return
        const selected = DBState.db.characters[get(selectedCharID)]
        if (selected?.chaId === characterId && selected.chats[selected.chatPage]?.id === conversationId) {
            requestScriptDisplayRefresh({ keys: [...variables.keys()] })
        }
    }
    const initialPlan = planFor(text ?? '')
    const residentMessages = !windowed && !isTauri && options?.processRegex ? clone(sourceChat.message) : undefined
    const residentOutput = !windowed && output?.replaceTail
        ? { ...output, message: continuedMessage(sourceChat.message[output.index]) } : output
    const captureHistory = (plan: ReturnType<typeof planFor>, index: number) =>
        captureResidentCbsHistory(residentMessages ?? sourceChat.message, plan, index, undefined, residentOutput)
    const initialResidentHistory = !windowed ? captureHistory(initialPlan, chatID) : undefined
    const resident = new Map<number, Message>()
    const needsRows = (!isTauri && options?.processRegex) || initialPlan.requiresFullHistory || initialPlan.absoluteMessageIndices.length > 0
        || initialPlan.requirements.some((requirement) => requirement !== 'count')
    if (windowed && (needsRows || output?.replaceTail)) {
        for (const row of viewport?.captureResidentRows?.() ?? []) {
            if (needsRows || row.absoluteIndex === output?.index) resident.set(row.absoluteIndex, clone(row.message))
        }
        if (output && !output.replaceTail) resident.set(output.index, output.message)
    }
    let historyAccess: CbsHistoryAccess
    const missingTail = output?.replaceTail && !resident.has(output.index)
    const leasePromise = windowed && (needsRows || missingTail) ? runtime!.store.acquireRevision(authority!.storeRevision) : undefined
    const storedReader = {
        readConversationWindow: async (query: ConversationWindowQuery) => (await leasePromise)!.readConversationWindow(query),
        readConversationMessageMetadataWindow: async (query: ConversationWindowQuery) => (await leasePromise)!.readConversationMessageMetadataWindow!(query),
    }
    const windowReader = viewport?.captureProjectedReader?.(storedReader) ?? storedReader
    // Keep a rejected acquisition observed while a preceding variable commit finishes.
    void leasePromise?.catch(() => {})
    const prepareHistory = async (source: string, index: number) => {
        assertOutputCurrent()
        const plan = planFor(source)
        if (!windowed) return captureHistory(plan, index)
        try {
            const lease = await leasePromise
            if (output?.replaceTail) {
                let tail = resident.get(output.index)
                if (!tail) {
                    const result = await lease!.readConversationWindow({ characterId, conversationId, startIndex: output.index, limit: 1 })
                    assertOutputCurrent()
                    if (!result || result.revision !== authority!.storeRevision || result.value.characterId !== characterId
                        || result.value.conversationId !== conversationId || result.value.totalMessages !== committedMessages
                        || result.value.startIndex !== output.index || result.value.endIndex !== committedMessages
                        || result.value.messages.length !== 1)
                        throw new PluginParserTargetChangedError()
                    tail = result.value.messages[0]
                }
                resident.set(output.index, continuedMessage(tail))
            }
            const access = await prepareCbsHistory({ characterId, conversationId, totalMessages, chatID: index, plan, signal,
                assertCurrent: output ? assertOutputCurrent : undefined,
                reader: {
                    revision: authority!.storeRevision,
                    readResidentMessage: (row) => resident.get(row),
                    readRoleWindow: lease?.messageMetadataReadMode === 'projected' && authority!.sessionVersion === authority!.persistedSessionVersion
                        ? async (query) => {
                            const result = await windowReader.readConversationMessageMetadataWindow!(query)
                            if (!output || !result) return result
                            if (result.value.totalMessages !== committedMessages) throw new PluginParserTargetChangedError()
                            return { ...result, value: { ...result.value, totalMessages } }
                        } : undefined,
                    readConversationWindow: async (query) => {
                        const result = await windowReader.readConversationWindow(query)
                        return result ? { ...result, value: { ...result.value, totalMessages } } : null
                    },
                },
            })
            for (const [row, message] of access.preparedRows()) resident.set(row, message)
            historyAccess = access
            return access
        } catch (error) {
            if (error instanceof RevisionConflictError) throw new PluginParserTargetChangedError()
            throw error
        }
    }
    // Only the first CBS pass can write variables. Release its ordering boundary
    // before invoking scripts, since a plugin hook may call this API again.
    const variableKey = JSON.stringify([epoch, characterId, conversationId])
    const precedingVariables = variablePhases.get(variableKey)
    let releaseVariables: (() => void) | undefined
    if (isTauri || windowed || scope || precedingVariables) {
        const ownPhase = new Promise<void>((resolve) => { releaseVariables = resolve })
        const phase = precedingVariables ? precedingVariables.then(() => ownPhase) : ownPhase
        variablePhases.set(variableKey, phase)
        void phase.then(() => {
            if (variablePhases.get(variableKey) === phase) variablePhases.delete(variableKey)
        })
    }
    /** The conversation the app core reads now, with the row of a running output after its messages. */
    const textTarget = (): TextTarget => {
        const message = output?.replaceTail && !windowed ? continuedMessage(sourceChat.message[output.index])
            : output?.replaceTail ? resident.get(output.index)! : output?.message
        return {
            database, characterId, conversationId, presetId,
            overrides: {
                userName, personaPrompt, scriptstate: invocationChat.scriptstate ?? {},
                messages: output && [{ start: output.index, deleteCount: output.replaceTail ? 1 : 0, messages: [message!] }],
            },
        }
    }
    const inCore = async <T>(run: () => Promise<T>): Promise<T> => {
        try {
            const result = await run()
            signal?.throwIfAborted()
            assertOutputCurrent()
            return result
        } catch (error) {
            if (error instanceof TextServiceError && error.code === 'missing') throw new PluginParserTargetChangedError()
            throw error
        }
    }
    const localTarget = injectSlot && 'message' in injectSlot ? authority!.overlay!.bind(chatID, injectSlot.message) : null
    let waitingForVariables = !!precedingVariables
    let failed = false
    try {
        if (precedingVariables) {
            if (signal) {
                signal.throwIfAborted()
                let onAbort!: () => void
                try {
                    await new Promise<void>((resolve, reject) => {
                        onAbort = () => reject(signal.reason)
                        signal.addEventListener('abort', onAbort, { once: true })
                        void precedingVariables.then(resolve, reject)
                    })
                } finally { signal.removeEventListener('abort', onAbort) }
            } else await precedingVariables
            waitingForVariables = false
            signal?.throwIfAborted()
            if (getPersistentStorageAuthorityEpoch() !== epoch) throw new PluginParserTargetChangedError()
            const current = findResidentChat()
            const selected = DBState.db.characters[get(selectedCharID)]
            if (current && selected?.chaId === characterId && selected.chats[selected.chatPage] === current) invocationChat.scriptstate = clone(current.scriptstate ?? {})
            else {
                const metadata = await getPersistentDataRuntime().store.readConversationMetadata(characterId, conversationId)
                if (!metadata) throw new PluginParserTargetChangedError()
                invocationChat.scriptstate = clone(metadata.value.conversation.scriptstate ?? {})
            }
        }
        historyAccess = initialResidentHistory ?? await prepareHistory(text ?? '', chatID)
        assertOutputCurrent()
        if (initialPlan.requiresFullHistory) invocationChat.message = historyAccess.all() as Message[]
        const role = options?.role
        const globalChatVariables = { ...database.globalChatVariables }
        for (const [key, value] of Object.entries(invocationChat.GLGlobalVariables ?? {})) {
            if (value && value !== 'null') globalChatVariables[key] = value
        }
        const cbsConditions = { ...(role ? { chatRole: role } : {}), ...(options?.cbsConditions ?? {}) }
        const parser = {
            db: database, chara: character, chatID, role, cbsConditions,
            runVar: options?.runVar, rmVar: options?.rmVar, tokenizeAccurate: options?.tokenizeAccurate,
            historyAccess, selectedCharID: 0, selectedCharacterId: characterId,
            userName, personaPrompt, modules, moduleLorebooks,
            globalChatVariables,
            getChatVar: (key: string) => getChatVarFromConversation(database, characterId, invocationChat, key),
            setChatVar: setVariable,
        }
        try {
            signal?.throwIfAborted()
            let parsed: string
            if (isTauri) {
                const [evaluated] = await inCore(() => evaluateTexts([{ text: text ?? '', index: chatID, role, conditions: cbsConditions,
                    runVar: options?.runVar, rmVar: options?.rmVar }], textTarget(), { tokenizeAccurate: options?.tokenizeAccurate }))
                for (const [key, value] of evaluated.writes) setVariable(key, value ?? 'null')
                parsed = evaluated.text
            } else {
                parsed = risuChatParser(text ?? '', { ...parser })
                historyAccess.assertComplete()
            }
            if (mutationError) throw mutationError
            if (!options?.processRegex) return parsed
            await commitPending()
            releaseVariables?.()
            releaseVariables = undefined
            assertOutputCurrent()
            const inject = (index: number, data: string) => {
                try {
                    signal?.throwIfAborted()
                    assertOutputCurrent()
                    if (output) throw new PluginParserTargetChangedError()
                    const expected = historyAccess.row(index)
                    if (!expected) throw new PluginParserTargetChangedError()
                    const current = residentChat()
                    const session = peekActiveConversationSession()
                    const selected = DBState.db.characters[get(selectedCharID)]
                    const window = findActiveHistoryWindow(characterId, conversationId)
                    if (localTarget && (!current || runtime?.captureSelectedConversationAuthority()?.overlay !== authority?.overlay))
                        throw new PluginParserTargetChangedError()
                    if (!windowed && current && session?.matchesConversation(characterId, current)) {
                        const locator = session.locate(index)
                        const message = session.readMessage(locator)
                        if (!matchesMessage(message, expected)) throw new PluginParserTargetChangedError()
                        session.edit(locator, { ...message, data })
                    } else if (current && localTarget && authority?.overlay) {
                        const absolute = authority.overlay.locate(localTarget)
                        const before = authority.overlay.readTarget(localTarget)
                        const target = runtime?.captureSelectedConversationTarget()
                        if (absolute === null || !before || !target || runtime?.captureSelectedConversationAuthority()?.overlay !== authority.overlay)
                            throw new PluginParserTargetChangedError()
                        if (window?.isCurrent() && absolute >= window.absoluteStartIndex && absolute < window.absoluteStartIndex + window.chat.message.length) {
                            if (!writeHistoryWindowMessage(window, absolute, () => ({ ...before, data }))) throw new PluginParserTargetChangedError()
                        } else {
                            const controller = runtime.captureWindowedConversationMutationController(target,
                                { ...cloneConversationMetadata(current), message: [] } as Chat, authority.overlay.count)
                            try {
                                if (!controller?.applyAbsoluteRanges?.([{ start: absolute, before: [before], messages: [{ ...before, data }] }]))
                                    throw new PluginParserTargetChangedError()
                            } finally { controller?.release() }
                        }
                    } else if (current && window?.isCurrent() && projection?.epoch === authority?.overlay?.epoch &&
                        index >= window.absoluteStartIndex && index < window.absoluteStartIndex + window.chat.message.length) {
                        if (!matchesMessage(window.chat.message[index - window.absoluteStartIndex], expected)) throw new PluginParserTargetChangedError()
                        if (!writeHistoryWindowMessage(window, index, message => ({ ...message, data }))) throw new PluginParserTargetChangedError()
                    } else if (!windowed && current && !isMetadataOnlySelectedConversation(current)
                        && selected?.chaId === characterId && selected.chats[selected.chatPage] === current) {
                        if (!matchesMessage(current.message[index], expected)) throw new PluginParserTargetChangedError()
                        current.message[index].data = data
                    } else pendingMessages.set(index, { expected: pendingMessages.get(index)?.expected ?? clone(expected), data })
                    expected.data = data
                } catch (error) {
                    mutationError = error
                    throw error
                }
            }
            if (isTauri) {
                const result = await inCore(() => runEditProcess({ text: parsed, index: chatID, conditions: cbsConditions }, textTarget()))
                for (const { index, data } of result.edits) inject(index, data)
                for (const [name, image] of result.emotions) recordScriptEmotion(characterId, [name, image, Date.now()])
                return result.text
            }
            const result = await processScriptFull(character, parsed, 'editprocess', chatID, cbsConditions, {
                signal,
                cache: 'bypass',
                invocationContext: { database, character, chat: invocationChat, parser, moduleRegexScripts, prepareHistory, inject },
            })
            if (mutationError) throw mutationError
            return result.data
        } finally { await commitPending() }
    } catch (error) {
        failed = true
        throw error
    } finally {
        releaseVariables?.()
        if (localTarget) authority!.overlay!.release(localTarget)
        if (leasePromise) {
            const cleanup = leasePromise.then((lease) => lease.release())
            // An aborted waiter must not wait for acquisition or release.
            if (waitingForVariables) void cleanup.catch(() => {})
            else {
                try { await cleanup } catch (error) { if (!failed) throw error }
            }
        }
        if (!failed) assertOutputCurrent()
    }
}
