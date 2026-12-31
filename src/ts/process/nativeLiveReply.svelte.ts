import { tick } from 'svelte'
import { SvelteMap } from 'svelte/reactivity'
import type { StreamingDisplayOptimizationMode } from '../storage/database.svelte'
import type { NativeGenerationDecimal, NativeStreamEmotionHandler } from '../storage/nativeGeneration'
import {
    NATIVE_GENERATION_STATUS_WAIT_MS, NativeGenerationUnknownTicketError,
    type NativeGenerationLiveReplyStatus, type NativeGenerationPort,
} from '../storage/nativeGenerationPort'
import type { NativeGenerationGuardTicket } from '../storage/nativeGenerationGuard'
import { isPageHidden, subscribePageVisibility } from '../pageVisibility'
import { STREAMING_DISPLAY_INTERVAL_MS } from './streamingDisplayScheduler'

export interface NativeLiveReply extends NativeGenerationLiveReplyStatus {
    readonly text: string
    readonly mode: StreamingDisplayOptimizationMode
    readonly sequence: NativeGenerationDecimal
}

/** Where a streamed reply stands among the stored rows: after the one that was last when its text began. */
export interface NativeLiveReplyPlace {
    readonly after: string | undefined
    readonly index: number
}

interface ReplyReader {
    readonly key: string
    readonly read: NativeGenerationPort['stream']
    readonly release: () => void
    readonly onEmotions?: NativeStreamEmotionHandler
    seenEmotions: number
    reply: NativeLiveReply
    have?: NativeGenerationDecimal
    closed: boolean
    display?: { sequence: NativeGenerationDecimal; appliedAt: number; acknowledged: boolean }
    place?: NativeLiveReplyPlace
    readBackoff: boolean
    /** Whether the view has yet to catch up with the reply since the chat was left or hidden. */
    away: boolean
    /** Resolves once the rows before the reply are in place. Its text is read earlier, but not shown. */
    ready?: Promise<void>
    stopWaiting?: () => void
}

const replies = new SvelteMap<string, NativeLiveReply>()
const readers = new Map<string, ReplyReader>()
const watchedTargets = new Map<string, { mounts: number }>()
/** The last reply of a conversation that came as a stream. It can be stored before any of its text was read. */
const streamedReplies = new Map<string, string>()
let visibilityGeneration = 0
let readInFlight = false
let stopVisibility: (() => void) | undefined

const targetKey = (characterId: string, conversationId: string) => JSON.stringify([characterId, conversationId])
const visible = () => typeof document !== 'undefined' && !isPageHidden()
const onScreen = (key: string) => visible() && watchedTargets.has(key)

export function getNativeLiveReply(characterId?: string, conversationId?: string): NativeLiveReply | undefined {
    if (characterId && conversationId) return replies.get(targetKey(characterId, conversationId))
}

export function noteStreamedReply({ characterId, conversationId, messageId, streamed }: {
    characterId: string
    conversationId: string
    messageId?: string
    streamed?: true
}): void {
    if (streamed && messageId) streamedReplies.set(targetKey(characterId, conversationId), messageId)
}

export function isStreamedReply(characterId?: string, conversationId?: string, messageId?: string): boolean {
    return !!characterId && !!conversationId && !!messageId && streamedReplies.get(targetKey(characterId, conversationId)) === messageId
}

/** Whether the view shows the reply as far as it is processed. A chat that comes back shows an older text at first. */
export function isNativeLiveReplyOnScreen({ characterId, conversationId }: { characterId: string; conversationId: string }): boolean {
    const key = targetKey(characterId, conversationId)
    return onScreen(key) && !readers.get(key)?.away
}

/** The place the first shown text of the reply took, also after its conversation was left and opened again. */
export function placeNativeLiveReply({ characterId, conversationId, ticket }: NativeLiveReply, tail: NativeLiveReplyPlace): NativeLiveReplyPlace {
    const reader = readers.get(targetKey(characterId, conversationId))
    if (reader?.reply.ticket.epoch !== ticket.epoch || reader.reply.ticket.sequence !== ticket.sequence) return tail
    return reader.place ??= tail
}

function visibilityChanged(): void {
    visibilityGeneration++
    if (visible()) requestLatest()
    else for (const reader of readers.values()) leave(reader)
}

function leave(reader: ReplyReader): void {
    reader.away = true
    reader.stopWaiting?.()
    finishDisplay(reader)
}

/** Called by a mounted chat view for its currently displayed conversation. */
export function watchNativeLiveReplyTarget(characterId?: string, conversationId?: string): () => void {
    if (!characterId || !conversationId || typeof document === 'undefined') return () => {}
    const key = targetKey(characterId, conversationId)
    if (watchedTargets.size === 0) stopVisibility = subscribePageVisibility(visibilityChanged)
    const scope = watchedTargets.get(key) ?? { mounts: 0 }
    scope.mounts++
    watchedTargets.set(key, scope)
    requestLatest()
    let watching = true
    return () => {
        if (!watching) return
        watching = false
        if (--scope.mounts === 0) {
            watchedTargets.delete(key)
            const reader = readers.get(key)
            if (reader) leave(reader)
        }
        if (watchedTargets.size === 0) {
            stopVisibility?.()
            stopVisibility = undefined
        }
    }
}

/** Attaches for the lifetime of the guarded ticket, including its final projection. */
export function startNativeLiveReply(
    status: NativeGenerationLiveReplyStatus,
    mode: StreamingDisplayOptimizationMode,
    read: NativeGenerationPort['stream'],
    onEmotions?: NativeStreamEmotionHandler,
    ready?: Promise<void>,
): () => void {
    const { characterId, conversationId } = status
    const key = targetKey(characterId, conversationId)
    readers.get(key)?.release()
    const reader: ReplyReader = {
        key, read, onEmotions, seenEmotions: 0, closed: false, readBackoff: false, away: !onScreen(key), ready,
        reply: { ...status, text: '', mode, sequence: '0' },
        release() {
            reader.stopWaiting?.()
            if (readers.get(key) !== reader) return
            readers.delete(key)
            replies.delete(key)
            requestLatest()
        },
    }
    readers.set(key, reader)
    replies.set(key, reader.reply)
    noteStreamedReply({ ...status, streamed: true })
    requestLatest()
    return reader.release
}

/** A prepared preview has reached the chat display, or its view can no longer render it. */
export function acknowledgeNativeLiveReply(
    characterId: string,
    conversationId: string,
    ticket: NativeGenerationGuardTicket,
    sequence: NativeGenerationDecimal,
): void {
    const reader = readers.get(targetKey(characterId, conversationId))
    if (reader?.display?.sequence === sequence &&
        reader.reply.ticket.epoch === ticket.epoch && reader.reply.ticket.sequence === ticket.sequence) finishDisplay(reader)
}

function requestLatest(): void {
    if (readInFlight || !visible()) return
    for (const [key, scope] of watchedTargets) {
        const reader = readers.get(key)
        if (!reader || reader.closed || reader.display || reader.readBackoff) continue
        readInFlight = true
        void readLatest(reader, scope, visibilityGeneration)
        return
    }
}

async function readLatest(reader: ReplyReader, scope: { mounts: number }, visibility: number): Promise<void> {
    const isCurrent = () => readers.get(reader.key) === reader
        && watchedTargets.get(reader.key) === scope && visibilityGeneration === visibility && visible()
    try {
        const update = reader.onEmotions
            ? await reader.read(reader.reply.ticket, reader.have, NATIVE_GENERATION_STATUS_WAIT_MS, reader.seenEmotions)
            : await reader.read(reader.reply.ticket, reader.have, NATIVE_GENERATION_STATUS_WAIT_MS)
        if (!isCurrent()) return
        // An answer without a text shows nothing, and the read for the first text follows it at once.
        if (reader.ready && (update.sequence !== reader.reply.sequence || (update.streamEmotions?.count ?? 0) > reader.seenEmotions)) {
            await Promise.race([reader.ready, new Promise<void>(resolve => { reader.stopWaiting = resolve })])
            if (!isCurrent()) return
            reader.ready = undefined
        }
        if (reader.onEmotions && update.streamEmotions && update.streamEmotions.count > reader.seenEmotions) {
            // A failure must not hide the reply text, and a repeated read must not record the same names again.
            await reader.onEmotions(update.streamEmotions, isCurrent).catch(error => console.error(error))
            if (!isCurrent()) return
            reader.seenEmotions = update.streamEmotions.count
        }
        reader.closed = update.closed
        // Sequence zero also represents a closed stream whose last frame is no longer available.
        if (update.sequence === '0' && update.closed) return
        reader.have = update.sequence
        if (!update.behind) reader.away = false
        if (update.sequence === reader.reply.sequence) return
        if (!reader.closed) reader.display = { sequence: update.sequence, appliedAt: performance.now(), acknowledged: false }
        reader.reply = {
            ...reader.reply,
            sequence: update.sequence,
            text: reader.reply.text.slice(0, update.keep) + update.append,
        }
        replies.set(reader.key, reader.reply)
    } catch (error) {
        if (!isCurrent()) return
        if (error instanceof NativeGenerationUnknownTicketError) reader.closed = true
        else retryReadAfterDelay(reader)
    } finally {
        readInFlight = false
        requestLatest()
    }
}

function finishDisplay(reader: ReplyReader): void {
    const display = reader.display
    if (!display || display.acknowledged) return
    display.acknowledged = true
    const remainingMs = Math.max(0, Math.ceil(display.appliedAt + STREAMING_DISPLAY_INTERVAL_MS - performance.now()))
    const ready = reader.reply.mode === 'off'
        ? tick().then(() => new Promise<void>(resolve => requestAnimationFrame(() => resolve())))
        : Promise.all([tick(), new Promise<void>(resolve => setTimeout(resolve, remainingMs))])
    void ready.then(() => {
        reader.display = undefined
        requestLatest()
    })
}

function retryReadAfterDelay(reader: ReplyReader): void {
    // A lost display reply never changes the generation. Read again with the last applied cursor.
    reader.readBackoff = true
    setTimeout(() => {
        reader.readBackoff = false
        requestLatest()
    }, STREAMING_DISPLAY_INTERVAL_MS)
}
