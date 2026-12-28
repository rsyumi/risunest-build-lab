import type { NativeReceiveStepFence, PluginStorageMutation } from '../storage/persistentDataStore'

export class StalePluginStorageError extends Error {
    readonly code = 'PLUGIN_STORAGE_STALE'
    constructor() {
        super('PLUGIN_STORAGE_STALE: Plugin storage changed during synchronization. Read it again before saving.')
        this.name = 'StalePluginStorageError'
    }
}

export interface PluginStorageWriteCheck {
    validate(): void
    committed(writtenKeys?: readonly { owner: string; key: string }[]): void
    saveFailed?(error: unknown): void
}

let nextSequence = 0
let unknownLibrarySequence = 0
const sequences = new Map<string, number>()
const instances = new Set<PluginStorageObservation>()
type RemoteListener = (keys: readonly string[], unknownDevice?: boolean) => boolean
const remoteListeners = new Set<RemoteListener>()
export function observePluginRemoteChanges(listener: RemoteListener): () => void {
    remoteListeners.add(listener)
    return () => { remoteListeners.delete(listener) }
}
let requestReload: () => void = () => {}
let reloadScopes = 0
let reloadPending = false
const identity = (owner: string, key: string) => JSON.stringify([owner, key])

export function requestPluginStorageReload(): void {
    if (reloadScopes > 0) reloadPending = true
    else requestReload()
}

/** Defers reload scheduling while per-step remote fences remain immediate. */
export function beginPluginStorageReloadScope(): () => void {
    reloadScopes += 1
    let released = false
    return () => {
        if (released) return
        released = true
        reloadScopes -= 1
        if (reloadScopes === 0 && reloadPending) {
            reloadPending = false
            requestPluginStorageReload()
        }
    }
}

export function setPluginStorageReloadHandler(handler: () => void): void {
    requestReload = handler
}

/** Called in the receive queue item, before projecting the committed values. */
export function advancePluginStorageRemoteChanges(unitKeys: readonly string[]): void {
    let reload = false
    for (const unitKey of new Set(unitKeys)) {
        const [kind, owner, key] = JSON.parse(unitKey) as string[]
        if (kind !== 'plugin') continue
        const id = identity(owner, key)
        sequences.set(id, ++nextSequence)
        for (const instance of instances) {
            if (instance.owner === owner && instance.hasObserved(key)) reload = true
        }
    }
    for (const listener of remoteListeners) if (listener(unitKeys)) reload = true
    if (reload) requestPluginStorageReload()
}

/** A pinned snapshot may not yet have returned its first key when a reply is lost. */
export function fenceUnknownPluginStorageDrain(): void {
    unknownLibrarySequence = ++nextSequence
    let reload = false
    for (const instance of instances) {
        for (const key of instance.observedKeys()) {
            // A reloaded plugin's empty snapshot still observes known deletions.
            sequences.set(identity(instance.owner, key), unknownLibrarySequence)
            reload = true
        }
    }
    if (reload) requestPluginStorageReload()
}

export function fenceUnknownPluginDeviceStorageRemoteChanges(): void {
    let reload = false
    for (const listener of remoteListeners) if (listener([], true)) reload = true
    if (reload) requestPluginStorageReload()
}

export function beginReceivePluginFences(state: {
    onPluginStorageChanged?(owner: string, key: string): void
    onPluginStorageAuthorityChanged?(): void
    onPluginDeviceStorageChanged?(owner?: string): void
}) {
    const release = beginPluginStorageReloadScope()
    const step = ({ keys, unknownLibrary, unknownDevice }: NativeReceiveStepFence) => {
        if (keys.length) advancePluginStorageRemoteChanges(keys)
        if (unknownLibrary) fenceUnknownPluginStorageDrain()
        if (unknownDevice) fenceUnknownPluginDeviceStorageRemoteChanges()
        for (const unit of keys) {
            const [kind, owner, key] = JSON.parse(unit) as string[]
            if (kind === 'plugin') state.onPluginStorageChanged?.(owner, key)
            else if (kind === 'plugin-local') state.onPluginDeviceStorageChanged?.(owner)
            else if (kind === 'order' && owner === 'plugin-storage') state.onPluginStorageChanged?.(key, '')
        }
        if (unknownLibrary) state.onPluginStorageAuthorityChanged?.()
        if (unknownDevice) state.onPluginDeviceStorageChanged?.()
    }
    return { step, unknown: () => step({ keys: [], unknownLibrary: true, unknownDevice: true }), release }
}

export class PluginStorageObservation {
    private readonly observed = new Map<string, number>()
    constructor(readonly owner: string) { instances.add(this) }
    dispose(): void { instances.delete(this) }
    observedKeys(): Iterable<string> { return this.observed.keys() }
    hasObserved(key: string): boolean { return this.observed.has(key) }
    private sequence(key: string): number {
        return Math.max(unknownLibrarySequence, sequences.get(identity(this.owner, key)) ?? 0)
    }

    observe(key: string): void { this.observed.set(key, this.sequence(key)) }

    // Capture before acquiring a read lease; a receive during a read is conservative.
    beginSnapshot(): (keys: Iterable<string>) => void {
        const captured = new Map(sequences)
        const unknownAtStart = unknownLibrarySequence
        const knownKeys = new Set(this.observed.keys())
        for (const id of captured.keys()) {
            const [owner, key] = JSON.parse(id) as string[]
            if (owner === this.owner) knownKeys.add(key)
        }
        return keys => {
            let stale = false
            for (const key of new Set([...knownKeys, ...keys])) {
                const sequence = Math.max(unknownAtStart, captured.get(identity(this.owner, key)) ?? 0)
                this.observed.set(key, sequence)
                stale ||= sequence !== this.sequence(key)
            }
            knownKeys.clear()
            if (stale && instances.has(this)) requestPluginStorageReload()
        }
    }

    captureWrite(): (mutations: readonly PluginStorageMutation[]) => PluginStorageWriteCheck {
        const observed = new Map(this.observed)
        return mutations => this.prepareWrite(mutations, observed)
    }

    prepareWrite(mutations: readonly PluginStorageMutation[], observed = this.observed): PluginStorageWriteCheck {
        const keys = new Set(mutations.flatMap(mutation => mutation.type === 'clear'
            ? [...observed.keys()] : [mutation.key]))
        const expected = new Map([...keys].flatMap(key => observed.has(key)
            ? [[key, observed.get(key)!] as const] : []))
        return {
            validate: () => {
                for (const [key, sequence] of expected) {
                    if (this.sequence(key) !== sequence) throw new StalePluginStorageError()
                }
            },
            committed: (writtenKeys = []) => {
                for (const item of writtenKeys) if (item.owner === this.owner) keys.add(item.key)
                for (const key of keys) this.observe(key)
            },
        }
    }
}
