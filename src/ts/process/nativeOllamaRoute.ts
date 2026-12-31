import { get, toStore } from 'svelte/store'
import { Sha256 } from '@aws-crypto/sha256-js'
import { language } from 'src/lang'
import { alertError, alertToast } from '../alert'
import { CharEmotion, hypaV3ProgressStore } from '../stores.svelte'
import { getCurrentCharacter, getDatabase, type Message, type MessageGenerationInfo } from '../storage/database.svelte'
import { pluginStartupGate } from '../plugins/pluginStartupGate'
import { waitForPluginStart } from '../plugins/pluginStartWait'
import type { PersistentDataRuntime } from '../storage/persistentDataRuntime'
import { nativeGenerationPreparationGuardKeys, watchNativeGenerationBans } from '../storage/nativeGenerationPort'
import type { TakeoverAsk } from '../storage/commitTakeover'
import type { PersistentRevisionLease } from '../storage/persistentDataStore'
import { PersistentMutationFencedError } from '../storage/saveCoordinator'
import { isStoreBusy, onceStoreFree } from '../storage/storeBusy'
import { releasePersistentRevisionLease } from '../storage/persistentRecordIterator'
import { hasNativePersistentRevisionLease, nativePersistentRevisionLease } from '../storage/nativePersistentExport'
import {
    nativeGenerationHostInit, nativeGenerationReserveOllama, nativeGenerationExecute,
    nativeGenerationStatus, nativeGenerationCancel, nativeGenerationCancelUnsent, nativeGenerationCaptureWitness,
    nativeGenerationProof, nativeGenerationFailureMessage, retryNativeEnd, retryNativeGenerationRead, observeNativeGenerationStatus,
    nativeGenerationPreview, nativeGenerationHostExchange, isUnknownNativeGenerationTicket, nativeGenerationEmotion, stalledRecoveryMessage,
    type NativeGenerationTicket, type NativeGenerationStatus, type NativeGenerationLease, type NativeGenerationFailure,
    type NativeGenerationWitness, type NativeSendIntent, type NativeGenerationReserveRequest,
    type NativeGenerationPreview, type NativeGenerationProof, type NativeStreamEmotions, type NativeHypaProgress,
} from '../storage/nativeGeneration'
import { releaseUnselectedFileMCP } from './mcp/mcp'
import { serveNativeMcpPage } from './mcp/nativeMcp'
import { mcpToolsEnabled } from './mcp/toolUse'
import { capturePreparingProviders, captureStartedHost, pinNativeProviders, templateMonthNames } from './nativeHostCapture'
import type { startNativeEmotionHost, startNativeInferenceHost, startNativePluginHost } from './nativePluginHost'
import { newInlayMetadata } from './files/inlays'
import { isNativeLiveReplyOnScreen, noteStreamedReply } from './nativeLiveReply.svelte'
import { storeReplyImage } from './nativeReplyImage'
import { applyScriptRedraws } from './scriptDisplayRefresh'
import { createScriptErrorWindow } from './scriptErrorWindow'
import { noticeRegexTimeout, noticeScriptTimeout } from './scriptTimeoutNotice'
import { noteNativeSend } from './generationState'
import { interruptedMessage, isRequestTooLarge, lostExchangeMessage, unsupportedReplyMessage } from './nativeRefusalMessage'
import { getModuleMcps, getModuleTriggers } from './modules'

let hostInitialization: Promise<void> | undefined
function initializeHost(): Promise<void> {
    return hostInitialization ??= nativeGenerationHostInit(navigator.userAgent).catch(error => {
        hostInitialization = undefined
        throw error
    })
}

const terminal = (status: NativeGenerationStatus) =>
    status.phase !== 'reserved' && status.phase !== 'running' && !status.pendingCommit
const emptyContinueCode = 'continue-empty-conversation'
const emptyContinueMessage = 'Cannot continue an empty conversation'

function leaseDto(lease: PersistentRevisionLease): NativeGenerationLease {
    if (!hasNativePersistentRevisionLease(lease)) throw new Error('Native generation requires a native revision lease')
    return { token: lease[nativePersistentRevisionLease], revision: lease.revision }
}
// A limit that is met while the request is written has no stage, or that of the request triggers.
const refusalName = (category: string, field: string | null, stage: string | null) =>
    category === 'limit' && field && (!stage || stage === 'request') ? `limit:${field}` : field
// What the user reads when the app cannot generate this send, at reservation or while the send runs.
function unsupportedMessage(category: string, field: string | null, stage: string | null): string | null {
    if (category === 'context-limit') return language.errors.toomuchtoken
    if (category === 'type' && stage === 'request' && (field === 'header-name' || field === 'header-value')) {
        return language.risuNest.nativeGeneration.requestHeader
    }
    if (category === 'limit' && field === 'history') return language.errors.chatTooLong
    // The provider had begun to answer, so no setting or content of the chat is at fault.
    const limited = category === 'limit' || field === 'lua-host-limit'
    if (limited && (stage === 'body' || stage === 'output')) return language.risuNest.nativeGeneration.replyLimit
    if (['unsupported', 'unsupported-output', 'invalid', 'tokenizer', 'limit'].includes(category)) {
        return unsupportedReplyMessage(refusalName(category, field, stage))
    }
    return null
}
/** The revision of a commit that came between the pause of a try and its reservation. */
function newerRevision(error: unknown): number | undefined {
    if (!error || typeof error !== 'object' || !('code' in error) || error.code !== 'revision-conflict') return undefined
    const { expected, actual } = error as { expected?: number; actual?: number }
    return expected !== undefined && actual !== undefined && actual > expected ? actual : undefined
}
function failureMessage(status: Pick<NativeGenerationStatus, 'phase' | 'failure' | 'preparationError'>, storeBusy = false): string {
    if (status.phase === 'stale') return language.generationConversationChanged
    if (storeBusy && status.phase === 'interrupted') return language.risuNest.nativeGeneration.storeBusy
    if (status.failure) {
        if (status.failure.category === 'invalid' && status.failure.field === emptyContinueCode) return emptyContinueMessage
        const message = nativeGenerationFailureMessage(status.failure)
        if (message !== null) return message
        if (status.failure.category === 'plugin') {
            if (status.failure.stage === 'replacer-before' && status.failure.field === 'result') {
                return language.risuNest.plugins.generationPromptResult
            }
            if ((status.failure.stage === 'replacer-after' || status.failure.stage === 'preparation' || status.failure.stage === 'output')
                && status.failure.field === 'result') {
                return language.risuNest.plugins.generationTextResult
            }
            return language.risuNest.plugins.generationFailure
        }
        if (status.failure.category === 'interrupted' && status.failure.field === 'receive-pending') return language.risuNest.nativeGeneration.receiveInterrupted
        if (status.failure.category === 'interrupted' && status.failure.field === 'store-busy') return language.risuNest.nativeGeneration.storeBusy
        const unsupported = unsupportedMessage(status.failure.category, status.failure.field, status.failure.stage)
        if (unsupported !== null) return unsupported
        return interruptedMessage(`${status.failure.category}${status.failure.field ? `: ${status.failure.field}` : ''}`)
    }
    return interruptedMessage(status.preparationError?.kind ?? status.phase)
}
// Replies the TS route cannot read as a `fail` result: it throws, or it has no such reply.
const rejectedProviderDetails = new Set(['unsupported-reply', 'unexpected-tool-use', 'stream-reply', 'stream-content-type'])
/**
 * Whether the TS route reports this failure through its error response (`throwError`) and returns false, instead of
 * rejecting the send. A request function returns a provider failure as `fail`, except the Ollama SDK, which throws; a
 * stream fails as `fail` only when its response is rejected before the stream starts.
 */
function reportsFailure(failure: NativeGenerationFailure, streaming: boolean, options: NativeOllamaRouteOptions): boolean {
    switch (failure.category) {
        case 'context-limit': return true
        // A hanurai failure is alerted or thrown, never reported.
        case 'memory': return !options.hanuraiMemory
        case 'http': case 'decode': case 'network':
            return !options.ollamaSdk && failure.stage !== 'stream-json' && !rejectedProviderDetails.has(failure.field ?? '')
                && !(streaming && failure.category === 'network')
        default: return false
    }
}
// A reservation that cannot prepare this send answers with a validation code instead of a ticket.
function reservationFailureMessage(code: string): string | null {
    if (code === 'receive-pending') return language.risuNest.nativeGeneration.receiveInterrupted
    const [category, field] = code.split(/:(.*)/s)
    if (category !== 'invalid' && category !== 'tokenizer' && category !== 'context-limit') return null
    return nativeGenerationFailureMessage({ category, field: field ?? null, stage: 'preparation', httpStatus: null, sdkMessage: null })
        ?? unsupportedMessage(category, field ?? null, 'preparation')
}

/** Resolve script `@@emo` names against the stored character for this page's `CharEmotion` history. */
async function readEmotionImages(runtime: PersistentDataRuntime, characterId: string): Promise<[string, string][]> {
    let character: { type?: string; emotionImages?: [string, string][] } | undefined
    try { character = (await runtime.store.readCharacter(characterId))?.value }
    catch (error) { console.error(error) }
    return character?.type === 'simple' ? [] : character?.emotionImages ?? []
}

function recordEmotions(characterId: string, images: [string, string][], names: readonly string[]) {
    const emotions = get(CharEmotion)
    let changed = false
    for (const name of names) {
        const image = images.find(entry => entry[0] === name)
        if (!image) continue
        const history = emotions[characterId] ??= []
        if (history.length > 4) history.shift()
        history.push([image[0], image[1], Date.now()])
        changed = true
    }
    if (changed) CharEmotion.set(emotions)
}

type ViewResult = Awaited<ReturnType<typeof nativeGenerationEmotion>>
export type FinishNativeEmotion = (run: boolean, signal?: AbortSignal) => Promise<string | ViewResult['image']>

async function finishNativeEmotion(options: NativeOllamaRouteOptions, ticket: NativeGenerationTicket,
    local: boolean, plugins: ReturnType<typeof capturePreparingProviders> | undefined, imageView: boolean, run: boolean,
    signal = options.signal): Promise<string | ViewResult['image']> {
    const { runtime, target, authorityEpoch } = options
    const inlayMetadata = newInlayMetadata()
    const current = () => runtime.getStorageAuthorityEpoch() === authorityEpoch
    const cancel = (reason: 'user' | 'lifecycle' | 'authority') => {
        void retryNativeEnd(() => nativeGenerationCancel(ticket, reason)).catch(error => console.error(error))
    }
    const stop = () => cancel('user')
    let hidden = false
    let host: ReturnType<typeof startNativeEmotionHost> | undefined
    let hostFailure: { error: unknown } | undefined
    const hide = () => { hidden = true; host?.stop(); cancel('lifecycle') }
    let result: ViewResult
    window.addEventListener('pagehide', hide, { once: true })
    try {
        const start = run && (local || plugins) ? (await import('./nativePluginHost')).startNativeEmotionHost : undefined
        if (!run || hidden || signal?.aborted || !current()) {
            await nativeGenerationEmotion(ticket, null)
            return
        }
        signal?.addEventListener('abort', stop, { once: true })
        const history = imageView ? [] : get(CharEmotion)[target.characterId] ?? []
        const names = history.map(([name]) => name)
        // The view evicts the oldest entry before classification, including a miss.
        if (history.length > 4) history.shift()
        const reply = nativeGenerationEmotion(ticket, names)
        if (start) {
            host = start(ticket, () => runtime.assertPersistentMutationAllowed(authorityEpoch), local || !plugins ? undefined : { preparingProviders: plugins, target })
            void host.finished.catch(error => {
                hostFailure = { error }
                cancel('authority')
            })
        }
        result = await reply
        if (hidden || !current()) return
        if (result.cancelled) {
            // Stop, or a chat the user left, needs no notice.
            return hostFailure && !signal?.aborted && options.isPreparationTargetCurrent()
                ? lostExchangeMessage(hostFailure.error) : undefined
        }
        for (const image of result.images ?? []) await storeReplyImage(image, inlayMetadata, signal)
        if (hidden || !current()) return
        if (result.name !== undefined) {
            const images = await readEmotionImages(runtime, target.characterId)
            if (hidden || !current()) return
            recordEmotions(target.characterId, images, [result.name])
        }
    } catch (error) {
        // A lost response may already have consumed the ticket. Never reissue the request.
        cancel('authority')
        if (run && !hidden && !signal?.aborted && current()) return error instanceof Error ? error.message : String(error)
        return
    } finally {
        host?.stop()
        signal?.removeEventListener('abort', stop)
        window.removeEventListener('pagehide', hide)
    }
    if (result.thrown) throw new Error(result.error)
    if (signal?.aborted) return
    return imageView ? result.image ?? result.error : result.error
}

export interface NativeOllamaRouteOptions {
    onEmotionPending(finish: FinishNativeEmotion, imageView: boolean): void
    runtime: PersistentDataRuntime
    target: { characterId: string; conversationId: string }
    effectivePresetId: string
    intent: NativeSendIntent
    historyWindow?: NativeGenerationReserveRequest['historyWindow']
    captureSummaryAwareTotal?(revision: number): number | undefined
    blockPlugins?: boolean
    continuedMessageId?: string
    authorityEpoch: number
    signal?: AbortSignal
    /** Navigation after dispatch ends patch admission without revoking the executing owner. */
    /** `entering` checks what a try to have the run accepted starts from as well. An accepted run outlives a change of it. */
    isPreparationTargetCurrent(entering?: boolean): boolean
    /** Reads resident rows only and never materializes history. */
    residentNullishIndices(): readonly number[]
    onProgress?(completed: number): void
    rerollDeparture?: AbortSignal
    /** A new reservation consumes the previous ticket. Only a pending terminal reply can replace it. */
    onRerollOwner?(pending: NativeGenerationTicket | undefined): void
    onIgpPrimary?(messageId: string, speech: NativeGenerationStatus['speech'], chatOutputSampled: boolean,
        hostSignal: AbortSignal, ownsOutput: () => boolean, continuedIndex?: number): Promise<void>
    /** Returns what ends the page state allowed while the prepared ticket runs. */
    onPrepared?(status: NativeGenerationStatus): (() => void) | undefined
    /** The send's model uses the Ollama SDK, whose provider failures the TS route throws. */
    ollamaSdk?: boolean
    /** The send's memory is hanurai. */
    hanuraiMemory?: boolean
    /** Speaks a buffered reply before another choice's handlers or a later failure. */
    speakBufferedOutput?(speech: NonNullable<NativeGenerationStatus['speech']>): Promise<void>
}

function scriptBans(): string[] {
    const current = getDatabase().banCharacterset
    return Array.isArray(current) ? [...current] : []
}

// A streaming Send can still prepare buffered requests. Stop leaves some of them running.
function watchPreparationBans(ticket: NativeGenerationTicket, options: NativeOllamaRouteOptions, initial: string[]) {
    const request = { ticket, consumer: crypto.randomUUID(), serve: false, waitMs: 0, preparation: true as const }
    let accepted = initial
    let uncertain = false
    let sent = initial
    let latest = initial
    let publishing: Promise<void> | undefined
    let live = true
    let unsubscribe: (() => void) | undefined
    const changed = () => sent.length !== latest.length || sent.some((set, i) => set !== latest[i])
    const stop = () => {
        live = false
        unsubscribe?.()
        unsubscribe = undefined
    }
    const release = () => {
        if (!live) return
        stop()
        // Only native can tell whether the primary has already been issued before execute replies.
        void retryNativeEnd(() => nativeGenerationHostExchange({ ...request, releaseBanUpdates: true })).catch(() => {})
    }
    const publish = async () => {
        try {
            do {
                if (!options.isPreparationTargetCurrent()) return release()
                sent = latest
                const result = await nativeGenerationHostExchange({ ...request, banCharacterset: sent })
                if (result.state === 'idle') accepted = sent
                if (result.state === 'closed') stop()
            } while (live && changed())
        } catch {
            uncertain = true
            release()
        } finally {
            publishing = undefined
        }
    }
    unsubscribe = toStore(scriptBans).subscribe(bans => {
        latest = bans
        if (live && !publishing && changed()) publishing = publish()
    })
    const watchBuffered = async (abort: () => void) => {
        // An edit can reach the owner before dispatch but be acknowledged afterwards.
        if (publishing) await publishing
        if (uncertain) {
            // A lost acknowledgement can leave either list active on a retry.
            if (accepted.length || sent.length) abort()
            return
        }
        if (!accepted.length) return
        return watchNativeGenerationBans(accepted, getDatabase, abort)
    }
    return { stop, release, ready: publishing, watchBuffered, get live() { return live } }
}

/**
 * Runs the selected native route once. A reservation refusal comes before any native effect and returns `refused`, so
 * the send can take the JS route; any other failure never enters JS generation. `stopped` marks a send its start
 * trigger stopped. A failure the TS route shows without rejecting the send returns `error`, after the attempt is
 * adopted; `errorResponse` marks one it reports through its error response.
 */
export async function runNativeOllamaRoute(options: NativeOllamaRouteOptions): Promise<
    | { completed: true; message: string; messageId?: string; continuedIndex?: number; chatOutputSampled: boolean; resendChat?: boolean;
        ownsEmptyChoices?: () => Promise<boolean>; viewRow?: Message | null;
        followUp?: NonNullable<NativeGenerationStatus['followUp']> & { parentTicket: NativeGenerationTicket; messageId?: string; data: string };
        speech?: NonNullable<NativeGenerationStatus['speech']> }
    | { completed: false; stopped?: boolean }
    | { completed: false; error: string; errorResponse: boolean; generationInfo?: MessageGenerationInfo }
    | { refused: string }
> {
    const { runtime, signal } = options
    const target = Object.freeze({ characterId: options.target.characterId, conversationId: options.target.conversationId })
    const store = runtime.store
    let refused: string | undefined
    let storeBusy = false
    let ticket: NativeGenerationTicket | undefined
    let status: NativeGenerationStatus | undefined
    let guarded = false
    let releasePrepared: (() => void) | undefined
    let original: PersistentRevisionLease | undefined
    let witness: NativeGenerationWitness | undefined
    let cancellation: Promise<NativeGenerationStatus> | undefined
    let unwatchBans: (() => void) | undefined
    let preparationOnlyBans = false
    let cancelReason: 'user' | 'authority' | undefined
    let stoppedOnScreen: boolean | undefined
    let serveBeforeRequest = false
    let serveAfterRequest = false
    let serveEditProcess = false
    let serveEditOutput = false
    let servePageCalls = false
    let providerPins: ReturnType<typeof pinNativeProviders>
    let shownToolAlerts = 0
    let shownRedraws = 0
    let executing: Promise<NativeGenerationStatus> | undefined
    let openRequestPhase: (() => void) | undefined
    let serveBodyIntercepters = false
    let chatOutputSampled = false
    const luaErrorWindows = [createScriptErrorWindow(), createScriptErrorWindow(), createScriptErrorWindow()]
    const reportedLuaTimeouts = new Set<number>()
    let reportedRegexTimeout = false
    let preparingProviders: ReturnType<typeof capturePreparingProviders> | undefined
    let viewPlugins: typeof preparingProviders
    let pluginHost: ReturnType<typeof startNativePluginHost> | undefined
    let inferenceHost: ReturnType<typeof startNativeInferenceHost> | undefined
    let bans: ReturnType<typeof watchPreparationBans> | undefined
    let pageLost = false
    let progress: { open: boolean; miniMsg: string; msg: string; subMsg: string } | undefined
    let progressClosed = false
    const closeProgress = () => {
        progressClosed = true
        if (progress && get(hypaV3ProgressStore) === progress) {
            hypaV3ProgressStore.set({ open: false, miniMsg: '', msg: '', subMsg: '' })
        }
        progress = undefined
    }
    const showProgress = (update: NativeHypaProgress) => {
        if (update === null) return closeProgress()
        if ('stored' in update) {
            // A button that ends the wait may show only with what the trigger stored.
            if (ticket && hasAuthority()) runtime.followNativeGenerationCommit(ticket, update.stored)
            return
        }
        if (progressClosed) return
        const current = get(hypaV3ProgressStore)
        if (signal?.aborted || !hasAuthority() || !ownsOutput()
            || !options.isPreparationTargetCurrent() || (progress ? current !== progress : current.open)) return closeProgress()
        const queued = 'summary' in update ? update.summary : update.similarity
        const msg = 'summary' in update ? '[HypaV3] Summarizing...' : '[HypaV3] Similarity searching...'
        progress = { open: true, miniMsg: String(queued), msg, subMsg: `${queued} queued` }
        hypaV3ProgressStore.set(progress)
    }
    const losePage = () => {
        pageLost = true
        closeProgress()
        bans?.release()
    }
    const stopBans = () => {
        const preparation = bans
        bans?.stop()
        bans = undefined
        return preparation
    }
    const cancel = (requested: 'user' | 'authority') => {
        stopWatchingBans()
        closeProgress()
        if (!ticket) return undefined
        // A user Stop may still await a script or tool. A later hard cancellation must reach the owner.
        const reason = cancelReason === 'authority' ? 'authority' : requested
        if (cancellation && cancelReason === reason) return cancellation
        cancelReason = reason
        const ownedTicket = ticket
        // A repeated attempt still tells where the chat was at the press.
        stoppedOnScreen ??= isNativeLiveReplyOnScreen(target)
        const send = () => nativeGenerationCancel(ownedTicket, reason, reason === 'user' ? { onScreen: stoppedOnScreen } : undefined)
        // The page can stop serving an image while the status read is still asleep.
        cancellation = send().catch(error => {
            if (cancelReason !== reason || isUnknownNativeGenerationTicket(error)) throw error
            return send()
        }).catch(error => {
            if (cancelReason === reason && !isUnknownNativeGenerationTicket(error)) cancellation = undefined
            throw error
        })
        return cancellation
    }
    const abort = () => { void cancel('user')?.catch(() => {}) }
    const stopInference = () => {
        if (!inferenceHost) return
        inferenceHost.stop()
        inferenceHost = undefined
        window.removeEventListener('pagehide', loseInference)
    }
    // Cancels a send that has no reply to keep yet. The page can be behind the dispatch, so the core decides.
    const cancelUnsent = async () => {
        if (status?.dispatch === 'issued') return false
        const current = await retryNativeEnd(() => nativeGenerationCancelUnsent(ticket!))
        if (current.dispatch === 'issued') return false
        cancelReason = 'authority'
        cancellation = Promise.resolve(current)
        stopWatchingBans()
        closeProgress()
        return true
    }
    const loseInference = () => {
        const host = inferenceHost
        stopInference()
        void host?.release().catch(async error => {
            // Native would wait for this page's model before it sends the request.
            if (!pageLost && !isUnknownNativeGenerationTicket(error)) await cancelUnsent()
        }).catch(() => {})
    }
    signal?.addEventListener('abort', abort, { once: true })
    window.addEventListener('pagehide', losePage, { once: true })
    const assertAuthority = () => runtime.assertPersistentMutationAllowed(options.authorityEpoch)
    const stopWatchingBans = () => {
        unwatchBans?.()
        unwatchBans = undefined
    }
    const cancelBeforeReply = () => {
        stopWatchingBans()
        // Native may have accepted a reply already. Leave editing and an explicit Stop available.
        if (ticket && !cancellation) void nativeGenerationCancel(ticket, 'user', { beforeReply: true }).catch(() => {})
    }
    let onBanEdit = cancelBeforeReply
    const onProviderStart = () => {
        // Only the provider's reply tells us whether this attempt uses the bans.
        let edited = false
        onBanEdit = () => { edited = true }
        return (streaming: boolean) => {
            onBanEdit = cancelBeforeReply
            if (streaming) stopWatchingBans()
            else if (edited) {
                cancelBeforeReply()
                pluginHost?.stop()
            }
        }
    }
    const awaitingReply = (current: NativeGenerationStatus) => !current.streaming && !terminal(current)
        && current.output === 'none' && current.cancelDecision == null
    const hasAuthority = () => runtime.getStorageAuthorityEpoch() === options.authorityEpoch
    let emotionImages: Promise<[string, string][]> | undefined
    const getEmotionImages = () => emotionImages ??= readEmotionImages(runtime, target.characterId)
    let seenEmotions = 0
    const receiveStreamEmotions = async ({ count, names }: NativeStreamEmotions, isCurrent: () => boolean) => {
        if (count <= seenEmotions || !hasAuthority() || !ownsOutput()) return
        const images = await getEmotionImages()
        // A status read can overtake the live reader, or its view can unmount during the lookup.
        if (count <= seenEmotions || !isCurrent() || !hasAuthority() || !ownsOutput()) return
        const unseen = names.slice(seenEmotions - count)
        seenEmotions = count
        recordEmotions(target.characterId, images, unseen)
    }
    let processEmotions: Promise<void> | undefined
    const receiveStatus = async (current: NativeGenerationStatus, hostSignal?: AbortSignal) => {
        if (unwatchBans && !awaitingReply(current)) stopWatchingBans()
        if (!hasAuthority()) return current
        // The view shows the stored reply like a streamed one, also when it is adopted before its stream is followed.
        noteStreamedReply(current)
        // Status reads can overlap. Even Stop keeps matches from preparation, before any reply effects.
        const names = current.processEmotions
        if (names?.length) {
            processEmotions ??= getEmotionImages().then(images => {
                assertAuthority()
                recordEmotions(target.characterId, images, names)
            })
            await processEmotions
        }
        if (current.streamEmotions) await receiveStreamEmotions(current.streamEmotions, () => !hostSignal?.aborted)
        if (!hasAuthority()) return current
        const alerts = current.toolAlerts ?? []
        while (shownToolAlerts < alerts.length) alertError(alerts[shownToolAlerts++])
        if (signal?.aborted) return current
        const regexTimeout = current.regexTimeoutNotice && !reportedRegexTimeout
        const notices = [
            [current.luaRequestNotice, language.risuNest.luaRequestError],
            [current.luaOutputNotice, language.risuNest.luaOutputError],
            [current.luaOutputTriggerNotice, language.risuNest.luaOutputTriggerError],
        ] as const
        let scriptTimeout = false
        notices.forEach(([notice, title], step) => {
            try { luaErrorWindows[step](title, notice) } catch (error) { console.error(error) }
            if (!notice?.timedOut || reportedLuaTimeouts.has(step)) return
            reportedLuaTimeouts.add(step)
            scriptTimeout = true
        })
        // A window takes the place of a notice that was shown before it.
        if (regexTimeout) reportedRegexTimeout = true
        try {
            if (scriptTimeout && regexTimeout) alertToast(`${language.risuNest.scriptTimeout} ${language.regexScriptTimeout}`)
            else if (scriptTimeout) noticeScriptTimeout(false)
            else if (regexTimeout) noticeRegexTimeout()
        } catch (error) { console.error(error) }
        return current
    }
    // Follows an adoption, so the rows read what the scripts wrote. A later adoption refreshes the rows it changes.
    const showRedraws = () => {
        const redraw = status?.redraw
        if (!redraw || redraw.count <= shownRedraws || !hasAuthority()) return
        const unseen = redraw.rows.slice(shownRedraws - redraw.count)
        shownRedraws = redraw.count
        applyScriptRedraws(unseen)
    }
    const readStatus = async () => {
        assertAuthority()
        if (signal?.aborted || (cancelReason && !cancellation)) abort()
        const previous = status
        return receiveStatus(await retryNativeGenerationRead(() => nativeGenerationStatus(ticket!, previous ? 25_000 : undefined,
            previous ? observeNativeGenerationStatus(previous) : undefined)))
    }
    const readProof = async (ask: TakeoverAsk, live?: AbortSignal): Promise<NativeGenerationProof> => {
        live?.throwIfAborted()
        const read = (normalization?: Parameters<typeof nativeGenerationProof>[1]) =>
            retryNativeGenerationRead(() => ask(takeover => nativeGenerationProof(ticket!, normalization, takeover)), live)
        if (!original || !witness) return read()
        const current = await store.acquireCurrentRevision()
        try { return await read({ witness, original: leaseDto(original), current: leaseDto(current) }) }
        finally { await releasePersistentRevisionLease(current) }
    }
    /** Hands the ticket's commits so far to `use`, which adopts them or leaves them. */
    const withProof = <T>(use: (checkpoint: NativeGenerationProof) => Promise<T>, live?: AbortSignal): Promise<T> =>
        runtime.withNativeGenerationProof(ticket!, ask => readProof(ask, live), use)
    // Status, the next editoutput listener and IGP can all observe the same issued reply.
    let projected: { revision: number; done: Promise<void> } | undefined
    const adopt = (checkpoint: NativeGenerationProof, beforeNewerReply?: () => Promise<void>) => {
        if (checkpoint.at !== 'issued' || checkpoint.outputMessageId === null) {
            return runtime.adoptNativeGenerationCommit(checkpoint, beforeNewerReply)
        }
        if (!projected || checkpoint.revision > projected.revision) {
            projected = { revision: checkpoint.revision, done: runtime.adoptNativeGenerationCommit(checkpoint, beforeNewerReply) }
        }
        return projected.done
    }
    let consumedChoices = 0
    let primary: { message: string; messageId: string; continuedIndex?: number } | undefined
    // The end of the page can cancel this ticket before the host sees the cancellation.
    const ownsOutput = () => runtime.getNativeGenerationGuards().some(entry =>
        entry.ticket.epoch === ticket!.epoch && entry.ticket.sequence === ticket!.sequence
        && entry.characterId === target.characterId && entry.conversationId === target.conversationId
        && entry.state === 'holding' && !entry.cancelled)
    let hostFailure: { error: unknown } | undefined
    // A closed page, an edit or a change of chat ends the host too, and the user already knows of those.
    let left = false
    const noteHostFailure = (error: unknown) => {
        if (pageLost || !ownsOutput() || error instanceof PersistentMutationFencedError) left = true
        else {
            // A reply that needed nothing more from this page completes without a notice.
            console.error(error)
            hostFailure = { error }
        }
    }
    const endWithHost = (host: ReturnType<typeof startNativePluginHost>) => {
        void host.finished.catch(async error => {
            noteHostFailure(error)
            // A release cannot cost a reply, so an answer that never came leads there too.
            if (await cancelUnsent().catch(() => false)) return
            // The provider is paid, so the core goes on without this page. The next document serves the reply of a closing
            // one, unless it was stopped.
            if (!pageLost || cancellation) await host.release()
        }).catch(() => {})
    }
    const avatarTarget = {
        characterId: target.characterId,
        assertCurrent(preparing: boolean) {
            assertAuthority()
            if (pageLost || !ownsOutput() || (preparing && !options.isPreparationTargetCurrent())) throw new PersistentMutationFencedError()
        },
    }
    const requestPatch = {
        ...target,
        assertCurrent() {
            signal?.throwIfAborted()
            assertAuthority()
            if (pageLost || !ownsOutput() || !options.isPreparationTargetCurrent()) throw new PersistentMutationFencedError()
        },
        assertProjected() {
            // A plugin can catch a failed publication. Do not continue with an obsolete working set.
            if (!hasAuthority() || runtime.pendingWorkingSetRefreshRevision !== null) throw new PersistentMutationFencedError()
        },
    }
    // A streamed Continue retains an imported ID that can occur earlier in the conversation.
    const readOutput = async ({ messageId, continuedMessageId, imageView }: NativeGenerationStatus) => {
        const replaced = messageId === continuedMessageId
        const output = await store.readConversationWindow({ ...target, anchorMessageId: messageId, before: 0, after: 0, limit: 1,
            ...((replaced || imageView) && { anchorOccurrence: 'last' as const }) })
        const row = output?.value.messages.find(row => row.chatId === messageId)
        return { row, continuedIndex: replaced && row ? output?.value.startIndex : undefined }
    }
    const igpPrimary = async (messageId: string, outputHash: string, hostSignal: AbortSignal) => {
        assertAuthority()
        const current = await receiveStatus(await retryNativeGenerationRead(() => nativeGenerationStatus(ticket!), hostSignal), hostSignal)
        if (primary || current.messageId !== messageId || current.output !== 'committed' || current.phase !== 'running') {
            throw new PersistentMutationFencedError()
        }
        await withProof(async committed => {
            hostSignal.throwIfAborted()
            if (committed.at !== 'issued' || committed.outputMessageId !== messageId) throw new PersistentMutationFencedError()
            await adopt(committed)
        }, hostSignal)
        const { row, continuedIndex } = await readOutput(current)
        // Another writer took the row or changed its text. Native ends the send as stale at its next step.
        if (!row) return
        const hash = new Sha256()
        hash.update(row.data)
        const digest = Array.from(hash.digestSync(), byte => byte.toString(16).padStart(2, '0')).join('')
        if (digest !== outputHash) return
        assertAuthority()
        hostSignal.throwIfAborted()
        signal?.throwIfAborted()
        // The last spoken result precedes any output trigger. Listeners see the committed row.
        primary = { messageId, message: current.speech?.at(-1)?.text ?? row.data, continuedIndex }
        if (!ownsOutput()) throw new PersistentMutationFencedError()
        options.rerollDeparture?.throwIfAborted()
        await speaking
        if (choiceFailure) throw choiceFailure.error
        await options.onIgpPrimary?.(messageId, current.speech?.slice(consumedChoices), chatOutputSampled, hostSignal, ownsOutput, continuedIndex)
        options.rerollDeparture?.throwIfAborted()
    }
    let choiceFailure: { error: unknown } | undefined
    let speaking: Promise<void> | undefined
    // As TS does, speaks a stored reply while its output trigger can still wait. The status can show a choice before its
    // `beforeNextChoice` arrives.
    const speakStored = (current: NativeGenerationStatus) => {
        const speech = current.speech?.slice(consumedChoices)
        if (primary || !speech?.length || speech.some(item => item.streamed) || signal?.aborted
            || options.rerollDeparture?.aborted || !ownsOutput()) return
        consumedChoices += speech.length
        speaking = Promise.resolve(speaking).then(() => options.speakBufferedOutput?.(speech))
            .catch(error => { if (!signal?.aborted) choiceFailure ??= { error } })
    }
    let hookedChoices = 0
    const beforeNextChoice = async (text: string | undefined, live: AbortSignal, listenerCommitted: boolean) => {
        try {
            if (listenerCommitted || hookedChoices === 0) {
                await withProof(async checkpoint => {
                    signal?.throwIfAborted()
                    live.throwIfAborted()
                    if (checkpoint.at !== 'issued' || (text !== undefined && checkpoint.outputMessageId === null)) {
                        throw new Error('Missing native generation checkpoint')
                    }
                    await adopt(checkpoint)
                }, live)
            }
            signal?.throwIfAborted()
            live.throwIfAborted()
            assertAuthority()
            if (!ownsOutput() || text === undefined) return ownsOutput
            // A disabled or offscreen utterance is also final. A later setting change affects only later choices.
            if (hookedChoices++ < consumedChoices) {
                await speaking
                if (choiceFailure) throw choiceFailure.error
            } else {
                consumedChoices++
                if (!options.rerollDeparture?.aborted) await options.speakBufferedOutput?.([{ text, streamed: false }])
            }
            signal?.throwIfAborted()
            return ownsOutput
        } catch (error) {
            if (!ownsOutput()) return ownsOutput
            if (!live.aborted && !signal?.aborted) choiceFailure = { error }
            throw error
        }
    }
    const settle = (final: NativeGenerationStatus) => {
        if (final.rerollPending) options.onRerollOwner?.(ticket)
        return runtime.settleNativeGeneration(final)
    }
    // Native could not store what this send left, so only its own conversation waits for the next process.
    const leaveStalled = (stalled: NativeGenerationStatus) => {
        runtime.followStalledNativeGeneration(stalled)
        options.onRerollOwner?.(ticket)
        return { completed: false as const, error: stalledRecoveryMessage(stalled.replyKept ? 'stalled-reply' : 'stalled') }
    }
    try {
        // The reply could not be stored either, so end the send before its request.
        if (await runtime.receiveInterrupted()) throw new Error(language.risuNest.nativeGeneration.receiveInterrupted)
        await waitForPluginStart(signal)
        noteNativeSend(target)
        const captureHost = () => {
            const host = {
                ...captureStartedHost(undefined, 'send', true),
                ...(options.blockPlugins && { blockPlugins: true }),
                monthNames: templateMonthNames(),
                hanuraiContextLimitError: language.errors.toomuchtoken,
                httpErrorPrefix: language.errors.httpError,
                localMiniLM: true as const,
                localDistilBart: true as const,
                emotionMiniLM: true as const,
                imageView: true as const,
                pageCalls: true as const,
            }
            preparingProviders = capturePreparingProviders(host.plugins)
            serveBeforeRequest = (host.plugins?.replacerBeforeRequest ?? 0) > 0
            serveAfterRequest = (host.plugins?.replacerAfterRequest ?? 0) > 0
            serveEditProcess = (host.plugins?.editProcess ?? 0) > 0
            serveBodyIntercepters = (host.plugins?.bodyIntercepters ?? 0) > 0
            viewPlugins = serveBeforeRequest || serveAfterRequest || serveBodyIntercepters || host.plugins?.viewProviders?.length
                || (mcpToolsEnabled(getDatabase(), 'emotion') && getModuleMcps().length)
                ? preparingProviders : undefined
            chatOutputSampled = (host.plugins?.chatOutput ?? 0) > 0
            serveEditOutput = (host.plugins?.editOutput ?? 0) > 0
            providerPins = pinNativeProviders(host.plugins)
            return host
        }
        // Each try takes its own pause, so edits are saved in between and a try starts from what the writer left.
        // A preset that is chosen meanwhile is for the next send, so the page is read only while the own one is selected.
        // The first pause can already wait for the writer.
        let host = options.isPreparationTargetCurrent(true) ? captureHost() : undefined
        let waited = false
        await onceStoreFree(() => runtime.withPausedPersistentWrites('native-ollama-send', async token => {
            assertAuthority()
            if (signal?.aborted) return
            if (!options.isPreparationTargetCurrent(!waited)) throw new PersistentMutationFencedError()
            if (options.continuedMessageId !== undefined) {
                const tail = await store.readConversationWindow({
                    ...target, anchorMessageId: options.continuedMessageId, anchorOccurrence: 'last', before: 0, after: 0, limit: 1,
                })
                if (tail && tail.revision !== token.revision) throw { code: 'revision-conflict', expected: token.revision, actual: tail.revision }
                if (!tail || tail.value.hasMoreAfter
                    || tail.value.messages[0]?.chatId !== options.continuedMessageId) return
            }
            if (!store.readLibraryIdentity || !store.lwwBindingState) throw new Error('Native generation storage is unavailable')
            const libraryIdentity = await store.readLibraryIdentity()
            const binding = await store.lwwBindingState()
            await initializeHost()
            runtime.assertNativeGenerationPreparationCurrent(token)
            if (signal?.aborted) return
            if (!options.isPreparationTargetCurrent()) throw new PersistentMutationFencedError()
            const summaryAwareTotal = options.intent.kind === 'ordinary' && !options.historyWindow
                ? options.captureSummaryAwareTotal?.(token.revision) : undefined
            if (pluginStartupGate.holding) throw new Error(language.risuNest.pluginStartup.requestRefused)
            if (options.isPreparationTargetCurrent(true)) host = captureHost()
            if (!host) throw new PersistentMutationFencedError()
            const reservation = await nativeGenerationReserveOllama({
                ...target, expectedRevision: token.revision, libraryIdentity,
                bindingAuthority: binding.targetAuthority, effectivePresetId: options.effectivePresetId,
                intent: options.intent, host: { ...host, ...(summaryAwareTotal !== undefined && { summaryAwareTotal }) },
                ...(options.historyWindow && { historyWindow: options.historyWindow }),
            })
            if ('unsupported' in reservation) {
                refused = reservation.unsupported
                return
            }
            ticket = reservation.ticket
            options.onRerollOwner?.(undefined)
            servePageCalls = reservation.pageCalls === true
            runtime.assertNativeGenerationPreparationCurrent(token)
            if (!options.isPreparationTargetCurrent()) throw new PersistentMutationFencedError()
            runtime.installNativeGenerationGuard(ticket, target, nativeGenerationPreparationGuardKeys(target, reservation.recordKeys))
            guarded = true
            original = await store.acquireRevision(token.revision)
            witness = await nativeGenerationCaptureWitness(ticket, leaseDto(original), options.residentNullishIndices().slice(0, 128))
            const startInference = reservation.localEmbedding || reservation.localSummary
                ? (await import('./nativePluginHost')).startNativeInferenceHost : undefined
            runtime.assertNativeGenerationPreparationCurrent(token)
            if (pageLost || !options.isPreparationTargetCurrent()) throw new PersistentMutationFencedError()
            preparationOnlyBans = reservation.preparationOnlyBans === true
            bans = watchPreparationBans(ticket, options, reservation.banCharacterset ?? [])
            if (bans.ready) {
                await bans.ready
                runtime.assertNativeGenerationPreparationCurrent(token)
                if (!bans.live || !options.isPreparationTargetCurrent()) throw new PersistentMutationFencedError()
            }
            if (signal?.aborted || cancellation) {
                status = await cancel('user')!
            } else {
                // A new selection can drop the directory grant even when no page host will run.
                releaseUnselectedFileMCP()
                // A lost execute reply is recovered by status, never by executing again. The preparation runs after
                // the pause ends, so a plugin it calls can read and write through the save queue.
                if (reservation.remoteMcp) serveNativeMcpPage()
                executing = nativeGenerationExecute(ticket, showProgress).finally(closeProgress)
                void executing.catch(() => {})
                if (startInference) {
                    const ownedTicket = ticket
                    // Native still receives Stop. Hanurai keeps serving preparation until memory finishes.
                    const preparationSignal = reservation.finishLocalEmbeddingOnStop ? undefined : signal
                    const preparationHost = startInference(ownedTicket, {
                        localSummary: reservation.localSummary,
                        localEmbedding: reservation.localEmbedding,
                        assertCurrent() {
                            assertAuthority()
                            const preparing = status?.dispatch !== 'issued'
                            if ((preparing && !options.isPreparationTargetCurrent()) || !runtime.getNativeGenerationGuards().some(entry =>
                                entry.state === 'holding' && !entry.cancelled
                                && entry.ticket.epoch === ownedTicket.epoch && entry.ticket.sequence === ownedTicket.sequence
                                && entry.characterId === target.characterId && entry.conversationId === target.conversationId)) {
                                throw new PersistentMutationFencedError()
                            }
                        },
                    }, preparationSignal)
                    inferenceHost = preparationHost
                    window.addEventListener('pagehide', loseInference, { once: true })
                    void preparationHost.finished.catch(error => {
                        if (inferenceHost !== preparationHost) return
                        noteHostFailure(error)
                        loseInference()
                    })
                }
            }
        }).catch(async error => {
            const newer = ticket ? undefined : newerRevision(error)
            if (newer === undefined) throw error
            await runtime.adoptObservedRevision(newer)
            throw { code: 'commit-busy', message: 'Another writer committed before the reservation' }
        }), () => {
            if (ticket || signal?.aborted) return false
            waited = true
            if (!options.isPreparationTargetCurrent()) throw new PersistentMutationFencedError()
            return true
        })
        if (refused !== undefined) return { refused }
        if (!ticket) return { completed: false }
        const outputTicket = ticket
        const outputTarget = serveEditOutput ? {
            ...target,
            isCurrent(messageId: string, replaceTail?: true) {
                if (pageLost || signal?.aborted || !status || !hasAuthority() || !ownsOutput() || !options.isPreparationTargetCurrent()) return false
                if (!replaceTail) return options.intent.kind === 'ordinary' && status.messageId === messageId
                // A plugin provider can open its stream before the page observes the new delivery mode.
                return options.intent.kind === 'continue' && status.phase === 'running' && status.dispatch === 'issued'
                    && status.cancelDecision === null && status.ticket.epoch === outputTicket.epoch && status.ticket.sequence === outputTicket.sequence
                    && status.characterId === target.characterId && status.conversationId === target.conversationId
                    && status.continuedMessageId === messageId && (!status.streaming || status.messageId === messageId)
                    && (options.continuedMessageId === undefined || options.continuedMessageId === messageId)
            },
        } : undefined
        if (executing) {
            if ((serveEditProcess && !signal?.aborted) || servePageCalls) {
                const { startNativePluginHost } = await import('./nativePluginHost')
                // Trigger and summary callbacks run during preparation. The main request waits for commit adoption.
                const requestPhase = new Promise<void>(resolve => { openRequestPhase = resolve })
                // A trigger dialog or running tool can still finish after Stop.
                pluginHost = startNativePluginHost(ticket, servePageCalls ? undefined : signal, {
                    requestPhase, requestPatch, outputTarget, avatarTarget, beforeNextChoice, igpPrimary,
                    providerPins, preparingProviders, onProviderStart, target, pageLost, callStop: signal,
                })
                endWithHost(pluginHost)
            }
            // TS holds the conversation's compatibility pin while `editprocess` handlers build the prompt.
            const session = serveEditProcess ? runtime.getActiveConversationSession() : null
            const pin = session?.isActive && session.characterId === target.characterId
                && session.conversationId === target.conversationId ? session.acquirePin('compatibility') : null
            try { status = await receiveStatus(await executing) }
            catch (error) {
                status = await readStatus()
                if (status.phase === 'reserved') throw error
                storeBusy = isStoreBusy(error)
            }
            finally { pin?.release() }
        }
        if (!status) status = await readStatus()
        while (status.dispatch !== 'issued' && !terminal(status) && !status.recovering) status = await readStatus()
        // The first text is read beside the takeover of what the preparation stored, and shows after it. A reply that
        // does not stream is followed after the takeover, which places unsaved rows as if there were no reply yet.
        if (status.streaming) runtime.followNativeGenerationStream(status, receiveStreamEmotions)
        const preparation = stopBans()
        if (preparation && !preparationOnlyBans && !cancellation && awaitingReply(status)) {
            unwatchBans = await preparation.watchBuffered(() => onBanEdit())
        }
        // Native closes the embedding port after preparation unless output scripts can still use it.
        await withProof(async initialProof => {
            // A fast tool round may have already committed a reply since the dispatch status.
            const refreshStatus = async () => {
                status = await receiveStatus(await retryNativeGenerationRead(() => nativeGenerationStatus(ticket!)))
            }
            if (!terminal(status!) && (initialProof.at !== 'issued' || initialProof.receipts.output)) await refreshStatus()
            await adopt(initialProof, terminal(status!) ? undefined : refreshStatus)
        })
        showRedraws()
        openRequestPhase?.()
        options.onProgress?.(1)
        runtime.followNativeGenerationStream(status, receiveStreamEmotions)
        if (status.recovering) return leaveStalled(status)
        if (!pluginHost && (providerPins || serveBeforeRequest || serveBodyIntercepters || (serveAfterRequest && !status.streaming) || serveEditOutput) && !terminal(status) && !signal?.aborted) {
            const { startNativePluginHost } = await import('./nativePluginHost')
            pluginHost = startNativePluginHost(ticket, signal, {
                requestPatch, outputTarget, avatarTarget, beforeNextChoice, igpPrimary, providerPins, onProviderStart, pageLost,
            })
            // A transport error must end the owner's wait as well.
            endWithHost(pluginHost)
        }
        releasePrepared = options.onPrepared?.(status)
        // TS holds the conversation's compatibility pin while `editoutput` handlers read the reply.
        const session = serveEditOutput && !terminal(status) ? runtime.getActiveConversationSession() : null
        const outputPin = session?.isActive && session.characterId === target.characterId
            && session.conversationId === target.conversationId ? session.acquirePin('compatibility') : null
        try {
            while (!terminal(status) && !status.recovering) {
                // A trigger can wait on the page while the same first choice gains a newer receipt.
                if (status.phase === 'running' && status.dispatch === 'issued' && !status.pendingCommit
                    && status.output === 'committed' && status.checkpoint === '1' && status.committedRevision !== null
                    && (!projected || status.committedRevision > projected.revision)
                    && (status.cancelDecision === null || status.cancelDecision === 'user') && ownsOutput()) {
                    const { messageId, committedRevision } = status
                    await withProof(async saved => {
                        // The owner may have settled or begun another write since the status read.
                        if (saved.at === 'issued' && saved.outputMessageId === messageId
                            && saved.revision >= committedRevision && ownsOutput()) {
                            await adopt(saved)
                        }
                    })
                }
                speakStored(status)
                showRedraws()
                status = await readStatus()
                runtime.followNativeGenerationStream(status, receiveStreamEmotions)
            }
        } finally { outputPin?.release() }
        if (status.recovering) return leaveStalled(status)
        stopInference()
        if (status.emotionPending) {
            const owner = ticket
            const local = status.emotionLocalEmbedding === true
            const imageView = status.imageView === true
            const plugins = viewPlugins
            options.onEmotionPending((run, signal) => finishNativeEmotion(options, owner, local, plugins, imageView, run, signal), imageView)
        }
        assertAuthority()
        const settlement = await settle(status)
        showRedraws()
        if (settlement !== 'released') throw new Error('Native generation requires recovery before editing can continue')
        if (!signal?.aborted) await speaking
        if (choiceFailure) throw choiceFailure.error
        // The names belong to the adopted reply, even when the send then fails or stops.
        if (status.output === 'committed' && status.emotions?.length) {
            const images = await readEmotionImages(runtime, target.characterId)
            assertAuthority()
            recordEmotions(target.characterId, images, status.emotions)
        }
        options.onProgress?.(2)
        const speech = status.speech?.slice(consumedChoices)
        if (!primary && !options.rerollDeparture?.aborted && status.phase === 'failed'
            && status.output === 'committed' && speech?.some(item => !item.streamed)) {
            await options.speakBufferedOutput?.(speech)
        }
        // Without a reply, TS ends a send whose output trigger removed the last message in silence.
        if (status.phase === 'stale' && status.output === 'emptyChoices') return { completed: false }
        // The core only knows that a step of this page got no answer. The page knows why, or that the user left.
        if (status.phase === 'failed' && (status.failure?.field === 'lost' || status.failure?.field === 'renderer')
            && (hostFailure || left || pageLost)) {
            return hostFailure && !signal?.aborted ? { completed: false, error: lostExchangeMessage(hostFailure.error) } : { completed: false }
        }
        // TS alerts a reply the conversation lost, and reports these failures, without rejecting the send.
        const info = status.phase === 'failed' ? status.errorInfo : undefined
        if (!signal?.aborted && (status.phase === 'stale'
            || (status.phase === 'failed' && status.failure && (info?.returnedFailure ?? reportsFailure(status.failure, status.streaming, options))))) {
            return {
                completed: false, error: failureMessage(status), errorResponse: status.phase === 'failed',
                ...(info && { generationInfo: {
                    generationId: info.generationId, model: info.model, inputTokens: info.inputTokens,
                    outputTokens: info.outputTokens, maxContext: info.maxContext,
                    ...(info.tokenBreakdown && { tokenBreakdown: info.tokenBreakdown }),
                    stageTiming: { stage1: info.stage1, stage2: 0, stage3: 0, stage4: 0 },
                } }),
            }
        }
        if (status.phase === 'failed' || status.phase === 'interrupted' || status.phase === 'stale') throw new Error(failureMessage(status, storeBusy))
        if (status.phase === 'cancelled' && !signal?.aborted && !options.rerollDeparture?.aborted) {
            if (hostFailure) return { completed: false, error: lostExchangeMessage(hostFailure.error) }
            // Native gave the reply up by itself, such as when it held this page for gone.
            if (status.cancelDecision === 'authority' && !left && !pageLost && options.isPreparationTargetCurrent()) {
                return { completed: false, error: failureMessage({ phase: 'interrupted', failure: null, preparationError: null }) }
            }
        }
        if (status.phase !== 'completed' || signal?.aborted) return { completed: false, stopped: status.stopped === true }
        if (status.output === 'emptyChoices') {
            if (!status.resendChat && !status.emotionPending) return { completed: true, message: '', chatOutputSampled }
            // With no generated row, the output trigger owns the existing tail or the still-empty conversation.
            const readTail = async () => (await store.readConversationWindow({ ...target, limit: 1 }).catch(() => null))?.value
            const originalTail = await readTail()
            if (!originalTail || (originalTail.totalMessages && !originalTail.messages[0])) return { completed: false }
            const ownsEmptyChoices = async () => {
                const current = await readTail()
                if (!current || current.totalMessages !== originalTail.totalMessages) return false
                if (!current.totalMessages) return true
                const previous = originalTail.messages[0]
                const tail = current.messages[0]
                return !!tail && tail.chatId === previous.chatId && tail.role === previous.role && tail.data === previous.data
            }
            return { completed: true, message: '', chatOutputSampled, ownsEmptyChoices,
                ...(status.resendChat && { resendChat: true }),
                ...(status.emotionPending && { viewRow: originalTail.messages[0] ?? null }) }
        }
        if (status.output !== 'committed') throw new Error('Native generation completed without an attached output')
        // The notification uses the spoken reply, but the view belongs to the final stored row after IGP.
        const presented = primary && !status.resendChat && !status.followUp ? primary : undefined
        if (presented && !status.emotionPending) return { completed: true, ...presented, chatOutputSampled: false }
        const { row, continuedIndex } = await readOutput(status)
        // The next Continue takes the last message, which an output trigger may have added after the reply.
        const tail = status.followUp && (await store.readConversationWindow({ ...target, limit: 1 }))?.value.messages[0]
        return { completed: true, message: presented?.message ?? row?.data ?? '', messageId: row?.chatId, continuedIndex,
            chatOutputSampled: !primary && chatOutputSampled,
            ...(status.emotionPending && { viewRow: row }),
            ...(status.resendChat && { resendChat: true }),
            ...(status.followUp && { followUp: { ...status.followUp, parentTicket: ticket, messageId: tail?.chatId, data: tail?.data ?? '' } }),
            ...(!primary && speech && { speech }) }
    } catch (error) {
        if (ticket && status?.pendingCommit && hasAuthority()) {
            // Native may give the commit up only after this failure.
            try { status = await receiveStatus(await nativeGenerationStatus(ticket)) } catch {}
            if (status.recovering) return leaveStalled(status)
        }
        if (ticket && (!status || !terminal(status))) {
            // This failure tears down the pumps that a live script can still need after Stop.
            const abandoningHost = (servePageCalls && !!executing) || !!inferenceHost
            try { status = await cancel(signal?.aborted && !abandoningHost ? 'user' : 'authority')! } catch {}
        }
        if (guarded && runtime.getNativeGenerationGuards().some(entry => entry.ticket.epoch === ticket!.epoch && entry.ticket.sequence === ticket!.sequence)) {
            try {
                if (status && terminal(status)) await settle(status)
                else await runtime.settleNativeGeneration({ ...target, ticket: ticket!, phase: 'failed', pendingCommit: false, streaming: false,
                    output: 'unavailable', committedRevision: status?.committedRevision })
            } catch {
                await runtime.settleNativeGeneration({ ...target, ticket: ticket!, phase: 'failed', pendingCommit: false, streaming: false,
                    output: 'unavailable', committedRevision: status?.committedRevision })
            }
        }
        if (isStoreBusy(error)) throw new Error(language.risuNest.nativeGeneration.storeBusy)
        if (error && typeof error === 'object' && 'code' in error && error.code === 'validation' && 'message' in error) {
            if (!ticket && options.intent.kind === 'continue' && options.intent.parentTicket
                && error.message === 'native-generation:auto-continue-parent') return { completed: false }
            if (error.message === `native-generation:invalid:${emptyContinueCode}`) throw new RangeError(emptyContinueMessage)
            // The page is free, so only a send that an ended process left can still hold the conversation.
            if (error.message === 'native-generation:target-active') throw new Error(stalledRecoveryMessage(runtime.getStalledNativeSend(target) ?? 'stalled'))
            if (!ticket && typeof error.message === 'string' && error.message.startsWith('native-generation:')) {
                const code = error.message.slice('native-generation:'.length)
                const message = reservationFailureMessage(code)
                if (message !== null && code.split(':', 1)[0] === 'context-limit' && !signal?.aborted) {
                    return { completed: false, error: message, errorResponse: true }
                }
                if (message !== null) throw new Error(message)
            }
        }
        throw error
    } finally {
        window.removeEventListener('pagehide', losePage)
        closeProgress()
        stopBans()
        stopWatchingBans()
        stopInference()
        pluginHost?.stop()
        releasePrepared?.()
        signal?.removeEventListener('abort', abort)
        if (original) await releasePersistentRevisionLease(original)
    }
}

export interface NativeOllamaPreviewOptions {
    runtime: PersistentDataRuntime
    target: { characterId: string; conversationId: string }
    effectivePresetId: string
    intent: NativeSendIntent
    kind: 'prompt' | 'body'
    authorityEpoch: number
    /** `entering` checks what a try to have the run accepted starts from as well. An accepted run outlives a change of it. */
    isPreparationTargetCurrent(entering?: boolean): boolean
}

/**
 * Returns the formatted prompt or request body without committing preview effects. Plugins may still save directly.
 * A refusal returns `refused`, so the preview takes the JS route. `stopped` marks a preview its start trigger stopped.
 */
export async function runNativeOllamaPreview(options: NativeOllamaPreviewOptions): Promise<
    Exclude<NativeGenerationPreview, { failure: unknown } | { unsupported: string }> | { refused: string }
> {
    const { runtime, target } = options
    const store = runtime.store
    let reply: NativeGenerationPreview
    try {
        const assertTarget = (entering?: boolean) => {
            runtime.assertPersistentMutationAllowed(options.authorityEpoch)
            if (!options.isPreparationTargetCurrent(entering)) throw new PersistentMutationFencedError()
        }
        await waitForPluginStart()
        const preview = await runtime.withPausedPersistentWrites('native-ollama-preview', async token => {
            assertTarget(true)
            if (!store.readLibraryIdentity || !store.lwwBindingState) throw new Error('Native generation storage is unavailable')
            const libraryIdentity = await store.readLibraryIdentity()
            const binding = await store.lwwBindingState()
            await initializeHost()
            const { captureNativePreviewHooks, serveNativePreview } = await import('./nativePluginHost')
            runtime.assertNativeGenerationPreparationCurrent(token)
            assertTarget()
            if (pluginStartupGate.holding) throw new Error(language.risuNest.pluginStartup.requestRefused)
            const host = captureStartedHost(undefined, 'send', true)
            const hooks = captureNativePreviewHooks(host.plugins, options.kind)
            let { revision, mutationGeneration } = token
            const assertCurrent = () => {
                assertTarget()
                if (revision !== runtime.revision || mutationGeneration !== runtime.mutationGeneration) throw new PersistentMutationFencedError()
            }
            const afterHook = () => {
                assertTarget()
                revision = runtime.revision
                mutationGeneration = runtime.mutationGeneration
            }
            const run = async () => {
                assertCurrent()
                const session = hooks.editProcess ? runtime.getActiveConversationSession() : null
                const pin = session?.isActive && session.characterId === target.characterId
                    && session.conversationId === target.conversationId ? session.acquirePin('compatibility') : null
                try {
                    const operation = crypto.randomUUID()
                    const result = await serveNativePreview(operation, nativeGenerationPreview({
                        operation,
                        ...target, expectedRevision: revision, libraryIdentity,
                        bindingAuthority: binding.targetAuthority, effectivePresetId: options.effectivePresetId,
                        intent: options.intent, kind: options.kind,
                        host: {
                            ...host,
                            monthNames: templateMonthNames(),
                            hanuraiContextLimitError: language.errors.toomuchtoken,
                            localMiniLM: true,
                            localDistilBart: true,
                            pageCalls: true,
                        },
                    }), {
                        ...hooks, target, assertTarget, assertCurrent, afterHook, localMiniLM: true, localSummary: true,
                        recordProcessEmotions: async (names, assertLive) => {
                            const images = await readEmotionImages(runtime, target.characterId)
                            assertLive()
                            recordEmotions(target.characterId, images, names)
                        },
                    })
                    assertCurrent()
                    return result
                } finally { pin?.release() }
            }
            const triggers = getCurrentCharacter()?.triggerscript?.length || getModuleTriggers().length
            const tools = getModuleMcps().length
            if (tools) serveNativeMcpPage()
            // A plugin, trigger or tool client can await a write on this same queue. Start its preview only after releasing the pause.
            return hooks.editProcess || hooks.beforeRequest || hooks.afterRequest || hooks.preparing || triggers || tools ? run : run()
        })
        reply = typeof preview === 'function' ? await preview() : preview
    } catch (error) {
        if (error && typeof error === 'object' && 'code' in error && error.code === 'validation' && 'message' in error
            && error.message === `native-generation:invalid:${emptyContinueCode}`) throw new RangeError(emptyContinueMessage)
        throw error
    }
    if ('unsupported' in reply) return { refused: reply.unsupported }
    if ('failure' in reply) {
        const { category, field, stage } = reply.failure
        // A preview fits less than a request does.
        if (isRequestTooLarge(refusalName(category, field, stage))) return { refused: 'preview-limit' }
        throw new Error(failureMessage({ phase: 'failed', failure: reply.failure, preparationError: null }))
    }
    return reply
}
