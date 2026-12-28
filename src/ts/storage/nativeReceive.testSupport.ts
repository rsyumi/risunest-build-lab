import type {
    LwwApplyResult, LwwReceiveHeader, NativeReceiveAdvance, NativeReceiveBegin, NativeReceiveCapability,
    NativeReceiveCompletion, NativeReceiveDelivery, NativeReceiveEvidence, NativeReceiveMode, NativeReceiveOutcome,
    NativeReceivePageRequest, NativeReceiveSource, NativeReceiveState, PersistentDataStore,
} from './persistentDataStore'

const emptyDigest = '0'.repeat(64)
const effectDigest = '1'.repeat(64)
const empty = { pages: '0', root: emptyDigest, dispositionPages: '0', dispositionRoot: emptyDigest }
const devicePlugins = { instanceId: 'device', revision: '1' }

export function nativeReceiveEvidence(revision: number, bindingAuthority = '1'): NativeReceiveEvidence {
    return {
        identity: { storeId: 'store', libraryEpoch: '1', generation: 'generation', selectionEpoch: '1', revision },
        bindingAuthority, devicePlugins, deviceRevision: '1',
    }
}

export function nativeReceiveCompletion(mode: NativeReceiveMode, outcome: NativeReceiveOutcome = 'processed'): NativeReceiveCompletion {
    return {
        capability: { mode, incarnation: 'incarnation', sequence: '1', nonce: crypto.randomUUID(), sourceDigest: '2'.repeat(64), identityDigest: '3'.repeat(64) },
        revision: 1, outcome,
    }
}

const rootChangeLogs = new WeakSet<PersistentDataStore>()

/** Gives the fixture store the log of changed root fields that the app core keeps beside every commit. */
export function keepRootChangeLog(store: PersistentDataStore): void {
    if (rootChangeLogs.has(store)) return
    rootChangeLogs.add(store)
    const commit = store.commit.bind(store), acquireRevision = store.acquireRevision.bind(store)
    const changes: { revision: number; field: string }[] = []
    let since = Infinity
    store.commit = async input => {
        since = Math.min(since, input.expectedRevision)
        const result = await commit(input)
        const units = (input.unitMutations ?? []).map(({ key }) => JSON.parse(key) as string[]).filter(([kind]) => kind === 'root')
        for (const field of [...(input.rootMutations ?? []).map(({ key }) => key), ...units.map(([, field]) => field)]) {
            changes.push({ revision: result.revision, field })
        }
        return result
    }
    store.acquireRevision = async revision => {
        const lease = await acquireRevision(revision)
        lease.readWorkingSetRootChanges = async after => after < since ? null
            : changes.filter(change => change.revision > after && change.revision <= lease.revision).map(({ field }) => ['field', field])
        return lease
    }
}

/** A single native operation on the IPC boundary. The caller commits its effect to the real fixture store. */
export function nativeReceiveIpc(options: {
    revision: () => Promise<number>
    apply: (source: NativeReceiveSource, request: NativeReceiveAdvance) => Promise<LwwApplyResult>
    delivered?: (request: NativeReceiveDelivery) => void
    stageStored?: (header: LwwReceiveHeader, offline: boolean) => Promise<void>
    firstFence?: string[]
    outcome?: (source: NativeReceiveSource) => NativeReceiveOutcome
    /** Records that cannot be read at all, that only the seal finds damaged, or pages that are damaged after it. */
    damaged?: () => 'records' | 'seal' | 'pages' | null
}) {
    let source: NativeReceiveSource
    let state: NativeReceiveState | undefined
    let result: LwwApplyResult
    let finished = false
    let sequence = 0
    const invoke = async (command: string, args?: Record<string, unknown>) => {
        const request = args?.request
        if (command === 'server_sync_lww_stage_receive') return options.stageStored?.(request as LwwReceiveHeader, args?.offline === true)
        if (command === 'pds_native_receive_recover') {
            if (!state) return []
            if (options.damaged?.() === 'records') {
                return [{ state: { ...state, phase: 'cleanup', roots: null, foreign: { library: true, device: true, plugins: true, scope: true } },
                    source: null, finished: false, damaged: true }]
            }
            if (options.outcome?.(source) === 'superseded') {
                state = { ...state, foreign: { ...state.foreign, scope: true } }
                return [{ state, source: null, finished }]
            }
            return [{ state, source, finished }]
        }
        if (command === 'pds_native_receive_prepare') {
            return { ...nativeReceiveCompletion((request as NativeReceiveSource).mode).capability, sequence: String(++sequence) }
        }
        if (command === 'pds_native_receive_begin') {
            const begin = request as NativeReceiveBegin
            if (state) return { status: 'existing', state }
            source = begin.source
            finished = false
            const revision = await options.revision()
            state = {
                capability: begin.candidate, progressToken: '4'.repeat(64), phase: 'producing',
                revision, outcome: null, roots: null, devicePlugins, deviceRevision: '1',
                foreign: { library: begin.nativeBaseline !== undefined && begin.nativeBaseline.identity.revision !== revision,
                    device: false, plugins: false, scope: false },
            }
            return { status: 'admitted', state }
        }
        if (!state) throw new Error('No active native receive for ' + command)
        switch (command) {
            case 'pds_lww_finish_receive':
                if (source.mode === 'drain' || state.outcome !== 'processed' || (args?.capability as NativeReceiveCapability)?.nonce !== state.capability.nonce ||
                    (request as LwwReceiveHeader).requestId !== source.header.requestId) throw new Error('Unexpected finish')
                finished = true
                if (source.mode === 'staged') state = { ...state, phase: 'settled' }
                return
            case 'pds_native_receive_advance': {
                const step = request as NativeReceiveAdvance
                const fence = { keys: [] as string[], unknownLibrary: false, unknownDevice: false }
                if (step.expectedProgressToken !== state.progressToken) return { status: 'stale', state, fence }
                if (options.firstFence && state.progressToken === '4'.repeat(64)) {
                    state = { ...state, progressToken: '7'.repeat(64) }
                    return { status: 'advanced', state, fence: { ...fence, keys: options.firstFence } }
                }
                result = await options.apply(source, step)
                fence.keys = result.pluginStorageChangedKeys ?? []
                const library = result.affectedKeys.length ? { ...empty, pages: '1', root: effectDigest } : empty
                state = { ...state, revision: result.revision, outcome: options.outcome?.(source) ?? 'processed', phase: 'sealed',
                    progressToken: '5'.repeat(64), roots: { library, device: empty } }
                return { status: 'advanced', state, fence }
            }
            case 'pds_native_receive_release':
                if (options.damaged?.()) {
                    state = undefined
                    return { status: 'abandoned' }
                }
                if (state.phase !== 'producing') throw new Error('Unexpected release')
                // Steps that already ran stay stored without a precise list of what they changed.
                state = { ...state, revision: await options.revision(), outcome: 'superseded', phase: 'sealed', progressToken: '8'.repeat(64),
                    roots: { library: empty, device: empty }, foreign: { ...state.foreign, scope: true } }
                return { status: 'advanced', state, fence: { keys: [], unknownLibrary: false, unknownDevice: false } }
            case 'pds_native_receive_read_page': {
                const { partition, ordinal, previousDigest } = request as NativeReceivePageRequest
                if (options.damaged?.() === 'pages') throw { code: 'validation', message: 'native-receive-record-integrity' }
                if (partition !== 'library' || ordinal !== '0' || previousDigest !== emptyDigest) throw new Error('Unexpected effect page')
                const effects = result.affectedKeys.map(key => ({ key, affected: true, pluginStorageChanged: result.pluginStorageChangedKeys?.includes(key) ?? false }))
                return { kind: 'effects', digest: effectDigest, page: { capabilityDigest: '6'.repeat(64), partition, ordinal, previousDigest, effects } }
            }
            case 'pds_native_receive_acknowledge_delivery':
                state = { ...state, phase: source.mode === 'drain' ? 'settled' : 'delivered' }
                options.delivered?.(request as NativeReceiveDelivery)
                return state
            case 'pds_native_receive_retire':
                if (state.phase === 'delivered' && state.outcome === 'superseded') state = { ...state, phase: 'settled' }
                return { status: state.phase === 'settled' ? 'retired' : 'pending' }
            case 'pds_native_receive_cleanup':
                if (state.phase !== 'settled') throw new Error('Receive not settled')
                state = undefined
                return true
            default: throw new Error('Unexpected receive command ' + command)
        }
    }
    return Object.assign(invoke, {
        ack(capability?: NativeReceiveCapability) {
            if (state?.phase !== 'delivered' || (capability && state.capability.nonce !== capability.nonce)) throw new Error('Unexpected receipt')
            state = { ...state, phase: 'settled' }
        },
    })
}
