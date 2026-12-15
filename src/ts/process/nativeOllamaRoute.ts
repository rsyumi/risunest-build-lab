import { get, toStore } from 'svelte/store'
import { Sha256 } from '@aws-crypto/sha256-js'
import { language } from 'src/lang'
import { alertError, alertStore, alertToast } from '../alert'
import { CharEmotion } from '../stores.svelte'
import { isDisplayRecoveryMarked } from '../displayRecovery.svelte'
import { getDatabase } from '../storage/database.svelte'
import type { PersistentDataRuntime } from '../storage/persistentDataRuntime'
import type { PersistentRevisionLease } from '../storage/persistentDataStore'
import { PersistentMutationFencedError } from '../storage/saveCoordinator'
import { acquireCurrentRevisionWithRetry, releasePersistentRevisionLease } from '../storage/persistentRecordIterator'
import { hasNativePersistentRevisionLease, nativePersistentRevisionLease } from '../storage/nativePersistentExport'
import {
    nativeGenerationHostInit, nativeGenerationReserveOllama, nativeGenerationExecute,
    nativeGenerationStatus, nativeGenerationCancel, nativeGenerationCaptureWitness,
    nativeGenerationProof, nativeGenerationFailureMessage, retryNativeGenerationRead, observeNativeGenerationStatus,
    nativeGenerationPreview, nativeGenerationHostExchange,
    type NativeGenerationTicket, type NativeGenerationStatus, type NativeGenerationLease, type NativeGenerationFailure,
    type NativeGenerationWitness, type NativeSendIntent, type NativeGenerationReserveRequest,
    type NativeGenerationPreview,
} from '../storage/nativeGeneration'
import { pageStdio, releasePageStdio, serveNativeMcpPage } from './mcp/nativeMcp'
import { captureNativeHost, templateMonthNames } from './nativeHostCapture'
import type { startNativeEmbeddingHost, startNativePluginHost } from './nativePluginHost'
import { noticeRegexTimeout, noticeScriptTimeout } from './scriptTimeoutNotice'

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
// What the user reads when the app cannot generate this send, at reservation or while the send runs.
function unsupportedMessage(category: string, field: string | null, stage: string | null): string | null {
    if (category === 'context-limit') return language.errors.toomuchtoken
    if (category === 'type' && stage === 'request' && (field === 'header-name' || field === 'header-value')) {
        return language.risuNest.nativeGeneration.requestHeader
    }
    if (['unsupported', 'unsupported-output', 'invalid', 'tokenizer', 'limit'].includes(category)) {
        return language.risuNest.nativeGeneration.unsupported
    }
    return null
}
function failureMessage(status: Pick<NativeGenerationStatus, 'phase' | 'failure' | 'preparationError'>): string {
    if (status.phase === 'stale') return language.generationConversationChanged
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
        const unsupported = unsupportedMessage(status.failure.category, status.failure.field, status.failure.stage)
        if (unsupported !== null) return unsupported
        return `Native generation ${status.failure.category}${status.failure.field ? `: ${status.failure.field}` : ''}`
    }
    return `Native generation ${status.preparationError?.kind ?? status.phase}`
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
    const [category, field] = code.split(/:(.*)/s)
    if (category !== 'invalid' && category !== 'tokenizer' && category !== 'context-limit') return null
    return unsupportedMessage(category, field ?? null, 'preparation')
}

/** Records the reply's `@@emo` names in `CharEmotion` as the TS output scripts do, from the stored character. */
async function recordEmotions(runtime: PersistentDataRuntime, characterId: string, names: readonly string[]) {
    let character: { type?: string; emotionImages?: [string, string][] } | undefined
    try { character = (await runtime.store.readCharacter(characterId))?.value }
    catch (error) {
        console.error(error)
        return
    }
    if (!character || character.type === 'simple') return
    const emotions = get(CharEmotion)
    let changed = false
    for (const name of names) {
        const image = character.emotionImages?.find(entry => entry[0] === name)
        if (!image) continue
        const history = emotions[characterId] ??= []
        if (history.length > 4) history.shift()
        history.push([image[0], image[1], Date.now()])
        changed = true
    }
    if (changed) CharEmotion.set(emotions)
}

export interface NativeOllamaRouteOptions {
    runtime: PersistentDataRuntime
    target: { characterId: string; conversationId: string }
    effectivePresetId: string
    intent: NativeSendIntent
    historyWindow?: NativeGenerationReserveRequest['historyWindow']
    continuedMessageId?: string
    authorityEpoch: number
    signal?: AbortSignal
    /** Rechecked only before dispatch; navigation never revokes an executing owner. */
    isPreparationTargetCurrent(): boolean
    /** Reads resident rows only and never materializes history. */
    residentNullishIndices(): readonly number[]
    onProgress?(completed: number): void
    onIgpPrimary?(messageId: string, speech: NativeGenerationStatus['speech'], chatOutputSampled: boolean,
        hostSignal: AbortSignal, ownsOutput: () => boolean): Promise<void>
    onPrepared?(ticket: NativeGenerationTicket, status: NativeGenerationStatus): {
        releaseNavigation(): void
        releaseMessageEdit(): void
    } | undefined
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
        void retryNativeGenerationRead(() => nativeGenerationHostExchange({ ...request, releaseBanUpdates: true })).catch(() => {})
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
        return toStore(scriptBans).subscribe(current => {
            if (current.length !== accepted.length || accepted.some((set, i) => set !== current[i])) abort()
        })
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
    | { completed: true; message: string; messageId?: string; chatOutputSampled: boolean; resendChat?: boolean;
        ownsEmptyChoices?: () => Promise<boolean>;
        followUp?: NonNullable<NativeGenerationStatus['followUp']> & { parentTicket: NativeGenerationTicket };
        speech?: NonNullable<NativeGenerationStatus['speech']> }
    | { completed: false; stopped?: boolean }
    | { completed: false; error: string; errorResponse: boolean }
    | { refused: string }
> {
    const { runtime, target, signal } = options
    const store = runtime.store
    let refused: string | undefined
    let ticket: NativeGenerationTicket | undefined
    let status: NativeGenerationStatus | undefined
    let guarded = false
    let prepared: ReturnType<NonNullable<NativeOllamaRouteOptions['onPrepared']>> | undefined
    let original: PersistentRevisionLease | undefined
    let witness: NativeGenerationWitness | undefined
    let cancellation: Promise<NativeGenerationStatus> | undefined
    let userCancellation = false
    let unwatchBans: (() => void) | undefined
    let preparationOnlyBans = false
    let serveBeforeRequest = false
    let serveAfterRequest = false
    let serveEditProcess = false
    let serveEditOutput = false
    let servePageCalls = false
    let serveProvider = false
    let shownToolAlerts = 0
    let executing: Promise<NativeGenerationStatus> | undefined
    let openRequestPhase: (() => void) | undefined
    let serveBodyIntercepters = false
    let chatOutputSampled = false
    const reportedLuaNotices = new Set<'editRequest' | 'editOutput' | 'onOutput'>()
    let reportedRegexTimeout = false
    let pluginHost: ReturnType<typeof startNativePluginHost> | undefined
    let embeddingHost: ReturnType<typeof startNativeEmbeddingHost> | undefined
    let bans: ReturnType<typeof watchPreparationBans> | undefined
    let pageLost = false
    const losePage = () => {
        pageLost = true
        bans?.release()
    }
    const stopBans = () => {
        window.removeEventListener('pagehide', losePage)
        const preparation = bans
        bans?.stop()
        bans = undefined
        return preparation
    }
    const cancel = (reason: 'user' | 'authority') => {
        prepared?.releaseMessageEdit()
        if (!ticket) return undefined
        // A user Stop may still await a script. A later hard cancellation must reach the owner.
        if (!cancellation || (userCancellation && reason === 'authority')) {
            userCancellation = reason === 'user'
            cancellation = nativeGenerationCancel(ticket, reason)
        }
        return cancellation
    }
    const abort = () => { void cancel('user')?.catch(() => {}) }
    const stopEmbedding = () => {
        if (!embeddingHost) return
        embeddingHost.stop()
        embeddingHost = undefined
        window.removeEventListener('pagehide', loseEmbedding)
    }
    const loseEmbedding = () => {
        const host = embeddingHost
        stopEmbedding()
        void host?.release().catch(() => {})
    }
    signal?.addEventListener('abort', abort, { once: true })
    window.addEventListener('pagehide', losePage, { once: true })
    const assertAuthority = () => runtime.assertPersistentMutationAllowed(options.authorityEpoch)
    const stopWatchingBans = () => {
        unwatchBans?.()
        unwatchBans = undefined
    }
    let onBanEdit = abort
    const onProviderStart = () => {
        // Only the provider's reply tells us whether this attempt uses the bans.
        let edited = false
        onBanEdit = () => { edited = true }
        return (streaming: boolean) => {
            onBanEdit = abort
            if (streaming) stopWatchingBans()
            else if (edited) {
                abort()
                pluginHost?.stop()
            }
        }
    }
    const receiveStatus = (current: NativeGenerationStatus) => {
        if (unwatchBans && (current.streaming || terminal(current) || current.output === 'committed')) stopWatchingBans()
        if (runtime.getStorageAuthorityEpoch() !== options.authorityEpoch) return current
        const alerts = current.toolAlerts ?? []
        while (shownToolAlerts < alerts.length) alertError(alerts[shownToolAlerts++])
        if (signal?.aborted) return current
        const regexTimeout = current.regexTimeoutNotice && !reportedRegexTimeout
        let combineTimeouts = false
        const notices = [
            ['editRequest', current.luaRequestNotice, language.risuNest.luaRequestError],
            ['editOutput', current.luaOutputNotice, language.risuNest.luaOutputError],
            ['onOutput', current.luaOutputTriggerNotice, language.risuNest.luaOutputTriggerError],
        ] as const
        for (const [phase, notice, message] of notices) {
            if (!notice || reportedLuaNotices.has(phase)) continue
            reportedLuaNotices.add(phase)
            try {
                if (notice.kind === 'error') alertStore.set({ type: 'error', msg: message })
                else if (regexTimeout) combineTimeouts = true
                else noticeScriptTimeout(false)
            } catch (error) { console.error(error) }
        }
        if (regexTimeout) {
            reportedRegexTimeout = true
            try {
                if (combineTimeouts) alertToast(`${language.risuNest.scriptTimeout} ${language.regexScriptTimeout}`)
                else noticeRegexTimeout()
            } catch (error) { console.error(error) }
        }
        return current
    }
    const readStatus = async () => {
        assertAuthority()
        if (signal?.aborted) abort()
        const previous = status
        return receiveStatus(await retryNativeGenerationRead(() => nativeGenerationStatus(ticket!, previous ? 25_000 : undefined,
            previous ? observeNativeGenerationStatus(previous) : undefined)))
    }
    const proof = async () => {
        if (!original || !witness) return retryNativeGenerationRead(() => nativeGenerationProof(ticket!))
        const current = await acquireCurrentRevisionWithRetry(
            revision => store.acquireRevision(revision),
            () => store.readRevision ? store.readRevision() : store.readRoot().then(value => value.revision),
        )
        try {
            return await retryNativeGenerationRead(() => nativeGenerationProof(ticket!, {
                witness: witness!, original: leaseDto(original!), current: leaseDto(current),
            }))
        } finally { await releasePersistentRevisionLease(current) }
    }
    let consumedChoices = 0
    let primary: { message: string; messageId: string } | undefined
    // An edit can cancel this ticket before either the page or the host sees the cancellation.
    const ownsOutput = () => runtime.getNativeGenerationGuards().some(entry =>
        entry.ticket.epoch === ticket!.epoch && entry.ticket.sequence === ticket!.sequence
        && entry.state === 'holding' && !entry.cancelled)
    const igpPrimary = async (messageId: string, outputHash: string, hostSignal: AbortSignal) => {
        assertAuthority()
        const current = receiveStatus(await retryNativeGenerationRead(() => nativeGenerationStatus(ticket!), hostSignal))
        if (primary || current.messageId !== messageId || current.output !== 'committed' || current.phase !== 'running') {
            throw new PersistentMutationFencedError()
        }
        const committed = await proof()
        if (committed.at !== 'issued' || committed.outputMessageId !== messageId) throw new PersistentMutationFencedError()
        await runtime.adoptNativeGenerationCommit(committed)
        const output = await store.readConversationWindow({ ...target, anchorMessageId: messageId, before: 0, after: 0, limit: 1 })
        const row = output?.value.messages.find(row => row.chatId === messageId)
        if (!row) throw new PersistentMutationFencedError()
        const hash = new Sha256()
        hash.update(row.data)
        const digest = Array.from(hash.digestSync(), byte => byte.toString(16).padStart(2, '0')).join('')
        if (digest !== outputHash) throw new PersistentMutationFencedError()
        assertAuthority()
        hostSignal.throwIfAborted()
        signal?.throwIfAborted()
        // The last spoken result precedes any output trigger. Listeners see the committed row.
        primary = { messageId, message: current.speech?.at(-1)?.text ?? row.data }
        if (!ownsOutput()) throw new PersistentMutationFencedError()
        await options.onIgpPrimary?.(messageId, current.speech?.slice(consumedChoices), chatOutputSampled, hostSignal, ownsOutput)
    }
    let choiceFailure: { error: unknown } | undefined
    const beforeNextChoice = async (text: string, live: AbortSignal) => {
        try {
            if (consumedChoices === 0) {
                const checkpoint = await proof()
                signal?.throwIfAborted()
                live.throwIfAborted()
                if (checkpoint.at !== 'issued' || checkpoint.outputMessageId === null) throw new Error('Missing native generation checkpoint')
                await runtime.adoptNativeGenerationCommit(checkpoint)
            }
            signal?.throwIfAborted()
            live.throwIfAborted()
            assertAuthority()
            if (!ownsOutput()) return ownsOutput
            // A disabled or offscreen utterance is also final. A later setting change affects only later choices.
            consumedChoices++
            await options.speakBufferedOutput?.([{ text, streamed: false }])
            signal?.throwIfAborted()
            return ownsOutput
        } catch (error) {
            if (!ownsOutput()) return ownsOutput
            if (!live.aborted && !signal?.aborted) choiceFailure = { error }
            throw error
        }
    }
    const settle = (final: NativeGenerationStatus) => runtime.settleNativeGeneration(final)
    try {
        await runtime.withPausedPersistentWrites('native-ollama-send', async token => {
            assertAuthority()
            if (signal?.aborted) return
            if (!options.isPreparationTargetCurrent()) throw new PersistentMutationFencedError()
            if (options.continuedMessageId !== undefined) {
                const tail = await store.readConversationWindow({
                    ...target, anchorMessageId: options.continuedMessageId, anchorOccurrence: 'last', before: 0, after: 0, limit: 1,
                })
                if (tail?.revision !== token.revision || tail.value.hasMoreAfter
                    || tail.value.messages[0]?.chatId !== options.continuedMessageId) return
            }
            if (!store.readLibraryIdentity || !store.lwwBindingState) throw new Error('Native generation storage is unavailable')
            const libraryIdentity = await store.readLibraryIdentity()
            const binding = await store.lwwBindingState()
            await initializeHost()
            runtime.assertNativeGenerationPreparationCurrent(token)
            if (signal?.aborted) return
            if (!options.isPreparationTargetCurrent()) throw new PersistentMutationFencedError()
            const host = {
                ...captureNativeHost(undefined, 'send'),
                monthNames: templateMonthNames(),
                displayRecovery: isDisplayRecoveryMarked(target) || undefined,
                hanuraiContextLimitError: language.errors.toomuchtoken,
                httpErrorPrefix: language.errors.httpError,
                ...(options.intent.kind === 'ordinary' && { localMiniLM: true as const }),
                pageCalls: true as const,
            }
            serveBeforeRequest = (host.plugins?.replacerBeforeRequest ?? 0) > 0
            serveAfterRequest = (host.plugins?.replacerAfterRequest ?? 0) > 0
            serveEditProcess = (host.plugins?.editProcess ?? 0) > 0
            serveBodyIntercepters = (host.plugins?.bodyIntercepters ?? 0) > 0
            chatOutputSampled = (host.plugins?.chatOutput ?? 0) > 0
            serveEditOutput = (host.plugins?.editOutput ?? 0) > 0
            const reservation = await nativeGenerationReserveOllama({
                ...target, expectedRevision: token.revision, libraryIdentity,
                bindingAuthority: binding.targetAuthority, effectivePresetId: options.effectivePresetId,
                intent: options.intent, host,
                ...(options.historyWindow && { historyWindow: options.historyWindow }),
            })
            if ('unsupported' in reservation) {
                refused = reservation.unsupported
                return
            }
            ticket = reservation.ticket
            servePageCalls = reservation.pageCalls === true
            serveProvider = !!(host.plugins?.requestProvider || host.plugins?.provider)
            // Even a Send with no tools replaces the previous page selection.
            if (pageStdio.size && !signal?.aborted) {
                const stops = await Promise.allSettled(Array.from(pageStdio.keys(), releasePageStdio))
                if (stops.some(stop => stop.status === 'rejected')) throw new Error('Failed to stop stdio MCP')
            }
            runtime.assertNativeGenerationPreparationCurrent(token)
            if (!options.isPreparationTargetCurrent()) throw new PersistentMutationFencedError()
            const effectKeys = [
                ['root', 'statics'], ['character', target.characterId, 'lastInteraction'],
                ['conversation', target.characterId, target.conversationId, 'lastMemory'],
                ['conversation', target.characterId, target.conversationId, 'supaMemoryData'],
            ].map(key => JSON.stringify(key))
            // The character, persona and local lorebook units the send's triggers and Lua can write. A persona write goes to
            // the persona selected when the send started, so a change of the selection is held too.
            const recordKeys = reservation.recordKeys ?? []
            effectKeys.push(...recordKeys)
            if (recordKeys.some(key => JSON.parse(key)[0] === 'persona')) effectKeys.push(JSON.stringify(['root', 'selectedPersona']))
            runtime.installNativeGenerationGuard(ticket, target, effectKeys)
            guarded = true
            original = await store.acquireRevision(token.revision)
            witness = await nativeGenerationCaptureWitness(ticket, leaseDto(original), options.residentNullishIndices().slice(0, 128))
            const startEmbedding = reservation.localEmbedding
                ? (await import('./nativePluginHost')).startNativeEmbeddingHost : undefined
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
                // A lost execute reply is recovered by status, never by executing again. The preparation runs after
                // the pause ends, so a plugin it calls can read and write through the save queue.
                if (reservation.remoteMcp) serveNativeMcpPage()
                executing = nativeGenerationExecute(ticket)
                void executing.catch(() => {})
                if (startEmbedding) {
                    const ownedTicket = ticket
                    // Native still receives Stop. Hanurai keeps serving preparation until memory finishes.
                    const preparationSignal = reservation.finishLocalEmbeddingOnStop ? undefined : signal
                    const preparationHost = startEmbedding(ownedTicket, {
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
                    embeddingHost = preparationHost
                    window.addEventListener('pagehide', loseEmbedding, { once: true })
                    void preparationHost.finished.catch(() => {
                        if (embeddingHost === preparationHost) loseEmbedding()
                    })
                }
            }
        })
        if (refused !== undefined) return { refused }
        if (!ticket) return { completed: false }
        if (executing) {
            if ((serveEditProcess && !signal?.aborted) || servePageCalls) {
                const { startNativePluginHost } = await import('./nativePluginHost')
                // Summary callbacks run during preparation. The main request waits for commit adoption.
                const requestPhase = new Promise<void>(resolve => { openRequestPhase = resolve })
                // Stop leaves a trigger's dialog open, as TS keeps awaiting it; native cancels the other calls on Stop.
                pluginHost = startNativePluginHost(ticket, servePageCalls ? undefined : signal, {
                    requestPhase, beforeNextChoice, igpPrimary, onProviderStart,
                })
                void pluginHost.finished.catch(() => cancel('authority')).catch(() => {})
            }
            // TS holds the conversation's compatibility pin while `editprocess` handlers build the prompt.
            const session = serveEditProcess ? runtime.getActiveConversationSession() : null
            const pin = session?.isActive && session.characterId === target.characterId
                && session.conversationId === target.conversationId ? session.acquirePin('compatibility') : null
            try { status = receiveStatus(await executing) }
            catch (error) {
                status = await readStatus()
                if (status.phase === 'reserved') throw error
            }
            finally { pin?.release() }
        }
        if (!status) status = await readStatus()
        while (status.dispatch !== 'issued' && !terminal(status)) status = await readStatus()
        const preparation = stopBans()
        if (preparation && !preparationOnlyBans && !status.streaming && !terminal(status) && status.output !== 'committed') {
            unwatchBans = await preparation.watchBuffered(() => onBanEdit())
        }
        // Native closes the embedding port after preparation unless output scripts can still use it.
        const initialProof = await proof()
        // A fast tool round may have already committed a reply since the dispatch status.
        const refreshStatus = async () => {
            status = receiveStatus(await retryNativeGenerationRead(() => nativeGenerationStatus(ticket!)))
        }
        if (!terminal(status) && (initialProof.at !== 'issued' || initialProof.receipts.output)) await refreshStatus()
        await runtime.adoptNativeGenerationCommit(initialProof, terminal(status) ? undefined : refreshStatus)
        openRequestPhase?.()
        options.onProgress?.(1)
        runtime.followNativeGenerationStream(status)
        if (!pluginHost && (serveProvider || serveBeforeRequest || serveBodyIntercepters || (serveAfterRequest && !status.streaming) || serveEditOutput) && !terminal(status) && !signal?.aborted) {
            const { startNativePluginHost } = await import('./nativePluginHost')
            pluginHost = startNativePluginHost(ticket, signal, { beforeNextChoice, igpPrimary, onProviderStart })
            // A transport error must end the owner's wait as well.
            void pluginHost.finished.catch(() => cancel('authority')).catch(() => {})
        }
        prepared = options.onPrepared?.(ticket, status)
        // TS holds the conversation's compatibility pin while `editoutput` handlers read the reply.
        const session = serveEditOutput && !terminal(status) ? runtime.getActiveConversationSession() : null
        const outputPin = session?.isActive && session.characterId === target.characterId
            && session.conversationId === target.conversationId ? session.acquirePin('compatibility') : null
        try {
            while (!terminal(status)) {
                status = await readStatus()
                runtime.followNativeGenerationStream(status)
                if (status.phase !== 'running' || status.dispatch !== 'issued' || status.pendingCommit || status.cancelDecision !== null) {
                    prepared?.releaseMessageEdit()
                }
            }
        } finally { outputPin?.release() }
        stopEmbedding()
        prepared?.releaseMessageEdit()
        assertAuthority()
        const settlement = await settle(status)
        if (settlement !== 'released') throw new Error('Native generation requires recovery before editing can continue')
        if (choiceFailure) throw choiceFailure.error
        // The names belong to the adopted reply, even when the send then fails or stops.
        if (status.output === 'committed' && status.emotions?.length) await recordEmotions(runtime, target.characterId, status.emotions)
        options.onProgress?.(2)
        const speech = status.speech?.slice(consumedChoices)
        if (!primary && status.phase === 'failed' && status.output === 'committed' && speech?.some(item => !item.streamed)) {
            await options.speakBufferedOutput?.(speech)
        }
        // TS alerts a reply the conversation lost, and reports these failures, without rejecting the send.
        if (!signal?.aborted && (status.phase === 'stale'
            || (status.phase === 'failed' && status.failure && reportsFailure(status.failure, status.streaming, options)))) {
            return { completed: false, error: failureMessage(status), errorResponse: status.phase === 'failed' }
        }
        if (status.phase === 'failed' || status.phase === 'interrupted' || status.phase === 'stale') throw new Error(failureMessage(status))
        if (status.phase !== 'completed' || signal?.aborted) return { completed: false, stopped: status.stopped === true }
        if (status.output === 'emptyChoices') {
            if (!status.resendChat) return { completed: true, message: '', chatOutputSampled }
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
            return { completed: true, message: '', chatOutputSampled, resendChat: true, ownsEmptyChoices }
        }
        if (status.output !== 'committed') throw new Error('Native generation completed without an attached output')
        if (primary && !status.resendChat && !status.followUp) return { completed: true, ...primary, chatOutputSampled: false }
        const output = await store.readConversationWindow({ ...target, anchorMessageId: status.messageId, before: 0, after: 0, limit: 1 })
        const row = output?.value.messages.find(row => row.chatId === status!.messageId)
        return { completed: true, message: row?.data ?? '', messageId: row?.chatId, chatOutputSampled: !primary && chatOutputSampled,
            ...(status.resendChat && { resendChat: true }),
            ...(status.followUp && { followUp: { ...status.followUp, parentTicket: ticket } }),
            ...(!primary && speech && { speech }) }
    } catch (error) {
        prepared?.releaseMessageEdit()
        if (ticket && (!status || !terminal(status))) {
            // This failure tears down the pumps that a live script can still need after Stop.
            const abandoningHost = (servePageCalls && !!executing) || !!embeddingHost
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
        if (error && typeof error === 'object' && 'code' in error && error.code === 'validation' && 'message' in error) {
            if (!ticket && options.intent.kind === 'continue' && options.intent.parentTicket
                && error.message === 'native-generation:auto-continue-parent') return { completed: false }
            if (error.message === `native-generation:invalid:${emptyContinueCode}`) throw new RangeError(emptyContinueMessage)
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
        stopBans()
        stopWatchingBans()
        stopEmbedding()
        pluginHost?.stop()
        prepared?.releaseMessageEdit()
        prepared?.releaseNavigation()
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
    isPreparationTargetCurrent(): boolean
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
        const assertTarget = () => {
            runtime.assertPersistentMutationAllowed(options.authorityEpoch)
            if (!options.isPreparationTargetCurrent()) throw new PersistentMutationFencedError()
        }
        const preview = await runtime.withPausedPersistentWrites('native-ollama-preview', async token => {
            assertTarget()
            if (!store.readLibraryIdentity || !store.lwwBindingState) throw new Error('Native generation storage is unavailable')
            const libraryIdentity = await store.readLibraryIdentity()
            const binding = await store.lwwBindingState()
            await initializeHost()
            const { captureNativePreviewHooks, serveNativePreview } = await import('./nativePluginHost')
            runtime.assertNativeGenerationPreparationCurrent(token)
            assertTarget()
            const host = captureNativeHost(undefined, 'send')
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
                            displayRecovery: isDisplayRecoveryMarked(target) || undefined,
                            hanuraiContextLimitError: language.errors.toomuchtoken,
                            pageCalls: true,
                        },
                    }), { ...hooks, target, assertTarget, assertCurrent, afterHook })
                    assertCurrent()
                    return result
                } finally { pin?.release() }
            }
            // A plugin can await a write on this same queue. Start its preview only after releasing the pause.
            return hooks.editProcess || hooks.beforeRequest || hooks.afterRequest ? run : run()
        })
        reply = typeof preview === 'function' ? await preview() : preview
    } catch (error) {
        if (error && typeof error === 'object' && 'code' in error && error.code === 'validation' && 'message' in error
            && error.message === `native-generation:invalid:${emptyContinueCode}`) throw new RangeError(emptyContinueMessage)
        throw error
    }
    if ('unsupported' in reply) return { refused: reply.unsupported }
    if ('failure' in reply) throw new Error(failureMessage({ phase: 'failed', failure: reply.failure, preparationError: null }))
    return reply
}
