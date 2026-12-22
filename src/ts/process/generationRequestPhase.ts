import type { Message } from '../storage/database.svelte'
import type { NativeGenerationPatchScope } from '../storage/nativeGeneration'
import type { ConversationPatchRequest } from '../plugins/conversationPatch'
import type { EditFunction } from '../plugins/plugins.svelte'
import type { GeneratingConversation } from '../storage/persistentDataStore'
import type { PersistentUnitIntentProjectionReceipt } from '../storage/persistentDataRuntime'

// A generation's request is pending between prompt building and the output message.
// Held requests and streamed output callbacks can admit plugin patches. The generation waits
// for the patches in flight before it applies the response.

const key = (target: GeneratingConversation) => JSON.stringify([target.characterId, target.conversationId])
const openPhases = new Map<string, number>()
const patchesInFlight = new Map<string, Set<Promise<void>>>()
interface PublicWriteObserver {
    prepare(): (() => boolean) | null
    prepareMetadataPatch?(expectedRevision: number): ((durableRevision: number) => Promise<void>) | null
    invalidate(): void
    adopt(receipt: PersistentUnitIntentProjectionReceipt): Promise<void>
}
const publicWriteObservers = new Map<string, Set<PublicWriteObserver>>()

export function isGenerationRequestPhaseOpen(target: GeneratingConversation): boolean {
    return openPhases.has(key(target))
}

type NativeOutputRow = Readonly<{ index: number; message: Message; replaceTail?: true }>
const outputHandlers = new WeakMap<EditFunction, AbortSignal>()
interface NativeOutputHandler {
    owner?: AbortSignal
    live?: NativeOutputRead
}
interface NativeOutputRead {
    identity: string
    row: NativeOutputRow
    isCurrent(): boolean
    patch?: NativeGenerationPatchScope
    assertProjected?: () => void
    accepting: boolean
    writes: Promise<unknown>[]
}
const outputHandlersInFlight = new Set<NativeOutputHandler>()

export function bindNativeOutputHandler(handler: EditFunction, owner: AbortSignal) {
    outputHandlers.set(handler, owner)
}

// The guest may still make calls after Stop ends the host's wait. Keep only
// its lifetime until the actual callback settles or the plugin unloads.
function trackOutputHandler(handler: NativeOutputHandler, signal: AbortSignal) {
    const { owner } = handler
    outputHandlersInFlight.add(handler)
    let settled = false
    const retire = () => {
        handler.live = undefined
        signal.removeEventListener('abort', retire)
        window.removeEventListener('pagehide', retire)
        if (settled || owner?.aborted) {
            outputHandlersInFlight.delete(handler)
            owner?.removeEventListener('abort', retire)
        }
    }
    const drained = () => {
        const assertProjected = handler.live?.assertProjected
        retire()
        assertProjected?.()
    }
    signal.addEventListener('abort', retire, { once: true })
    window.addEventListener('pagehide', retire, { once: true })
    owner?.addEventListener('abort', retire, { once: true })
    return () => {
        settled = true
        const read = handler.live
        if (read?.writes.length) {
            read.accepting = false
            return Promise.allSettled(read.writes).then(drained)
        }
        retire()
    }
}

/** Only this handler can read its previous snapshot and write under its script call. */
export function openNativeOutputRead(
    target: GeneratingConversation | undefined, handler: EditFunction, row: NativeOutputRow,
    signal: AbortSignal, isCurrent: () => boolean, patch?: NativeGenerationPatchScope, assertProjected?: () => void,
) {
    const owner = outputHandlers.get(handler)
    owner?.throwIfAborted()
    const invocation: NativeOutputHandler = { owner }
    if (target) {
        const identity = key(target)
        for (const active of outputHandlersInFlight) {
            if (active.live?.identity !== identity) continue
            if (active.live.isCurrent()) throw new Error('Native output callback already active')
            active.live = undefined
        }
        invocation.live = { identity, row, isCurrent, patch, assertProjected, accepting: true, writes: [] }
    }
    return trackOutputHandler(invocation, signal)
}

// An RPC identifies a plugin, not a particular invocation. With overlapping
// callbacks even a matching chat could be the destination of a stale write.
function outputRead(identity: string, owner?: AbortSignal) {
    let match: NativeOutputHandler | undefined
    for (const handler of outputHandlersInFlight) {
        if (handler.owner === owner) {
            if (match) return null
            match = handler
        } else if (handler.live?.identity === identity) return null
    }
    if (!match) return undefined
    return match.live?.identity === identity && match.live.isCurrent() ? match.live : null
}

export function captureNativeOutputRow(characterId: string, conversationId: string, owner?: AbortSignal): NativeOutputRow | undefined {
    return outputRead(key({ characterId, conversationId }), owner)?.row
}

function outputPatchScope(read: NativeOutputRead | null, owner?: AbortSignal): NativeGenerationPatchScope | null {
    if (!read?.accepting || !read.patch || key(read.patch) !== read.identity) return null
    const { identity, patch } = read
    return {
        ...patch,
        assertCurrent() {
            owner?.throwIfAborted()
            if (outputRead(identity, owner) !== read) throw new Error('Native output callback expired')
            patch.assertCurrent()
        },
    }
}

/** A stream callback can commit parser variables only under its own live script call. */
export async function withNativeOutputVariables<T>(
    characterId: string, conversationId: string, owner: AbortSignal | undefined,
    apply: (scope?: NativeGenerationPatchScope) => Promise<T>,
): Promise<T> {
    const read = outputRead(key({ characterId, conversationId }), owner)
    if (read === undefined) return apply()
    const scope = outputPatchScope(read, owner)
    if (!read || !scope) throw new Error('Native output variables unavailable')
    scope.assertCurrent()
    const result = apply(scope)
    read.writes.push(result)
    return result
}

// Only metadata patches can use a held native request. Public setters retain their normal
// cancellation path and must never be awaited by the callback that holds their ticket.
const nativeRequests = new Map<string, { scope: NativeGenerationPatchScope; writes: Promise<unknown>[] }>()

export function openNativeGenerationRequestPhase(scope: NativeGenerationPatchScope): () => Promise<void> {
    const identity = key(scope)
    if (nativeRequests.has(identity)) throw new Error('Native request callback already active')
    const writes: Promise<unknown>[] = []
    nativeRequests.set(identity, { scope, writes })
    return async () => {
        nativeRequests.delete(identity)
        await Promise.allSettled(writes)
    }
}

/** Capture admission before a V3 write can yield for permission, even if the guest never awaits it. */
export function withNativeGenerationPatch<T>(
    target: ConversationPatchRequest, owner: AbortSignal,
    apply: (scope?: NativeGenerationPatchScope | null) => Promise<T>,
): Promise<T> {
    const read = outputRead(key(target), owner)
    if (read !== undefined) {
        const scope = outputPatchScope(read, owner)
        if (!read || !scope) return apply(null)
        // Continue IDs can occur earlier too. The store checks the resolved patch index on relocation.
        const transient = target.messages.some(({ index, messageId }) =>
            read.row.replaceTail || messageId === null ? index === read.row.index : messageId === read.row.message.chatId)
        const result = Promise.resolve().then(() => apply(transient ? null : scope))
        read.writes.push(result)
        return result
    }
    const request = nativeRequests.get(key(target))
    const result = apply(request?.scope)
    request?.writes.push(result)
    return result
}

/** Opens the request phase; the returned close stops admitting patches and waits for those in flight. */
export function openGenerationRequestPhase(target: GeneratingConversation, publicWrites?: PublicWriteObserver): () => Promise<void> {
    const identity = key(target)
    openPhases.set(identity, (openPhases.get(identity) ?? 0) + 1)
    const observers = publicWriteObservers.get(identity) ?? new Set<PublicWriteObserver>()
    if (publicWrites) {
        observers.add(publicWrites)
        publicWriteObservers.set(identity, observers)
    }
    let closed = false
    return async () => {
        if (!closed) {
            closed = true
            const count = openPhases.get(identity)! - 1
            if (count > 0) openPhases.set(identity, count)
            else openPhases.delete(identity)
        }
        await settleConversationPatches(target)
        if (publicWrites) observers.delete(publicWrites)
        if (!observers.size && publicWriteObservers.get(identity) === observers) publicWriteObservers.delete(identity)
    }
}

/** A request may reload its input window after an admitted plugin-field-only patch. */
export function prepareGenerationMetadataPatch(target: GeneratingConversation, expectedRevision: number) {
    const accepted = [...publicWriteObservers.get(key(target)) ?? []].flatMap(observer => {
        const adopt = observer.prepareMetadataPatch?.(expectedRevision)
        return adopt ? [adopt] : []
    })
    return accepted.length ? async (durableRevision: number) => {
        for (const adopt of accepted) await adopt(durableRevision)
    } : null
}

/** Public setters retain their write semantics and let an admitted request adopt their result. */
export function captureGenerationPublicWrite(target: GeneratingConversation | null) {
    if (!target || !isGenerationRequestPhaseOpen(target)) return null
    const candidates = [...publicWriteObservers.get(key(target)) ?? []]
    const release = trackConversationPatch(target)
    let accepted: Array<{ observer: PublicWriteObserver; isCurrent: () => boolean }> = []
    let projection: PersistentUnitIntentProjectionReceipt | null = null
    let finished = false
    return {
        prepare(actual: GeneratingConversation) {
            if (key(actual) === key(target)) accepted = candidates.flatMap((observer) => {
                const isCurrent = observer.prepare()
                return isCurrent ? [{ observer, isCurrent }] : []
            })
        },
        beforeProjection() {
            accepted = accepted.filter(({ observer, isCurrent }) => {
                if (isCurrent()) return true
                observer.invalidate()
                return false
            })
        },
        afterProjection(receipt: PersistentUnitIntentProjectionReceipt) {
            if (receipt.target && key(receipt.target) === key(target)) projection = receipt
        },
        async finish(committed: boolean) {
            if (finished) return
            finished = true
            try {
                if (committed && projection) for (const { observer } of accepted) await observer.adopt(projection)
            } finally {
                release()
            }
        },
    }
}

export function trackConversationPatch(target: GeneratingConversation): () => void {
    const identity = key(target)
    let finish!: () => void
    const settled = new Promise<void>((resolve) => { finish = resolve })
    const patches = patchesInFlight.get(identity) ?? new Set<Promise<void>>()
    patches.add(settled)
    patchesInFlight.set(identity, patches)
    return () => {
        finish()
        patches.delete(settled)
        if (!patches.size && patchesInFlight.get(identity) === patches) patchesInFlight.delete(identity)
    }
}

export async function settleConversationPatches(target: GeneratingConversation): Promise<void> {
    const identity = key(target)
    for (let patches = patchesInFlight.get(identity); patches?.size; patches = patchesInFlight.get(identity)) {
        await Promise.all([...patches])
    }
}
