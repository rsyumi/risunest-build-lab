import { get, toStore, writable } from 'svelte/store'
import { v4 } from 'uuid'
import { language } from '../../lang'
import { alertError, alertNormal, alertToast } from '../alert'
import { effectiveAuthorNote } from '../authorNotePresets'
import { planChatParserHistory } from '../chatParserHistory'
import { notifyDesktop } from '../desktopNotifications'
import { activeRerollConversations, type NativeRerollAttempt } from '../durableReroll'
import {
    generationDiagnostics,
    type GenerationDiagnosticAdmission,
    type GenerationDiagnosticOutcome,
    type GenerationDiagnosticTrace,
    type GenerationSavePath,
} from '../generationDiagnostics'
import { notifyIOSGenerationComplete } from '../iosNative'
import { LLMFormat } from '../model/modellist'
import { isTauriAndroid, isTauriDesktop, isTauriIOS } from '../platform'
import { resolvePinnedConversationPosition } from '../plugins/pinnedConversationPosition'
import { dispatchChatOutputListeners } from '../plugins/pluginChatOutputListeners'
import { createProductionPluginChatOutputProjector } from '../plugins/pluginDatabaseAccess'
import { pluginV2 } from '../plugins/plugins.svelte'
import { refuseGenerationWhilePluginsWait } from '../plugins/pluginStartupRefusal'
import type { WindowedConversationMutationController } from '../storage/activeWorkingSet.svelte'
import {
    activatePresetOverride,
    activateRequestPresetBinding,
    resolveConversationPresetBinding,
    type Chat,
    type Database,
    type Message,
    type MessageGenerationInfo,
} from '../storage/database.svelte'
import { unsupportedReplyMessage } from './nativeRefusalMessage'
import { getDeviceSettings } from '../storage/deviceSettings'
import { getEffectivePresetOverride, peekEffectivePresetId } from '../storage/effectiveIdentityState'
import { registerGeneratingConversation } from '../storage/generatingConversationRegistry'
import { nativeGenerationPresetChain, type NativeGenerationStatus } from '../storage/nativeGeneration'
import {
    adoptObservedRevision,
    assertPersistentMutationAllowed,
    captureSelectedConversationAuthority,
    captureSelectedConversationTarget,
    captureWindowedConversationMutationController,
    drainDeferredLwwReceives,
    flushPendingData,
    getActiveConversationSession,
    getActiveConversationViewportSource,
    getPersistentDataRuntime,
    getPersistentNavigationGeneration,
    getPersistentStorageAuthorityEpoch,
} from '../storage/persistentDataRuntime.svelte'
import { RevisionConflictError } from '../storage/persistentDataStore'
import { getPersistentDataStore } from '../storage/persistentDataStoreFactory'
import { PersistentMutationFencedError } from '../storage/saveCoordinator'
import { cloneConversationMetadata, isMetadataOnlySelectedConversation, isStoredMessageRow } from '../storage/selectedConversationLifecycle'
import { DBState, selectedCharID } from '../stores.svelte'
import { MobileGUI } from '../gui/mobileGui'
import { getPersonaPrompt } from '../util'
import { boundedGenerationFallbackReason } from './boundedGenerationAdmission'
import { noteGenerationMessage, noteGenerationStarted, reportsGenerationEnd } from './generationEnd'
import { applyGenerationErrorResponse, generationErrorResponseRows } from './generationErrorResponse'
import { getGenerationOutputPhase } from './generationOutputPhase'
import {
    allowNativeGenerationNavigation,
    isSwitchWaitingForGeneration,
    joinGenerationSignal,
    reserveGeneration,
    type GenerationReservation,
} from './generationState'
import {
    captureSessionHistoryWindowController,
    conversationFieldsOf,
    createHistoryWindowController,
    type HistoryWindowController,
    type HistoryWindowControllerEnvironment,
} from './historyWindowController'
import {
    admitHistoryWindow,
    createSessionHistoryWindowReader,
    createStoreHistoryWindowReader,
    type HistoryWindowMemoryMode,
} from './historyWindowGeneration'
import { attachHistoryWindow, getHistoryWindowStart, registerActiveHistoryWindow } from './historyWindowIndex'
import { readHistoryWindowTail, type HistoryWindowReader, type HistoryWindowSelection } from './historyWindowSelection'
import type { OpenAIChat, sendChat as SendChat } from './index.svelte'
import { settleInterruptedReroll } from './interruptedReroll'
import { heldFollowUps, reportLeftFollowUps, type LeftFollowUp } from './leftFollowUps'
import { getCurrentHypaV3Preset } from './memory/hypav3'
import { getModuleLorebooks, getModuleRegexScripts, getModuleTriggers } from './modules'
import { nativePrimaryRequestModel, nativeRequestModel } from './nativeHostCapture'
import { captureNativeImageSettings } from './nativeImage'
import { runNativeOllamaPreview, runNativeOllamaRoute, type FinishNativeEmotion } from './nativeOllamaRoute'
import { generateAIImage } from './stableDiff'
import { sayTTS } from './tts'
import { spokenText } from './ttsShared'

export { doingChat } from './generationState'

type SendChatArgs = NonNullable<Parameters<typeof SendChat>[0]>

const projectPluginChatOutput = createProductionPluginChatOutputProjector(
    <T>(value: T) => $state.snapshot(value) as T,
    input => {
        const phase = getGenerationOutputPhase(input)
        const owner = DBState.db.characters[get(selectedCharID)]
        const chat = owner?.chats[owner.chatPage]
        if (!phase || owner?.chaId !== input.characterId || chat?.id !== input.conversationId) return null
        return {
            chat, messageIndex: phase.messageIndex, adoptRevision: adoptObservedRevision,
            source: isMetadataOnlySelectedConversation(chat) ? getActiveConversationViewportSource() : undefined,
        }
    },
)

async function runChatOutputListeners(
    char: any, chat: any, messageIndex: number, signal?: AbortSignal, diagnostics?: GenerationDiagnosticTrace, isCurrent?: () => boolean,
) {
    if(pluginV2.chatOutput.size === 0){
        return
    }
    await dispatchChatOutputListeners({
        listeners: pluginV2.chatOutput,
        char,
        chat,
        resolvePosition: resolvePinnedConversationPosition,
        messageIndex,
        windowStart: getHistoryWindowStart(chat) ?? 0,
        fullHistory: !getDeviceSettings().pluginOutputCurrentChatOnly,
        signal,
        isCurrent,
        projectScalable: projectPluginChatOutput,
        onPayload: diagnostics ? (payload) => diagnostics.listenerPayload(payload) : undefined,
        onError: (error) => console.error(error),
    })
}

export const chatProcessStage = writable(0)
export let previewFormated: OpenAIChat[] = []
export let previewBody = ''

/** What a send records about itself for diagnostics and settles with. */
interface NativeSendState {
    generationTarget?: { characterId: string; conversationId: string }
    isTargetCurrent(): boolean
    onProgress?(completed: number): void
    responseCompleted: boolean
    reroll: boolean
    diagnosticOutcome?: GenerationDiagnosticOutcome
}

export async function notifyGenerationCompletion(result: string): Promise<void> {
    if (DBState.db.notification) {
        try {
            if (isTauriIOS) {
              await notifyIOSGenerationComplete();
            } else if (isTauriAndroid) {
              await window.RisuCompletionNotifications?.notify(result);
            } else if (isTauriDesktop) {
              await notifyDesktop(result);
            } else if (typeof Notification !== "undefined" && Notification.permission === "granted") {
              const notification = new Notification("RisuNest", {
                body: result,
              });
              notification.onclick = () => window.focus();
            }
        } catch {}
    }

}

/**
 * The memory mode a chat-screen send runs its history window with, or null
 * when the send loads the whole conversation.
 */
export function getHistoryWindowMemoryMode(historyLimit: boolean | undefined): HistoryWindowMemoryMode | null {
    if (historyLimit !== true) return null
    const owner = DBState.db.characters[get(selectedCharID)]
    if (!owner) return null
    return admitHistoryWindow({
        requested: true,
        enabled: getDeviceSettings().generationHistoryLimitEnabled,
        maxContext: DBState.db.maxContext,
        supaMemory: !!owner.supaMemory,
        supaModelType: DBState.db.supaModelType,
        hanuraiEnable: !!DBState.db.hanuraiEnable,
        hypav2: !!DBState.db.hypav2,
        hypaV3: !!DBState.db.hypaV3,
    })
}

/**
 * Whether work on the last response opens only the end of the conversation. In the app the core reads the rest, and
 * loading and dropping it in the page would build every row on screen again.
 */
export function opensResponseTail(): boolean {
    return true
}

function sameConversationTarget(
    left: { characterId: string, conversationId: string, navigationGeneration: number } | null,
    right: { characterId: string, conversationId: string, navigationGeneration: number },
): boolean {
    return left?.characterId === right.characterId
        && left.conversationId === right.conversationId
        && left.navigationGeneration === right.navigationGeneration
}

function createGenerationHistoryController(
    target: NonNullable<ReturnType<typeof captureSelectedConversationTarget>>,
    chat: Chat,
    start: number,
    initial: WindowedConversationMutationController,
    isTargetCurrent: () => boolean,
    signal: AbortSignal,
): HistoryWindowController {
    const currentConversation = () => {
        const currentOwner = DBState.db.characters[get(selectedCharID)]
        const current = currentOwner?.chats[currentOwner.chatPage]
        return currentOwner?.chaId === target.characterId && current?.id === target.conversationId
            ? { owner: currentOwner, conversation: current }
            : null
    }
    const environment: HistoryWindowControllerEnvironment = {
        captureWindowed: (windowChat, absoluteStartIndex) => {
            const current = captureSelectedConversationTarget()
            if (!isTargetCurrent() || !current || !sameConversationTarget(current, target)) return null
            return captureWindowedConversationMutationController(current, windowChat, absoluteStartIndex)
        },
        captureSession: () => {
            const current = isTargetCurrent() ? currentConversation() : null
            const session = getActiveConversationSession()
            return current && session?.matchesConversation(current.owner.chaId, current.conversation)
                ? { session, conversation: current.conversation }
                : null
        },
        getCurrentSession: getActiveConversationSession,
        readLiveMetadata: () => {
            const current = currentConversation()
            return current ? conversationFieldsOf(current.conversation) : null
        },
        onLost: () => {
            if (!isTargetCurrent() || signal.aborted) return
            const output = getGenerationOutputPhase(target)
            if (output) output.loseOutput()
            else alertError(language.generationConversationChanged)
        },
    }
    return createHistoryWindowController(environment, chat, start, initial)
}

/** The rows of the selected conversation from the absolute index `tailStart` returns, with a controller that writes them back. */
async function openTailWindow(
    initialTarget: NonNullable<ReturnType<typeof captureSelectedConversationTarget>>,
    isTargetCurrent: () => boolean,
    signal: AbortSignal,
    tailStart: (totalMessages: number) => number,
    retry = true,
): Promise<{ chat: Chat; controller: HistoryWindowController; shell: Chat | null } | null> {
    let target = initialTarget
    let authority = captureSelectedConversationAuthority()
    if (authority && authority.sessionVersion !== authority.persistedSessionVersion) {
        await flushPendingData('generation-history-window')
        const current = captureSelectedConversationTarget()
        if (!isTargetCurrent() || !current || !sameConversationTarget(current, initialTarget)) return null
        target = current
        authority = captureSelectedConversationAuthority()
        if (authority && authority.sessionVersion !== authority.persistedSessionVersion) return null
    }
    const owner = DBState.db.characters[get(selectedCharID)]
    const conversation = owner?.chats[owner.chatPage]
    if (!owner || owner.chaId !== target.characterId || conversation?.id !== target.conversationId) return null
    const metadata = cloneConversationMetadata(conversation)
    const select = (reader: HistoryWindowReader, assertCurrent: () => void) =>
        readHistoryWindowTail(reader, tailStart(reader.totalMessages), assertCurrent)

    let chat: Chat
    let start: number
    let initial: WindowedConversationMutationController | null
    if (authority) {
        const windowedAuthority = authority
        const assertCurrent = () => {
            signal.throwIfAborted()
            const currentAuthority = captureSelectedConversationAuthority()
            if (
                !isTargetCurrent()
                || !sameConversationTarget(captureSelectedConversationTarget(), target)
                || currentAuthority?.sessionToken !== windowedAuthority.sessionToken
                || currentAuthority.storeRevision !== windowedAuthority.storeRevision
                || currentAuthority.sessionVersion !== windowedAuthority.sessionVersion
                || currentAuthority.totalMessages !== windowedAuthority.totalMessages
            ) throw new PersistentMutationFencedError()
        }
        try {
            const lease = await getPersistentDataStore().acquireRevision(windowedAuthority.storeRevision)
            let selection: HistoryWindowSelection
            try {
                selection = await select(createStoreHistoryWindowReader(lease, windowedAuthority), assertCurrent)
            } finally {
                await lease.release()
            }
            assertCurrent()
            chat = { ...metadata, message: selection.messages } as Chat
            start = selection.start
        } catch (error) {
            if (retry && (error instanceof RevisionConflictError || error instanceof PersistentMutationFencedError) && !signal.aborted) {
                if (error instanceof RevisionConflictError) await adoptObservedRevision(error.actualRevision)
                const current = captureSelectedConversationTarget()
                if (current && isTargetCurrent() && sameConversationTarget(current, initialTarget)) {
                    return openTailWindow(current, isTargetCurrent, signal, tailStart, false)
                }
            }
            throw error
        }
        initial = captureWindowedConversationMutationController(target, chat, start)
    } else {
        const session = getActiveConversationSession()
        if (!session?.matchesConversation(owner.chaId, conversation)) return null
        const version = session.version
        const assertCurrent = () => {
            signal.throwIfAborted()
            if (
                !isTargetCurrent()
                || getActiveConversationSession() !== session
                || !session.isContentUnchangedSince(version)
            ) throw new PersistentMutationFencedError()
        }
        const selection = await select(createSessionHistoryWindowReader(session), assertCurrent)
        assertCurrent()
        chat = { ...metadata, message: selection.messages } as Chat
        start = selection.start
        initial = captureSessionHistoryWindowController({ session, conversation }, getActiveConversationSession, chat, start)
    }
    if (!initial) return null

    const controller = createGenerationHistoryController(target, chat, start, initial, isTargetCurrent, signal)
    // Scripts find messages by id, so missing ids are stored first, one write per run of messages without one.
    for (let index = 0; index < chat.message.length;) {
        if (chat.message[index].chatId) {
            index += 1
            continue
        }
        let end = index + 1
        while (end < chat.message.length && !chat.message[end].chatId) end += 1
        const run = chat.message.slice(index, end).map((message) => ({ ...message, chatId: v4() }))
        if (!controller.applyRange(index, run.length, run, run.length === 1 ? 'edit' : 'replace-range')) {
            controller.release()
            return null
        }
        index = end
    }
    attachHistoryWindow(chat, start)
    return { chat, controller, shell: authority ? conversation : null }
}

export interface SelectedHistoryWindow {
    readonly chat: Chat
    readonly controller: HistoryWindowController
    release(): void
}

/**
 * Opens the newest rows of the selected conversation, from the absolute index `tailStart` returns, for a chat-screen step
 * that runs outside generation. Returns null when the conversation changed while the rows were read.
 */
export async function openSelectedHistoryWindow(options: {
    tailStart?: (totalMessages: number) => number
    register?: boolean
    signal?: AbortSignal
} = {}): Promise<SelectedHistoryWindow | null> {
    // Only an input the native input stage declines asks for the token window.
    if (!options.tailStart) throw new Error(unsupportedReplyMessage())
    const target = captureSelectedConversationTarget()
    if (!target) return null
    const authorityEpoch = getPersistentStorageAuthorityEpoch()
    const isTargetCurrent = () => {
        try {
            assertPersistentMutationAllowed(authorityEpoch)
        } catch (error) {
            if (error instanceof PersistentMutationFencedError) return false
            throw error
        }
        return sameConversationTarget(captureSelectedConversationTarget(), target)
    }
    const signal = options.signal ?? new AbortController().signal
    let window: Awaited<ReturnType<typeof openTailWindow>>
    try {
        window = await openTailWindow(target, isTargetCurrent, signal, options.tailStart)
    } catch (error) {
        if (!(error instanceof PersistentMutationFencedError)) throw error
        return null
    }
    if (!window) return null
    const { chat, controller, shell } = window
    const unregister = options.register
        ? registerActiveHistoryWindow({ ...target, shell, controller })
        : null
    return {
        chat,
        controller,
        release() {
            unregister?.()
            controller.release()
        },
    }
}

function hasObservableHistoryTokenizer(): boolean {
    return !!(DBState.db.googleClaudeTokenizing
        || (DBState.db.aiModel === 'custom'
            && pluginV2.providerOptions?.get(DBState.db.currentPluginProvider)?.tokenizer === 'custom'))
}

export function getSelectedBoundedGenerationFallbackReason(): string | null {
    return selectedBoundedGenerationFallbackReason(false)
}

function selectedBoundedGenerationFallbackReason(native: boolean): string | null {
    const owner = DBState.db.characters[get(selectedCharID)]
    const conversation = owner?.chats[owner.chatPage]
    const hypaSettings = owner?.supaMemory
        && DBState.db.hypaV3 && !DBState.db.hypav2 && !DBState.db.hanuraiEnable
        ? getCurrentHypaV3Preset().settings : null
    const authority = hypaSettings ? captureSelectedConversationAuthority() : null
    const scripts = hypaSettings
        ? [
            ...(DBState.db.presetRegex ?? []),
            ...(owner.customscript ?? []),
            ...getModuleRegexScripts(),
        ]
        : []
    const parserHistory = conversation && hypaSettings
        ? planChatParserHistory({
            source: [
                DBState.db.mainPrompt,
                DBState.db.additionalPrompt,
                DBState.db.globalNote,
                DBState.db.jailbreak,
                DBState.db.promptTemplate,
                owner.systemPrompt,
                owner.desc,
                owner.personality,
                owner.scenario,
                owner.replaceGlobalNote,
                owner.exampleMessage,
                owner.postHistoryInstructions,
                DBState.db.messageNameTemplate,
                DBState.db.promptSettings,
                owner.firstMessage,
                owner.alternateGreetings,
                conversation,
                getPersonaPrompt(),
                ...(native ? [
                    effectiveAuthorNote(DBState.db.authorNotePresets, conversation),
                    DBState.db.promptPreprocess ? DBState.db.descriptionPrefix : '',
                    DBState.db.bias,
                    owner.bias,
                    owner.depth_prompt?.prompt,
                    DBState.db.igpPrompt,
                    hypaSettings?.summarizationPrompt,
                ] : []),
            ],
            indirections: DBState.db.globalChatVariables,
        })
        : null
    return boundedGenerationFallbackReason({
        selected: !!owner && !!conversation,
        hypaEnabled: !!hypaSettings,
        windowed: !!authority,
        observableTokenizer: !!hasObservableHistoryTokenizer(),
        experimental: !!hypaSettings?.useExperimentalImpl,
        editprocess: (pluginV2.editprocess?.size ?? 0) > 0,
        editoutput: (pluginV2.editoutput?.size ?? 0) > 0,
        chatOutput: pluginV2.chatOutput.size > 0,
        triggers: ((owner?.triggerscript?.length ?? 0) > 0) || getModuleTriggers().length > 0,
        historyRegex: scripts.some(script => script.type === 'editprocess' || script.type === 'editoutput'),
        lorebooks: ((owner?.globalLore?.length ?? 0) > 0) || (conversation?.localLore?.length ?? 0) > 0 || getModuleLorebooks().length > 0,
        additionalText: !!owner?.additionalText,
        inlayView: !!owner?.inlayViewScreen,
        // The native suffix has no projection for CBS reads outside the loaded rows.
        dynamicHistory: parserHistory?.requiresFullHistory !== false || (native && parserHistory.requirements.length > 0),
        explicitHistory: (parserHistory?.absoluteMessageIndices.length ?? 0) > 0,
    })
}

function presetChainText(value: unknown): string | undefined {
    return value == null ? undefined : typeof value === 'object' ? '' : String(value)
}

function missingPreset(name: string) {
    alertToast(`Cannot find preset: ${name}`)
}

/** Resolve once after input, before choosing a provider. Only the visible catalog order and names cross the bridge. */
async function activateNativeRoutePreset(
    target: { characterId: string; conversationId: string }, isCurrent: () => boolean,
): Promise<boolean> {
    const db = DBState.db
    const currentBinding = () => {
        const owner = db.characters[get(selectedCharID)]
        return resolveConversationPresetBinding(db, owner?.chats[owner.chatPage])
    }
    const binding = currentBinding()
    const selectedId = db.botPresets[db.botPresetsId]?.id
    const wanted = () => DBState.db === db && isCurrent() && currentBinding() === binding
        && db.botPresets[db.botPresetsId]?.id === selectedId
    if (await activateRequestPresetBinding(target, wanted)) return wanted()
    if (!wanted() || binding) return false
    const chain = presetChainText(db.presetChain)
    if (!chain) {
        if (getEffectivePresetOverride(db) !== null) await activatePresetOverride(null, wanted)
        return wanted()
    }
    const presets = db.botPresets.map(preset => ({
        id: typeof preset?.id === 'string' ? preset.id : undefined,
        name: presetChainText(preset?.name),
    }))
    const { id, missing } = await nativeGenerationPresetChain(chain, presets)
    const stillWanted = () => wanted() && presetChainText(db.presetChain) === chain
        && (id === null || db.botPresets.some(preset => preset?.id === id))
    if (!stillWanted()) return false
    await activatePresetOverride(id, stillWanted)
    if (!stillWanted() || getEffectivePresetOverride(db) !== id) return false
    if (missing !== null) missingPreset(missing)
    return true
}

function sameViewReply(row: Message | undefined, expected: Message | null): boolean {
    return expected === null ? !row : !!row && row.chatId === expected.chatId && row.data === expected.data && row.role === expected.role
}

/** Shows a native failure as `throwError` shows it: the error response when it is on, otherwise the alert. */
async function showNativeGenerationError(lifecycle: NativeSendState, error: string,
    generationInfo?: MessageGenerationInfo, expected?: Message | null): Promise<void> {
    if (!lifecycle.isTargetCurrent() || !DBState.db.inlayErrorResponse) {
        alertError(error)
        return
    }
    let controller: WindowedConversationMutationController | null = null
    try {
        // The adopted attempt replaced the shells, so the target is read again.
        const characterIndex = get(selectedCharID)
        const character = DBState.db.characters[characterIndex]
        const page = character?.chatPage
        const shell = character?.chats[page]
        const session = getActiveConversationSession()
        let chat = shell
        if (shell && isMetadataOnlySelectedConversation(shell) && !session?.matchesConversation(character.chaId, shell)) {
            // A windowed conversation holds no rows, so the error response starts from its stored last row.
            const target = captureSelectedConversationTarget()
            const source = getActiveConversationViewportSource()
            const total = source?.snapshot().totalMessages ?? 0
            if (source && total > 0) await source.ensureRange({ startIndex: total - 1, limit: 1, reason: 'viewport' })
            const tail = total > 0 ? source?.snapshot().rowAt(total - 1)?.message : undefined
            chat = { ...cloneConversationMetadata(shell), message: tail ? [safeStructuredClone(tail)] : [] } as Chat
            controller = target && source && (total === 0 || tail) && lifecycle.isTargetCurrent()
                ? captureWindowedConversationMutationController(target, chat, total - chat.message.length) : null
            if (!controller) chat = undefined
        }
        if (!character || !chat) {
            alertError(error)
            return
        }
        if (expected !== undefined) {
            const tail = !controller && session ? session.readLatest(1).messages[0] : chat.message.at(-1)
            if (!sameViewReply(tail, expected)) {
                alertError(error)
                return
            }
        }
        const { suffix, appendMessage } = generationErrorResponseRows(error, character.chaId, generationInfo)
        const applied = applyGenerationErrorResponse({
            windowedController: controller,
            session,
            getCurrentSession: getActiveConversationSession,
            characterId: character.chaId,
            chat,
            getCurrentChat: () => {
                if (controller) return controller.isCurrent() ? chat : null
                const current = DBState.db.characters[characterIndex]
                return current === character && current.chatPage === page ? current.chats[page] : null
            },
            isOwnerCurrent: lifecycle.isTargetCurrent,
            suffix,
            appendMessage,
        })
        if (applied) noteGenerationMessage(lifecycle.generationTarget, chat.message.at(-1)?.chatId)
        else alertError(error)
    } catch (caught) {
        console.error(caught)
        alertError(error)
    } finally {
        controller?.release()
    }
}

function checkPluginModel(db: Database, blockPlugins: boolean) {
    if (blockPlugins && (db.aiModel?.startsWith('pluginmodel:::') || nativeRequestModel(db, db)?.startsWith('pluginmodel:::'))) {
        throw new Error('Sending chat with plugin-based model is currently blocked')
    }
}

/** Whether the chat stays on the screen. The person can have left it and come back. */
function isChatShown(target: { characterId: string; conversationId: string } | undefined) {
    const character = DBState.db.characters[get(selectedCharID)]
    return !isSwitchWaitingForGeneration() && character?.chaId === target?.characterId
        && character?.chats[character.chatPage]?.id === target?.conversationId
}

/** Every send of the app is native, so the chat screen can always use its bounded input append. */
export async function getNativeOllamaSendRoute(_arg: SendChatArgs, _chat: Chat): Promise<'native'> { return 'native' }

export async function sendChat(arg: SendChatArgs = {}, inheritedReservation?: GenerationReservation): Promise<boolean> {
    if (refuseGenerationWhilePluginsWait()) return false
    const authorityEpoch = getPersistentStorageAuthorityEpoch()
    try {
        assertPersistentMutationAllowed(authorityEpoch)
    } catch (error) {
        if (error instanceof PersistentMutationFencedError) return false
        throw error
    }
    const initialCharacter = DBState.db.characters[get(selectedCharID)]
    let initialConversation = initialCharacter?.chats[initialCharacter.chatPage]
    const { nativeReroll } = arg
    if (nativeReroll && (nativeReroll.page?.departure.aborted || initialConversation?.rerollRecovery?.attemptId !== nativeReroll.attemptId)) return false
    const characterId = initialCharacter?.chaId
    const conversationId = initialConversation?.id
    // A character that is no longer open does not hold the names of its chats.
    const sendName = [initialCharacter?.name, initialConversation?.name].filter(Boolean).join(' · ')
    const navigationGeneration = getPersistentNavigationGeneration()
    const isAuthorityCurrent = () => {
        try {
            assertPersistentMutationAllowed(authorityEpoch)
            return true
        } catch (error) {
            if (error instanceof PersistentMutationFencedError) return false
            throw error
        }
    }
    const isTargetCurrent = () =>
        isAuthorityCurrent() && (!arg.followUpIsCurrent || arg.followUpIsCurrent()) && isChatCurrent()
    // The send's chat is still the selected one.
    const isChatCurrent = () => {
        const currentCharacter = DBState.db.characters[get(selectedCharID)]
        const currentConversation = currentCharacter?.chats[currentCharacter.chatPage]
        return currentCharacter?.chaId === characterId &&
            getPersistentNavigationGeneration() === navigationGeneration &&
            (conversationId
                ? currentConversation?.id === conversationId
                : currentConversation === initialConversation)
    }
    const ownedReservation = inheritedReservation ? null : reserveGeneration()
    const reservation = inheritedReservation ?? ownedReservation
    if (!reservation?.isCurrent()) return false
    const diagnostics = generationDiagnostics.generation()
    const deviceSettings = getDeviceSettings()
    const lifecycle: NativeSendState = {
        generationTarget: characterId && conversationId ? { characterId, conversationId } : undefined,
        isTargetCurrent,
        responseCompleted: false,
        reroll: !!DBState.db.characters[get(selectedCharID)]?.chats[
            DBState.db.characters[get(selectedCharID)]?.chatPage
        ]?.rerollRecovery,
    }
    const admission: GenerationDiagnosticAdmission = {
        intent: arg.continue ? 'continue' : initialConversation?.rerollRecovery ? 'reroll' : 'normal',
        displayMode: DBState.db.streamingDisplayOptimizationMode === 'balanced' ? 'normal'
            : DBState.db.streamingDisplayOptimizationMode === 'strong' ? 'strong' : 'off',
        profile: deviceSettings.performanceProfile === 'low-spec' ? 'low-spec' : 'normal',
        historyLimitEnabled: arg.historyLimit === true && deviceSettings.generationHistoryLimitEnabled,
        historyLimitMultiplier: deviceSettings.generationHistoryLimitMultiplier,
        route: 'unknown',
        totalMessages: initialConversation && !isMetadataOnlySelectedConversation(initialConversation)
            ? initialConversation.message.length : undefined,
    }
    const savePath = (): GenerationSavePath => {
        const session = getActiveConversationSession()
        if (!session?.isActive || session.characterId !== characterId || session.conversationId !== conversationId) return 'unknown'
        return session.residencyFallbackActive ? 'fallback' : 'complete'
    }
    // Each caller is a send the native engine does not take yet.
    const refuse = (name?: string) => {
        lifecycle.diagnosticOutcome = 'failed'
        if (arg.signal?.aborted || !isTargetCurrent()) return false
        alertError(unsupportedReplyMessage(name))
        // A reroll keeps the reply that this automatic round would have gone on from.
        return !!nativeReroll?.finish
    }
    let documentCurrent = true
    let imageController: AbortController | undefined
    const documentHidden = () => { documentCurrent = false; imageController?.abort() }
    const canFollowUp = arg.followUpIsCurrent
        ?? (() => documentCurrent && reservation.isCurrent() && isTargetCurrent())
    const leftOut = arg.leftOut ?? new Set<LeftFollowUp>()
    // Only leaving the chat ends what follows the reply without a word. Stop and errors show themselves.
    const hasLeft = () => documentCurrent && reservation.isCurrent() && isAuthorityCurrent()
        && !generationSignal?.signal?.aborted && !isChatCurrent()
    // The chat screen asks for suggestions when it opens, unless the chat still has those of an earlier reply. The home
    // screen and the mobile layout close it. A change from chat to chat leaves it open and asks for none.
    const earlierSuggestions = !!initialConversation?.suggestMessages?.length
    const asksOnReturn = () => !earlierSuggestions && !isChatShown(lifecycle.generationTarget)
        && (get(MobileGUI) || !DBState.db.characters[get(selectedCharID)])
    const leaveSuggestions = () => {
        if (DBState.db.useAutoSuggestions && reportsGenerationEnd(lifecycle.generationTarget) && !asksOnReturn()) {
            leftOut.add('suggestions')
        }
    }
    // Suggestions follow the last round.
    const leaveRound = (round: 'continue' | 'resend') => {
        leftOut.add(round)
        leaveSuggestions()
    }
    let nativeRouteSelected = false
    let pendingEmotion: FinishNativeEmotion | undefined
    let imageView = false
    const captureImageView = (db: Database) => {
        const { image, newGenData } = initialCharacter
        const { prompt, negative, instructions } = newGenData ?? {}
        const bans = Array.isArray(db.banCharacterset) ? [...db.banCharacterset] : []
        let matches = captureNativeImageSettings(db)
        return {
            image, prompt, negative, instructions, bans, imagePreset: peekEffectivePresetId(db),
            sameImageSettings: (current: Database) => matches(current),
            onAccountRestored: () => { matches = captureNativeImageSettings(DBState.db) },
        }
    }
    let imageSettings: ReturnType<typeof captureImageView> | undefined
    let ownsViewReply: (() => Promise<boolean>) | undefined
    // No picture comes without a provider, nor for a reply that something else has replaced.
    const leaveImage = async () => {
        if (DBState.db.sdProvider && hasLeft() && await ownsViewReply?.().catch(() => false)) leftOut.add('image')
    }
    const finishEmotion = async (run: boolean, expected?: Message | null) => {
        const finish = pendingEmotion
        pendingEmotion = undefined
        if (!finish) return
        if (!imageView) {
            const error = await finish(run && documentCurrent)
            if (typeof error === 'string') await showNativeGenerationError(lifecycle, error, undefined, expected)
            return
        }
        const target = lifecycle.generationTarget
        if (!run || !expected || !target || !canFollowUp() || !imageSettings) {
            await leaveImage()
            await finish(false)
            return
        }
        const { image, prompt, negative, instructions, bans, imagePreset, sameImageSettings, onAccountRestored } = imageSettings
        const current = () => {
            if (!documentCurrent || !canFollowUp()) return false
            const db = DBState.db
            const character = db.characters[get(selectedCharID)]
            const chat = character?.chats[character.chatPage]
            const rules = db.banCharacterset ?? []
            return character?.viewScreen === 'imggen' && !character.inlayViewScreen && character.image === image
                && sameImageSettings(db) && peekEffectivePresetId(db) === imagePreset
                && character.newGenData?.prompt === prompt && character.newGenData?.negative === negative
                && character.newGenData?.instructions === instructions
                && rules.length === bans.length && bans.every((value, i) => value === rules[i])
                && !!chat && (isMetadataOnlySelectedConversation(chat) || sameViewReply(chat.message.at(-1), expected))
        }
        const controller = new AbortController()
        const joined = joinGenerationSignal(generationSignal?.signal, controller.signal)
        // The auxiliary request can retry. Revoke it on a live settings or target change as well as Stop.
        const unwatch = toStore(current).subscribe(valid => { if (!valid) controller.abort() })
        const ownsReply = async () => {
            if (joined.signal?.aborted || !current()) return false
            const output = await getPersistentDataRuntime().store.readConversationWindow({ ...target, limit: 1 })
            return !joined.signal?.aborted && current() && sameViewReply(output?.value.messages[0], expected)
        }
        let ended = false
        try {
            const result = await finish(current(), joined.signal)
            if (result === undefined || !await ownsReply() || !current()) return
            if (typeof result === 'string') alertError(result)
            else {
                imageController = controller
                await generateAIImage(result.prompt, { chaId: target.characterId, image }, result.negative, '', undefined, joined.signal,
                    { ownsReply, onAccountRestored })
            }
            ended = current()
        } catch (error) {
            if (controller.signal.aborted) return
            ended = true
            throw error
        } finally {
            if (!ended) await leaveImage()
            unwatch()
            joined.release()
            imageController = undefined
        }
    }
    diagnostics.phase('send-admitted', 'enter')
    diagnostics.admission(admission)
    diagnostics.phase('send-admitted', 'exit', { outcome: 'ok' })
    let releaseGeneration: (() => void) | null = null
    let enteredGeneration = false
    let generationReturned = false
    const background = reservation.background
    let generationSignal: ReturnType<typeof joinGenerationSignal> | undefined
    let settled = false
    let threw = false
    let stopReroll: (() => void) | undefined
    const isCompletionCurrent = () => nativeRouteSelected ? isAuthorityCurrent() : isTargetCurrent()
    try {
        window.addEventListener('pagehide', documentHidden, { once: true })
        if (arg.followUpIsCurrent && (!isTargetCurrent() || arg.signal?.aborted)) return false
        // Before the route is chosen, so that no engine has to go on from the record of a reroll that no longer runs.
        if (lifecycle.reroll && !nativeReroll && !arg.preview && !arg.previewPrompt && !get(activeRerollConversations).includes(conversationId)) {
            const openTail = (tailStart: (total: number) => number) => openSelectedHistoryWindow({ tailStart, signal: arg.signal })
            const refusal = await settleInterruptedReroll(openTail, arg.onConversationCommit, arg.signal)
            if (refusal !== null) {
                if (isTargetCurrent() && !arg.signal?.aborted) alertError(refusal)
                return false
            }
            if (!isTargetCurrent()) return false
            lifecycle.reroll = false
            const character = DBState.db.characters[get(selectedCharID)]
            initialConversation = character.chats[character.chatPage]
        }
        let preparedPreset: (() => boolean) | undefined
        if (lifecycle.generationTarget && initialConversation) {
            const runtime = getPersistentDataRuntime()
            const current = () => documentCurrent && reservation.isCurrent() && !arg.signal?.aborted
                && !background?.signal.aborted && getPersistentDataRuntime() === runtime && isTargetCurrent()
            if (!current() || !await activateNativeRoutePreset(lifecycle.generationTarget, current) || !current()) return false
            const db = DBState.db
            const presetId = peekEffectivePresetId(db)
            const blockPlugins = reservation.origin === 'plugin-v3'
            checkPluginModel(db, blockPlugins)
            preparedPreset = () => {
                if (!current() || DBState.db !== db || peekEffectivePresetId(db) !== presetId) return false
                checkPluginModel(db, blockPlugins)
                return true
            }
            // Check the preset on entry to the paused queue. Later edits cannot revoke an executing owner.
            let entering = true
            const isPreparationTargetCurrent = () => {
                if (nativeReroll?.page?.departure.aborted) return false
                if (!entering) return arg.preview || arg.previewPrompt ? current() : isTargetCurrent()
                entering = false
                return preparedPreset()
            }
            if (typeof presetId !== 'string') {
                diagnostics.admission({ ...admission, fallback: 'native-preset-unavailable' })
            } else if (arg.preview || arg.previewPrompt) {
                const preview = await runNativeOllamaPreview({
                    runtime, target: lifecycle.generationTarget, effectivePresetId: presetId, authorityEpoch,
                    intent: arg.continue ? { kind: 'continue', usedContinueTokens: arg.usedContinueTokens } : { kind: 'ordinary' },
                    kind: arg.preview ? 'prompt' : 'body', isPreparationTargetCurrent,
                })
                if (!current()) throw new PersistentMutationFencedError()
                if ('refused' in preview) return refuse(preview.refused)
                if ('prompt' in preview) previewFormated = preview.prompt
                if ('body' in preview) previewBody = preview.body
                lifecycle.diagnosticOutcome = 'stopped' in preview ? 'failed' : 'ok'
                return isTargetCurrent() && !('stopped' in preview)
            } else {
                nativeRouteSelected = true
                enteredGeneration = true
                const restoreStarted = noteGenerationStarted(lifecycle.generationTarget)
                releaseGeneration = registerGeneratingConversation(lifecycle.generationTarget)
                generationSignal = joinGenerationSignal(arg.signal, background?.signal)
                if (background) lifecycle.onProgress = completed => background.progress(completed)
                const outputTarget = lifecycle.generationTarget
                let continuedIndex: number | undefined
                // An imported history can repeat an ID, and the reply is the last row that carries it.
                const readOutputRow = (messageId: string) => runtime.store.readConversationWindow(continuedIndex === undefined
                    ? { ...outputTarget, anchorMessageId: messageId, anchorOccurrence: 'last', before: 0, after: 0, limit: 1 }
                    : { ...outputTarget, startIndex: continuedIndex, limit: 1 })
                const stillOwnsOutput = async (messageId: string, expectedText?: string) => {
                    const output = await readOutputRow(messageId).catch(() => null)
                    return output?.value.messages.some(row => row.chatId === messageId
                        && (expectedText === undefined || row.data === expectedText))
                }
                // A buffered reply speaks before the chat output listeners or a later failure, a stream after the listeners,
                // and a reroll shows a speech failure without failing the send. Auto Speech is read when it speaks, which it
                // does only while the send's chat is selected, and a stream only while its row outlasts the listeners.
                const canPresent = () => !nativeReroll?.page?.departure.aborted && isAuthorityCurrent()
                const speak = async (speech: NativeGenerationStatus['speech'], streamed: boolean, messageId?: string,
                    signal = generationSignal?.signal, current = canPresent) => {
                    const skipSpeech = () => !DBState.db.ttsAutoSpeech || signal?.aborted || !current() || !isChatCurrent()
                    const speaker = () => DBState.db.characters.find(value => value.chaId === outputTarget.characterId) ?? initialCharacter
                    for (const item of speech ?? []) {
                        if (item.streamed !== streamed) continue
                        if (streamed && (!messageId || (!skipSpeech() && !await stillOwnsOutput(messageId)))) return
                        if (skipSpeech()) {
                            // The catalog entry of a character that is no longer open has no speech settings.
                            const { ttsMode } = initialCharacter
                            if (DBState.db.ttsAutoSpeech && current() && hasLeft() && ttsMode && ttsMode !== 'none'
                                && spokenText(initialCharacter, item.text) && (!streamed || await stillOwnsOutput(messageId))) leftOut.add('speech')
                            return
                        }
                        try {
                            await sayTTS(speaker(), item.text)
                        } catch (error) {
                            if (!lifecycle.reroll) throw error
                            if (current()) alertError(error)
                        }
                    }
                }
                const presentOutput = async (messageId: string | undefined, speech: NativeGenerationStatus['speech'], chatOutputSampled: boolean,
                    signal = generationSignal?.signal, current = canPresent) => {
                    await speak(speech, false, undefined, signal, current)
                    if (chatOutputSampled && messageId && pluginV2.chatOutput.size > 0 && !signal?.aborted && current()) {
                        const { characterId, conversationId } = outputTarget
                        // The target can be offscreen and hold only a metadata shell after adoption. The event
                        // projection pages the messages in itself, so loading them here would hold a second copy.
                        const [metadata, output] = await Promise.all([
                            runtime.store.readConversationMetadata(characterId, conversationId), readOutputRow(messageId),
                        ]).catch(error => {
                            console.error(error)
                            return [null, null]
                        })
                        if (metadata && output?.value.messages[0]?.chatId === messageId && !signal?.aborted && current()) {
                            const chat = { ...metadata.value.conversation, message: [] } as Chat
                            attachHistoryWindow(chat, output.value.totalMessages)
                            const character = DBState.db.characters.find(value => value.chaId === characterId) ?? initialCharacter
                            await runChatOutputListeners(
                                character, chat, output.value.startIndex, signal, diagnostics, current,
                            )
                        }
                        runtime.assertPersistentMutationAllowed(authorityEpoch)
                    }
                    await speak(speech, true, messageId, signal, current)
                }
                const requestModel = nativePrimaryRequestModel(DBState.db, DBState.db)
                const cloudFormat = DBState.db.ollamaRequestFormat
                if (initialCharacter.viewScreen === 'imggen' && !initialCharacter.inlayViewScreen) {
                    imageSettings = captureImageView(DBState.db)
                }
                const result = await runNativeOllamaRoute({
                    runtime, target: lifecycle.generationTarget, effectivePresetId: presetId, authorityEpoch,
                    intent: arg.continue
                        ? { kind: 'continue', usedContinueTokens: arg.usedContinueTokens,
                            ...(arg.autoContinueTarget?.parentTicket && { parentTicket: arg.autoContinueTarget.parentTicket }) }
                        : { kind: 'ordinary' },
                    continuedMessageId: arg.autoContinueTarget?.messageId,
                    historyWindow: arg.historyLimit === true && deviceSettings.generationHistoryLimitEnabled
                        ? { multiplier: deviceSettings.generationHistoryLimitMultiplier } : undefined,
                    captureSummaryAwareTotal: revision => {
                        if (lifecycle.reroll || arg.followUpIsCurrent || !DBState.db.hypaV3
                            || !DBState.db.hypaV3Presets?.[DBState.db.hypaV3PresetId]
                            || peekEffectivePresetId(DBState.db) !== presetId) return
                        const authority = runtime.captureSelectedConversationAuthority()
                        if (!authority || authority.characterId !== outputTarget.characterId
                            || authority.conversationId !== outputTarget.conversationId
                            || authority.storeRevision !== revision
                            || authority.sessionVersion !== authority.persistedSessionVersion) return
                        if (selectedBoundedGenerationFallbackReason(true) === null) return authority.totalMessages
                    },
                    signal: generationSignal.signal, isPreparationTargetCurrent,
                    ...(blockPlugins && { blockPlugins }),
                    residentNullishIndices: () => {
                        const needsHistoryId = (message: unknown) => isStoredMessageRow(message) && message.chatId == null
                        if (isMetadataOnlySelectedConversation(initialConversation)) {
                            return (runtime.getActiveConversationViewportSource()?.captureResidentRows?.() ?? [])
                                .filter(row => needsHistoryId(row.message)).map(row => row.absoluteIndex)
                                .sort((left, right) => left - right).slice(0, 128)
                        }
                        const indices: number[] = []
                        for (let index = 0; index < initialConversation.message.length && indices.length < 128; index++) {
                            if (needsHistoryId(initialConversation.message[index])) indices.push(index)
                        }
                        return indices
                    },
                    onProgress: lifecycle.onProgress,
                    rerollDeparture: nativeReroll?.page?.departure,
                    onRerollOwner: ticket => {
                        if (!nativeReroll) return
                        if (!ticket) {
                            nativeReroll.finish = undefined
                            return
                        }
                        if (stopReroll) return
                        const signal = generationSignal?.signal
                        const page = nativeReroll.page
                        const live = (): boolean | 'detached' => {
                            if (signal?.aborted || page?.aborted) return false
                            if (page?.hidden ?? !documentCurrent) return 'detached'
                            return nativeReroll.isCurrent() && reservation.isCurrent() && getPersistentDataRuntime() === runtime
                                && isAuthorityCurrent() && isChatCurrent()
                        }
                        const settle = async (action: 'commit' | 'release') => {
                            for (;;) {
                                if (live() === 'detached') {
                                    if (!page?.suspended) throw new PersistentMutationFencedError()
                                    await page.suspended
                                    continue
                                }
                                const outcome = await runtime.finishNativeReroll({ ticket, action }, authorityEpoch, live)
                                // Pending means the page left during the flush, before any command was sent.
                                if (outcome.kind !== 'pending') return outcome
                            }
                        }
                        let result: ReturnType<typeof runtime.finishNativeReroll> | undefined
                        const finish: NonNullable<NativeRerollAttempt['finish']> = action => result ??= settle(action)
                        nativeReroll.finish = finish
                        // A listener can outlive Stop. Release the pending reply before the page can go away.
                        stopReroll = () => {
                            if (nativeReroll.finish === finish) void finish('release').catch(() => {})
                        }
                        if (signal?.aborted) stopReroll()
                        else signal?.addEventListener('abort', stopReroll, { once: true })
                    },
                    onPrepared: lifecycle.reroll ? undefined : status => {
                        if (arg.continue) {
                            if (status.dispatch !== 'none') {
                                noteGenerationMessage(lifecycle.generationTarget, status.messageId)
                                noteGenerationMessage(lifecycle.generationTarget, status.continuedMessageId)
                            }
                            return undefined
                        }
                        return allowNativeGenerationNavigation(reservation)
                    },
                    ollamaSdk: requestModel === 'ollama-hosted' || (requestModel === 'ollama-cloud'
                        && cloudFormat !== LLMFormat.OpenAICompatible && cloudFormat !== LLMFormat.OpenAIResponseAPI
                        && cloudFormat !== LLMFormat.Anthropic),
                    hanuraiMemory: DBState.db.hanuraiEnable,
                    onIgpPrimary: async (messageId, speech, sampled, hostSignal, ownsOutput, index) => {
                        continuedIndex = index
                        const joined = joinGenerationSignal(generationSignal?.signal, hostSignal)
                        const current = () => canPresent() && ownsOutput()
                        try {
                            await presentOutput(messageId, speech, sampled, joined.signal, current)
                            if (!joined.signal?.aborted && current()) lifecycle.responseCompleted = true
                        } finally { joined.release() }
                    },
                    speakBufferedOutput: speech => speak(speech, false),
                    onEmotionPending: (finish, image) => { pendingEmotion = finish; imageView = image },
                })
                if ('refused' in result) {
                    restoreStarted()
                    generationReturned = true
                    return refuse(result.refused)
                }
                generationReturned = true
                releaseGeneration?.()
                releaseGeneration = null
                settled = true
                // The reply is already stored. A refused drain leaves the rows for the next one and must not fail the send.
                await drainDeferredLwwReceives(authorityEpoch).catch(error => {
                    if (!isAuthorityCurrent()) throw error
                    console.error(error)
                })
                lifecycle.responseCompleted = result.completed
                if ('error' in result) {
                    lifecycle.diagnosticOutcome = 'failed'
                    if (result.errorResponse) await showNativeGenerationError(lifecycle, result.error, result.generationInfo)
                    else alertError(result.error)
                    return false
                }
                // A start trigger's stop ends the send, which records `failed`.
                lifecycle.diagnosticOutcome = result.completed === true ? 'ok' : result.stopped ? 'failed' : 'aborted'
                if (result.completed) {
                    runtime.assertPersistentMutationAllowed(authorityEpoch)
                    noteGenerationMessage(lifecycle.generationTarget, result.messageId)
                    continuedIndex = result.continuedIndex
                    await presentOutput(result.messageId, result.speech, result.chatOutputSampled)
                    lifecycle.onProgress?.(3)
                    const followUp = result.followUp
                    const { autoContinueMinTokens, autoContinueChat } = DBState.db
                    const continues = !!followUp && ((autoContinueMinTokens > 0 && followUp.usedContinueTokens < autoContinueMinTokens)
                        || (autoContinueChat && followUp.unfinished))
                    const lostOutput = async () => result.ownsEmptyChoices
                        ? !await result.ownsEmptyChoices()
                        : !result.messageId || !await stillOwnsOutput(result.messageId, result.message)
                    // A listener or deferred receive can replace the adopted row before the view starts.
                    const expected = result.viewRow
                    ownsViewReply = async () => {
                        if (expected === undefined) return false
                        if (result.ownsEmptyChoices) return result.ownsEmptyChoices()
                        if (expected?.chatId == null) return false
                        const row = (await readOutputRow(expected.chatId))?.value.messages[0]
                        return sameViewReply(row, expected)
                    }
                    if ((followUp || result.resendChat) && (generationSignal.signal?.aborted || !canFollowUp())) {
                        if (hasLeft()) {
                            if (continues) {
                                if (followUp.messageId) leaveRound('continue')
                            } else if (!result.resendChat) leaveSuggestions()
                            else if (!await lostOutput()) leaveRound('resend')
                        }
                        lifecycle.responseCompleted = false
                        return false
                    }
                    if (continues) {
                        lifecycle.responseCompleted = false
                        if (!followUp.messageId) return false
                        if (pendingEmotion) await finishEmotion(false)
                        if (hasLeft()) {
                            leaveRound('continue')
                            return false
                        }
                        lifecycle.responseCompleted = await sendChat({
                            chatAdditonalTokens: arg.chatAdditonalTokens,
                            continue: true,
                            usedContinueTokens: followUp.usedContinueTokens,
                            signal: generationSignal.signal,
                            nativeIntent: 'ordinary',
                            nativeReroll,
                            followUpIsCurrent: canFollowUp,
                            leftOut,
                            historyLimit: arg.historyLimit,
                            autoContinueTarget: {
                                messageId: followUp.messageId, data: followUp.data,
                                parentTicket: followUp.parentTicket,
                            },
                        }, reservation)
                        return lifecycle.responseCompleted
                    }
                    if (result.resendChat) {
                        lifecycle.responseCompleted = false
                        if (pendingEmotion) await finishEmotion(false)
                        const lost = await lostOutput()
                        if (lost || generationSignal.signal?.aborted || !canFollowUp()) {
                            if (!lost && hasLeft()) leaveRound('resend')
                            return false
                        }
                        lifecycle.responseCompleted = await sendChat({
                            signal: generationSignal.signal,
                            nativeIntent: 'ordinary',
                            nativeReroll,
                            followUpIsCurrent: canFollowUp,
                            leftOut,
                            historyLimit: arg.historyLimit,
                        }, reservation)
                        return lifecycle.responseCompleted
                    }
                    if (pendingEmotion && nativeReroll?.page?.departure.aborted) await finishEmotion(false)
                    if (pendingEmotion) {
                        if (!await ownsViewReply()) {
                            lifecycle.diagnosticOutcome = 'stale'
                            lifecycle.responseCompleted = false
                            return false
                        }
                        await finishEmotion(true, expected)
                    }
                    if (nativeReroll && !nativeReroll.finish) {
                        lifecycle.responseCompleted = false
                        return false
                    }
                    if (!lifecycle.reroll) await notifyGenerationCompletion(result.message)
                }
                return result.completed
            }
        }
        return refuse()
    } catch (error) {
        if (nativeRouteSelected) generationReturned = true
        if (generationSignal?.signal?.aborted || arg.signal?.aborted) {
            generationReturned = true
            return false
        }
        if (arg.followUpIsCurrent && error instanceof PersistentMutationFencedError && !isTargetCurrent()) {
            generationReturned = true
            return false
        }
        if (!nativeRouteSelected && !arg.preview && !arg.previewPrompt && (error instanceof PersistentMutationFencedError || !isTargetCurrent())) {
            generationReturned = true
            return false
        }
        if (lifecycle.reroll && lifecycle.responseCompleted && !arg.signal?.aborted) {
            alertError(error)
            // A failed IGP can leave its already presented primary to the reroll that called this.
            if (nativeReroll?.finish) lifecycle.responseCompleted = false
            return lifecycle.responseCompleted
        }
        threw = true
        throw error
    } finally {
        if (stopReroll) generationSignal?.signal?.removeEventListener('abort', stopReroll)
        if (pendingEmotion) await finishEmotion(false)
        if (!threw && hasLeft()) {
            // The next round of a send can end before its request.
            if (arg.leftOut && lifecycle.diagnosticOutcome === undefined) leaveRound(arg.continue ? 'continue' : 'resend')
            if (!arg.leftOut && enteredGeneration) {
                if (lifecycle.responseCompleted && !isChatShown(lifecycle.generationTarget)) leaveSuggestions()
                for (const item of heldFollowUps()) leftOut.add(item)
            }
        }
        if (!arg.leftOut && lifecycle.generationTarget) {
            reportLeftFollowUps({ ...lifecycle.generationTarget, name: sendName }, leftOut)
        }
        window.removeEventListener('pagehide', documentHidden)
        let settledSavePath: GenerationSavePath = 'unknown'
        try {
            settledSavePath = savePath()
        } catch {}
        try {
            releaseGeneration?.()
            // Receives held for the registered conversation are drained even when the
            // selection moved away during generation.
            if (lifecycle.generationTarget && !settled && isAuthorityCurrent()) {
                try {
                    await drainDeferredLwwReceives(authorityEpoch)
                } catch (error) {
                    console.error(error)
                }
            }
            generationSignal?.release()
            background?.settle(generationReturned && lifecycle.responseCompleted && !generationSignal?.signal?.aborted)
            if (background?.takeExpiry() && !arg.signal?.aborted) {
                alertNormal(language.generationInterruptedInBackground)
            }
            ownedReservation?.release({
                preserveBusy: enteredGeneration && !generationReturned,
            })
        } finally {
            try {
                const outcome = generationSignal?.signal?.aborted || arg.signal?.aborted ? 'aborted'
                    : !isCompletionCurrent() ? 'stale' : lifecycle.diagnosticOutcome ?? 'failed'
                diagnostics.phase('settled', 'enter')
                diagnostics.phase('settled', 'exit', { outcome, savePath: settledSavePath })
            } catch {}
        }
    }
}
