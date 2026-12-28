import { beginReceivePluginFences } from '../plugins/pluginStorageProtection'
import { ConversationJournalConflictError } from './conversationJournalRebase'
import { isServerSyncCredentialFailure, isServerSyncUnavailable, serverSyncErrorCode } from './sync/serverSyncScheduler'
import type { Database } from './database.svelte'
import type { ReceiveProjectionScope } from './lwwWorkingSetApply'
import type {
    GeneratingConversation, LwwReceiveHeader, LwwStageReceive, NativeReceiveBegin, NativeReceiveCapability, NativeReceiveCompletion,
    NativeReceiveEvidence, NativeReceiveRecovery, NativeReceiveSource, NativeReceiveState, NativeReceiveStore,
    PersistentDataStore,
} from './persistentDataStore'

type PluginState = Parameters<typeof beginReceivePluginFences>[0]

interface ReceiveDriverOptions {
    store: PersistentDataStore
    native: NativeReceiveStore
    source: NativeReceiveSource
    staged?: LwwStageReceive
    prepared?: LwwReceiveHeader
    unresumable?: UnresumableReceive
    baseline(): NativeReceiveEvidence
    database?: Database | null
    generating(): GeneratingConversation[]
    plugins: PluginState
}
interface UnresumableReceive { capability: NativeReceiveCapability; error: unknown }
/** Whether the pages list what a receive changed, cannot be read, or are given up together with the whole history. */
export type ReceiveHistory = 'read' | 'unread' | 'abandoned'
interface ReceiveAttempt {
    assertCurrent(): void
    /** A cancelled sync no longer stops this attempt, which now ends the operation that the sync left open. */
    ending(): void
    /** The store has been busy for so long that the user has to hear of it. */
    delayed(): void
    assertRetryState?(state: NativeReceiveState): void
    verifyBaseline(): Promise<void>
    project(state: NativeReceiveState, scope: ReceiveProjectionScope, history: ReceiveHistory): Promise<NativeReceiveEvidence>
}

export function sameReceiveCapability(left: NativeReceiveCapability, right: NativeReceiveCapability): boolean {
    return left.incarnation === right.incarnation && left.sequence === right.sequence && left.nonce === right.nonce &&
        left.mode === right.mode && left.sourceDigest === right.sourceDigest && left.identityDigest === right.identityDigest
}

function receiveError(error: unknown, ...reasons: string[]): boolean {
    if (!error || typeof error !== 'object') return false
    const { code, message } = error as { code?: string; message?: string }
    return reasons.some(reason => code === reason || message === reason)
}
function rejectedCandidate(error: unknown): boolean {
    return receiveError(error, 'native-receive-candidate-consumed', 'native-receive-candidate-conflict', 'native-receive-candidate-source-changed')
}
/** Another connection was committing for longer than the app core waits. The refused call changed nothing. */
export function storeBusy(error: unknown): boolean {
    return receiveError(error, 'commit-busy', 'library-operation-busy')
}
const BUSY_NOTICE_MS = 30_000
/**
 * Asks again until the store is free, and less often once the user knows. Giving up between two steps would leave
 * an operation that blocks every save, over a state that this page does not show yet.
 */
async function whenFree<T>(attempt: ReceiveAttempt, invoke: () => Promise<T>): Promise<T> {
    let since: number | undefined
    let told = false
    for (;;) {
        try { return await invoke() }
        catch (error) { if (!storeBusy(error)) throw error }
        since ??= Date.now()
        if (!told && Date.now() - since >= BUSY_NOTICE_MS) {
            told = true
            attempt.delayed()
        }
        await new Promise(resolve => setTimeout(resolve, told ? 1_000 : 50))
        attempt.assertCurrent()
    }
}
function competingReceive(): Error {
    return Object.assign(new Error('Native receive producer changed'), { code: 'commit-busy' })
}

function samePage(source: NativeReceiveSource | null, header?: LwwReceiveHeader): boolean {
    return !!header && source?.mode === 'stored' && source.header.bindingAuthority === header.bindingAuthority &&
        source.header.requestId === header.requestId
}

function producing(state: NativeReceiveState): boolean {
    return ['admitting', 'producing', 'finalizing'].includes(state.phase)
}

function blockedTransport(error: unknown): boolean {
    if (!error || typeof error !== 'object' || !('code' in error)) return false
    const code = serverSyncErrorCode(error)
    if (error.code !== code) return false
    if (isServerSyncCredentialFailure(error)) return true
    if (!('retryable' in error) || error.retryable !== true || 'startupLocalReady' in error) return false
    if (isServerSyncUnavailable(error)) return true
    // Custody requests can return a gateway rate limit or the remote store's own failures.
    return 'status' in error && (
        (error.status === 429 && code === 'server-response-error') ||
        (error.status === 503 && ['storage-io', 'metadata-storage', 'storage-unavailable'].includes(code))
    )
}

/** Fetch missing bodies before taking the save queue. This stages the source only. */
export async function prepareStoredReceive(
    native: NativeReceiveStore, requested: LwwReceiveHeader | undefined, assertCurrent: () => void,
    unresumable: (receive: UnresumableReceive) => void,
): Promise<LwwReceiveHeader | undefined> {
    const kept = await native.recover()
    assertCurrent()
    // A damaged history refuses the commit that stages a page until the driver has given it up.
    if (kept.some(entry => entry.damaged)) return
    const prior = kept.find(entry => entry.state.capability.mode === 'stored')
    let header = requested
    if (prior && producing(prior.state) && prior.source?.mode === 'stored') header = prior.source.header
    else if (prior && ['sealed', 'delivered'].includes(prior.state.phase) && samePage(prior.source, requested)) header = undefined
    if (header) {
        try { await native.stageStored(header) }
        catch (error) {
            assertCurrent()
            if (storeBusy(error) || !prior || !producing(prior.state) || !samePage(prior.source, header)) throw error
            unresumable({ capability: prior.state.capability, error })
            return
        }
        assertCurrent()
    }
    return header
}

export function invalidateReceiveGaps(plugins: PluginState, state: NativeReceiveState, evidence: NativeReceiveEvidence): boolean {
    const unknownLibrary = evidence.identity.revision !== state.revision
    const unknownDevice = state.deviceRevision !== evidence.deviceRevision || state.devicePlugins?.instanceId !== evidence.devicePlugins.instanceId ||
        state.devicePlugins?.revision !== evidence.devicePlugins.revision
    if (unknownLibrary || unknownDevice) {
        const fences = beginReceivePluginFences(plugins)
        try { fences.step({ keys: [], unknownLibrary, unknownDevice }) }
        finally { fences.release() }
    }
    return unknownLibrary || state.foreign.scope || state.foreign.library || state.outcome === 'superseded'
}

// History is consumed in chain order. Only resident targets need field comparisons.
// New owners are found by catalog query, so arbitrary incoming IDs never accumulate.
function emptyScope(): ReceiveProjectionScope {
    return { root: false, presets: false, additions: false, characters: new Set(), messages: new Map() }
}
async function projectionScope(options: ReceiveDriverOptions, state: NativeReceiveState, attempt: ReceiveAttempt): Promise<ReceiveProjectionScope> {
    const scope = emptyScope()
    const residents = new Map(options.database?.characters.map(character => [character.chaId, character]))
    const include = (key: string) => {
        const [kind, id, field] = JSON.parse(key) as string[]
        if (kind === 'order' && id === 'plugin-storage') {
            options.plugins.onPluginStorageChanged?.(field, '')
            return
        }
        if (kind === 'plugin' || kind === 'plugin-local') return
        // Membership and trash changes also rewrite the sidebar's character order.
        if (kind === 'exists' && id === 'character' || kind === 'character' && field === 'trashTime') scope.root = true
        if (kind === 'preset' || kind === 'exists' && id === 'preset' || kind === 'order' && id === 'presets') {
            scope.presets = true
            return
        }
        const owner = kind === 'exists' && (id === 'character' || id === 'conversation') || kind === 'order' && id === 'conversations'
            ? field : ['character', 'conversation', 'messages', 'archive'].includes(kind) ? id : undefined
        if (!owner) { scope.root = true; return }
        const live = residents.get(owner)
        if (!live) {
            if (kind === 'exists' && id === 'character') scope.additions = true
            return
        }
        scope.characters.add(owner)
        if (kind === 'messages' && live.chats.some(chat => chat.id === field)) {
            let chats = scope.messages.get(owner)
            if (!chats) scope.messages.set(owner, chats = new Set())
            chats.add(field)
        }
    }
    for (const partition of ['library', 'device'] as const) {
        const root = state.roots![partition]
        let previousDigest = '0'.repeat(64)
        const pages = BigInt(root.pages)
        for (let ordinal = 0n; ordinal < pages; ordinal++) {
            const request = { capability: state.capability, partition, kind: 'effects' as const, ordinal: String(ordinal), previousDigest }
            const page = await whenFree(attempt, () => options.native.readPage(request))
            attempt.assertCurrent()
            if (page.kind !== 'effects' || page.page.partition !== partition || page.page.ordinal !== String(ordinal) ||
                page.page.previousDigest !== previousDigest) throw new Error('Native receive history changed')
            if (state.outcome === 'processed' && !state.foreign.scope) for (const effect of page.page.effects) if (effect.affected) include(effect.key)
            previousDigest = page.digest
        }
        if (previousDigest !== root.root) throw new Error('Native receive history is incomplete')
    }
    return scope
}

interface Operation {
    request?: NativeReceiveBegin
    owner?: NativeReceiveRecovery
    /** The app core gave the damaged history up. What it changed must still be read again. */
    abandoned?: boolean
    cleaning?: boolean
    uncertainBegin?: boolean
}

/** A retry resumes one exact operation, even if a later trigger has the same header. */
export function createNativeReceiveDriver(options: ReceiveDriverOptions) {
    const { native, source, store, plugins, staged } = options
    let pending: Operation | undefined
    let { prepared, unresumable } = options
    let ended = false
    let unreported = false
    const produce = async (operation: Operation, attempt: ReceiveAttempt): Promise<NativeReceiveRecovery> => {
        const fences = beginReceivePluginFences(plugins)
        const replay = async <T>(invoke: () => Promise<T>): Promise<T> => {
            const started = !!operation.owner || !!operation.uncertainBegin
            try { return await (started ? whenFree(attempt, invoke) : invoke()) }
            catch (error) {
                if (rejectedCandidate(error) || blockedTransport(error)) throw error
                if (!operation.owner) {
                    if (storeBusy(error)) {
                        const { candidate } = operation.request!
                        const admitted = (await whenFree(attempt, () => native.recover())).some(entry => sameReceiveCapability(entry.state.capability, candidate))
                        if (!admitted) {
                            pending = undefined
                            throw error
                        }
                    }
                    operation.uncertainBegin = true
                }
                fences.unknown()
                attempt.assertCurrent()
                return whenFree(attempt, invoke)
            }
        }
        try {
            if (!operation.owner) {
                const request = operation.request!
                const reply = await replay(() => native.begin(request))
                if (reply.status === 'recovery') {
                    fences.unknown()
                    const prior = (await whenFree(attempt, () => native.recover())).find(entry => sameReceiveCapability(entry.state.capability, reply.state.capability))
                    if (!prior) throw competingReceive()
                    operation.owner = prior
                } else {
                    if (!sameReceiveCapability(reply.state.capability, request.candidate)) throw new Error('Native receive candidate changed')
                    if (reply.status === 'existing') fences.unknown()
                    operation.owner = { state: reply.state, source: request.source, finished: false }
                }
            } else {
                // Another renderer or an interrupted step may have published keys since the last observation.
                fences.unknown()
            }
            const owner = operation.owner
            let rescanning = false
            while (producing(owner.state)) {
                attempt.assertCurrent()
                if (owner.source?.mode === 'stored' && !samePage(owner.source, prepared)) {
                    throw competingReceive()
                }
                const { capability, progressToken } = owner.state
                const reply = await replay(() => native.advance({ capability, expectedProgressToken: progressToken, generating: options.generating() }))
                fences.step(reply.fence)
                if (!sameReceiveCapability(reply.state.capability, capability)) throw new Error('Native receive owner changed')
                owner.state = reply.state
                // A foreign change between observation and commit leaves the manifest untouched.
                if (reply.state.progressToken === progressToken) {
                    if (rescanning || !reply.fence.unknownLibrary || !reply.fence.unknownDevice) throw new Error('Native receive made no progress')
                    rescanning = true
                } else rescanning = false
            }
            return owner
        } catch (error) {
            if (!operation.owner && rejectedCandidate(error)) pending = undefined
            fences.unknown()
            if (!operation.owner && receiveError(error, 'native-receive-candidate-consumed', 'native-receive-candidate-conflict')) throw competingReceive()
            throw error
        } finally { fences.release() }
    }

    // An open producer blocks every other commit. One that cannot go on is ended with the rows it already
    // stored. Its source is neither applied nor finished, so a later receive takes the whole page again.
    const end = async (operation: Operation, attempt: ReceiveAttempt): Promise<NativeReceiveCompletion | undefined> => {
        attempt.ending()
        attempt.assertCurrent()
        const capability = operation.owner?.state.capability ?? operation.request!.candidate
        const owner = (await whenFree(attempt, () => native.recover())).find(entry => sameReceiveCapability(entry.state.capability, capability))
        if (!owner) {
            if (operation.owner) throw new Error('Native receive operation is unavailable')
            pending = undefined
            return
        }
        operation.owner = owner
        while (owner.damaged || producing(owner.state)) {
            const { progressToken } = owner.state
            const reply = await whenFree(attempt, () => native.release({ capability, expectedProgressToken: progressToken }))
            if (reply.status === 'abandoned') {
                operation.abandoned = true
                return reload(owner, attempt)
            }
            if (!sameReceiveCapability(reply.state.capability, capability)) throw new Error('Native receive owner changed')
            owner.state = reply.state
            owner.damaged = false
        }
        const completion = await settle(operation, owner, attempt)
        if (completion?.outcome === 'processed') return completion
        ended = true
        // Nothing brings the rows of a drain again. The sync reports the failure of any other source.
        unreported ||= capability.mode === 'drain'
    }
    const reload = async (owner: NativeReceiveRecovery, attempt: ReceiveAttempt): Promise<undefined> => {
        const state: NativeReceiveState = { ...owner.state, outcome: 'superseded' }
        await whenFree(attempt, () => attempt.project(state, emptyScope(), 'abandoned'))
        attempt.assertCurrent()
        pending = undefined
        ended = unreported = true
    }
    const complete = async (operation: Operation, attempt: ReceiveAttempt, refused?: UnresumableReceive): Promise<NativeReceiveCompletion | undefined> => {
        pending = operation
        const previous = operation.owner
        let owner: NativeReceiveRecovery
        try {
            if (refused) throw refused.error
            if (previous?.damaged) throw { code: 'native-receive-damaged' }
            owner = previous && ['delivered', 'settled', 'cleanup'].includes(previous.state.phase)
                ? previous : await produce(operation, attempt)
        } catch (error) {
            if (!pending || storeBusy(error)) throw error
            let completion: NativeReceiveCompletion | undefined
            try { completion = await end(operation, attempt) }
            catch (failure) {
                console.warn('A native receive could not be ended', failure)
                // It has ended, and what is left is a choice of the user about an edit.
                if (failure instanceof ConversationJournalConflictError) throw failure
            }
            // The producer had sealed everything before the failure.
            if (completion) return completion
            throw error
        }
        return settle(operation, owner, attempt)
    }
    const settle = async (operation: Operation, owner: NativeReceiveRecovery, attempt: ReceiveAttempt): Promise<NativeReceiveCompletion | undefined> => {
        const { capability, roots, outcome, revision } = owner.state
        if (owner.state.phase === 'cleanup') {
            operation.cleaning = true
            do { attempt.assertCurrent() } while (!await whenFree(attempt, () => native.cleanup(capability)))
            pending = undefined
            return
        }
        if (!outcome || !roots) throw new Error('Native receive is missing its seal')
        const completion = { capability, outcome, revision }
        attempt.assertCurrent()
        if (owner.state.phase === 'sealed') {
            const sealed = owner.state
            let scope = emptyScope()
            let history: ReceiveHistory = 'read'
            try { scope = await projectionScope(options, sealed, attempt) }
            catch (error) {
                if (!receiveError(error, 'validation')) throw error
                // The pages only narrow down what is read again. Without them everything is.
                history = 'unread'
            }
            const projection = await whenFree(attempt, () => attempt.project(sealed, scope, history))
            attempt.assertCurrent()
            owner.state = await whenFree(attempt, () => native.acknowledgeDelivery({ capability, roots, projection }))
            if (!sameReceiveCapability(owner.state.capability, capability) || owner.state.outcome !== outcome ||
                !['delivered', 'settled'].includes(owner.state.phase)) throw new Error('Native receive delivery changed')
        }
        if (owner.state.phase === 'delivered' && outcome === 'processed' && !owner.finished && owner.source && owner.source.mode !== 'drain') {
            attempt.assertCurrent()
            const { header } = owner.source
            await whenFree(attempt, () => native.finish(header, capability))
            owner.finished = true
        }
        attempt.assertCurrent()
        const retirement = await whenFree(attempt, () => native.retire({ capability, roots }))
        if (retirement.status === 'pending') {
            if (capability.mode !== 'stored') throw new Error('Native receive retirement is pending')
            pending = undefined
            return completion
        }
        operation.cleaning = true
        do { attempt.assertCurrent() } while (!await whenFree(attempt, () => native.cleanup(capability)))
        pending = undefined
        return completion
    }

    return {
        get pending() { return pending !== undefined },
        /** Whether a receive was ended because it could not go on. */
        get ended() { return ended },
        /** Whether no later sync tells the user about an ended receive. */
        get unreported() { return unreported },
        get helpingPrior() { return pending !== undefined && (!pending.request || !!pending.owner &&
            !sameReceiveCapability(pending.request.candidate, pending.owner.state.capability)) },
        async prepareRetry(assertCurrent: () => void) {
            if (!pending || pending.abandoned || pending.owner && !producing(pending.owner.state)) return
            const target = pending.owner ? pending.owner.source : pending.request?.source
            unresumable = undefined
            if (target?.mode === 'stored') {
                const capability = pending.owner?.state.capability ?? pending.request!.candidate
                prepared = await prepareStoredReceive(native, target.header, assertCurrent, receive => {
                    if (!sameReceiveCapability(capability, receive.capability)) throw receive.error
                    unresumable = receive
                })
            }
        },
        async retry(attempt: ReceiveAttempt): Promise<void> {
            if (!pending) return
            if (pending.abandoned) return reload(pending.owner!, attempt)
            if (pending.owner) {
                const capability = pending.owner.state.capability
                const exact = (await whenFree(attempt, () => native.recover())).find(entry => sameReceiveCapability(entry.state.capability, capability))
                if (!exact) {
                    if (!pending.cleaning) throw new Error('Native receive operation is unavailable')
                    pending = undefined
                    return
                }
                attempt.assertRetryState?.(exact.state)
                pending.owner = exact
            }
            try { await complete(pending, attempt, unresumable) }
            catch (error) { if (pending) throw error }
        },
        async run(attempt: ReceiveAttempt): Promise<NativeReceiveCompletion | null> {
            attempt.assertCurrent()
            const prior = await native.recover()
            let matched: NativeReceiveCompletion | undefined
            let failure: { error: unknown } | undefined
            for (const owner of prior) {
                attempt.assertCurrent()
                const operation: Operation = { owner }
                const refused = unresumable && producing(owner.state) && sameReceiveCapability(owner.state.capability, unresumable.capability)
                    ? unresumable : undefined
                let completion: NativeReceiveCompletion | undefined
                try { completion = await complete(operation, attempt, refused) }
                catch (error) {
                    if (pending) throw error
                    // The other kept history can refuse every save as well.
                    failure ??= { error }
                    continue
                }
                // A retained transport page owns the only reusable completion. Even an
                // identical header after cleanup must acquire a fresh capability.
                if (source.mode === 'stored' && owner.state.capability.mode === 'stored' && !operation.cleaning) {
                    if (!samePage(owner.source, source.header) || !owner.finished || completion?.outcome !== 'processed') {
                        throw competingReceive()
                    }
                    matched = completion
                }
            }
            if (failure) throw failure.error
            attempt.assertCurrent()
            if (staged) {
                if (!store.lwwStageReceive) throw new Error('LWW staging is unavailable')
                await store.lwwStageReceive(staged)
            } else if (!matched && source.mode === 'stored' && !samePage(source, prepared)) {
                throw competingReceive()
            }
            if (matched) return matched
            attempt.assertCurrent()
            let candidate: NativeReceiveCapability | null
            try { candidate = await native.prepare(source, options.baseline()) }
            catch (error) {
                // A quarantined restore must remain accessible in Settings. No drain was admitted.
                if (source.mode === 'drain' && receiveError(error, 'native-receive-drain-quarantined')) return null
                throw error
            }
            attempt.assertCurrent()
            if (!candidate) return null
            await attempt.verifyBaseline()
            const request = { candidate, source, nativeBaseline: options.baseline() }
            const completion = await complete({ request }, attempt)
            if (!completion || !sameReceiveCapability(completion.capability, candidate)) throw competingReceive()
            return completion
        },
    }
}
