import { toStore } from 'svelte/store'
import type {
    NativeGenerationDecimal, NativeGenerationFinishRerollRequest, NativeGenerationFinishRerollResult,
    NativeGenerationStreamUpdate,
} from './nativeGeneration'
import type { MessageGenerationInfo } from './database.svelte'
import type { DataRevision, HeldRevision, HeldRevisionRequest } from './persistentDataStore'
import type {
    NativeGenerationGuardPhase,
    NativeGenerationGuardStatus,
    NativeGenerationGuardTarget,
    NativeGenerationGuardTicket,
} from './nativeGenerationGuard'

// The native generation commands the storage runtime calls. The command facade
// implements this port; the runtime never names a command itself.

/** A send that no longer runs and could not be settled yet. `stalled-reply` also keeps a reply that still has to be stored. */
export type StalledNativeSend = 'stalled' | 'stalled-reply'

/** The `RouteStatus` fields storage reads; the command DTO is assignable to it. */
export interface NativeGenerationRouteStatus extends NativeGenerationGuardStatus {
    readonly characterId: string
    readonly conversationId: string
    readonly streaming: boolean
    /** The reply comes as a stream, also once it is done. */
    readonly streamed?: true
    readonly recovering?: true
    /** A reply of the recovering send is kept, and native stores it in a later process at the latest. */
    readonly replyKept?: true
    readonly rerollPending?: true
    readonly rerollDetached?: true
    readonly banCharacterset?: readonly string[]
    readonly cancelDecision?: NativeGenerationCancelReason | null
    readonly deferStreamingDisplay?: boolean
    readonly messageId?: string
    readonly continuedMessageId?: string
    readonly messageTime?: number
    readonly generationInfo?: MessageGenerationInfo
    readonly outputRecordKeys?: readonly string[]
    readonly dispatch?: 'none' | 'issued' | 'uncertain'
    readonly toolAlerts?: readonly string[]
    /** The revision of the ticket's last commit, or null before its first. */
    readonly committedRevision?: DataRevision | null
}

export interface NativeGenerationLiveReplyStatus extends NativeGenerationGuardTarget {
    readonly ticket: NativeGenerationGuardTicket
    readonly messageId: string
    readonly continuedMessageId?: string
    readonly time: number
    readonly generationInfo?: MessageGenerationInfo
    readonly deferDisplay: boolean
}

/** The `Proof` fields adoption reads; the command DTO is assignable to it. */
export interface NativeGenerationProof {
    readonly ticket: NativeGenerationGuardTicket
    readonly revision: DataRevision
    readonly at: 'preparing' | 'issued' | Exclude<NativeGenerationGuardPhase, 'reserved' | 'running'>
    /** Unit keys in the encoding the working-set projection consumes. */
    readonly affectedUnitKeys: readonly string[]
    readonly outputRecordKeys?: readonly string[]
    /** The row of the reply once it is stored. */
    readonly outputMessageId?: string | null
    takeover?: HeldRevision
}

/** A persona write targets the selection captured at reservation. Hold changes to that selection too. */
export function nativeGenerationRecordGuardKeys(keys: readonly string[] = []): readonly string[] {
    return keys.some(key => JSON.parse(key)[0] === 'persona')
        ? [...keys, JSON.stringify(['root', 'selectedPersona'])]
        : keys
}

export function nativeGenerationPreparationGuardKeys(target: NativeGenerationGuardTarget, records?: readonly string[]): string[] {
    const keys = [
        ['root', 'statics'], ['character', target.characterId, 'lastInteraction'],
        ['conversation', target.characterId, target.conversationId, 'lastMemory'],
        ['conversation', target.characterId, target.conversationId, 'supaMemoryData'],
    ].map(key => JSON.stringify(key))
    return keys.concat(nativeGenerationRecordGuardKeys(records))
}

/** A stored ticket can also name `edit` or `plugin`, which an earlier version sent. */
export type NativeGenerationCancelReason = 'user' | 'authority' | 'lifecycle' | 'edit' | 'plugin'
export interface NativeGenerationCancelOptions {
    /** Leaves a send alone whose reply was accepted. */
    beforeReply?: true
    /** Whether a Stop was pressed in the chat of the reply. It keeps the text shown there, elsewhere all that was received. */
    onScreen?: boolean
}

/** Buffered retries use the reservation's list, even when an edit predates this subscription. */
export function watchNativeGenerationBans(bans: readonly string[], read: () => { banCharacterset?: readonly string[] } | null | undefined, stop: () => void) {
    const changed = () => {
        const database = read()
        if (!database) return false
        const current = database.banCharacterset ?? []
        return current.length !== bans.length || bans.some((set, i) => set !== current[i])
    }
    if (changed()) {
        stop()
        return
    }
    return toStore(changed).subscribe(different => { if (different) stop() })
}

/** The longest `native_generation_status` wait native accepts. */
export const NATIVE_GENERATION_STATUS_WAIT_MS = 25_000

/** The status refusal for a ticket native no longer knows, as the port reports it. */
export class NativeGenerationUnknownTicketError extends Error {
    constructor(message = 'Native generation ticket is unknown') {
        super(message)
        this.name = 'NativeGenerationUnknownTicketError'
    }
}

export interface NativeGenerationPort {
    /** `native_generation_active`: Running or unresolved tickets of the active library. */
    active(): Promise<readonly NativeGenerationRouteStatus[]>
    /** Lets a new document supersede the previous plugin consumer before serving any work. */
    handoffRestoredHost?(ticket: NativeGenerationGuardTicket, signal: AbortSignal, onProviderStart?: () => (streaming: boolean) => void): Promise<void>
    /** Surfaces the live plugin failure of a current, newly followed ticket after adoption. */
    reportRestoredHostFailure?(status: NativeGenerationRouteStatus): void
    reportRestoredToolAlert?(message: string): void
    /**
     * `native_generation_status`, returning after a phase or dispatch change or the wait. It
     * rejects with `NativeGenerationUnknownTicketError` when native no longer knows the ticket.
     */
    status(ticket: NativeGenerationGuardTicket, waitMs?: number): Promise<NativeGenerationRouteStatus>
    /** Reads the current reply text or a delta from the last delivered display sequence. */
    stream(ticket: NativeGenerationGuardTicket, have: NativeGenerationDecimal | undefined, waitMs: number, seenEmotions?: number): Promise<NativeGenerationStreamUpdate>
    /** `native_generation_proof`: the ticket's commits so far, before its request, after it or at its end. */
    proof(ticket: NativeGenerationGuardTicket, takeover?: HeldRevisionRequest): Promise<NativeGenerationProof>
    /** Settle a tracked candidate or recover it after its renderer is gone. */
    finishReroll?(request: NativeGenerationFinishRerollRequest): Promise<NativeGenerationFinishRerollResult>
    /** `native_generation_cancel`. */
    cancel(ticket: NativeGenerationGuardTicket, reason: NativeGenerationCancelReason, options?: NativeGenerationCancelOptions): Promise<unknown>
}
