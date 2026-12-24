import { untrack } from 'svelte'
import { untilAborted } from '../abortSignals'
import { hasCbsHistoryChanges, type CbsHistoryDependencies } from '../cbsHistoryAccess'
import type { ConversationViewportSnapshot } from '../conversationViewportSource'
import type { Message } from '../storage/database.svelte'
import type { PersistentDataRuntime } from '../storage/persistentDataRuntime'

/** What the open conversation is read from. */
export type DisplayHistoryStore = Pick<
    PersistentDataRuntime,
    'captureSelectedConversationAuthority' | 'getActiveConversationSession' | 'peekDisplayRecordRevision' | 'flushPendingDataLocallyForCheckpoint'
>

/** The messages a native display reads: the stored rows of one revision, and the edits that are not saved yet in the order they apply. */
export interface DisplayHistory {
    readonly revision: number
    /** With the edits applied. */
    readonly totalMessages: number
    readonly edits: readonly { start: number, deleteCount: number, messages: readonly Message[] }[]
    /** Keeps the revision readable after the store has moved on. */
    readonly lease?: string
}

/** The messages one pass read. */
export interface DisplayHistoryReads {
    all?: boolean
    count?: boolean
    rows?: [number, number][]
}

export interface CapturedDisplayHistory {
    readonly history: DisplayHistory
    /** Records what a pass read from this capture. */
    read(reads: DisplayHistoryReads | undefined): void
}

export interface DisplayHistorySource {
    /**
     * Whether the pass belongs to the open conversation, where listeners run and keep what they write, or to a detached copy.
     * Passes that can change the conversation are `ordered`: they run one at a time.
     */
    readonly pass: 'detached' | 'live' | 'ordered'
    /** Null while the saved records are behind the screen. */
    capture(): CapturedDisplayHistory | null
    /** Captures once what the display reads is saved, or what the store has when that fails. Null when the conversation is no longer open. */
    settle(signal?: AbortSignal): Promise<CapturedDisplayHistory | null>
}

interface DisplayHistoryRow {
    pass?: DisplayHistorySource['pass']
    /** Collects the messages the row depends on. */
    dependencies?: CbsHistoryDependencies
    /** The rows on screen, to notice an edit made while a pass was reading. */
    snapshot?(): ConversationViewportSnapshot | undefined
    onStale?(): void
}

const SAVE_WAIT_MS = 5_000
const SAVE_POLL_MS = 50
const LATE_POLL_MS = 500

/** Per conversation, the save that its rows wait for together. */
const saves = new Map<string, Promise<void>>()
/** Per conversation, a save that failed or did not end in time, with the revision it was to replace and the rows shown without it. */
const lateSaves = new Map<string, { revision: number | null, rows: Set<() => void> }>()

// Rows render together, and a capture copies every unsaved message. Only the passes that read a capture keep it,
// since the one after a cut holds every message that is left.
const captured = new WeakMap<object, { version: number, history: WeakRef<DisplayHistory> }>()

function capturedOnce(owner: object, version: number, revision: number, capture: () => DisplayHistory) {
    const last = captured.get(owner)
    const known = last?.version === version ? last.history.deref() : undefined
    if (known?.revision === revision) return known
    const history = capture()
    captured.set(owner, { version, history: new WeakRef(history) })
    return history
}

const changesRows = ({ deleteCount, messages }: DisplayHistory['edits'][number]) => deleteCount > 0 || messages.length > 0

/** The open conversation over the revision it was read from, or null when its unsaved rows are not known apart. */
function openHistory(store: DisplayHistoryStore, characterId: string, conversationId: string): DisplayHistory | null {
    const authority = store.captureSelectedConversationAuthority()
    if (authority) {
        const { overlay, storeRevision: revision, totalMessages } = authority
        if (authority.characterId !== characterId || authority.conversationId !== conversationId) return null
        if (!overlay) {
            return authority.sessionVersion === authority.persistedSessionVersion ? { revision, totalMessages, edits: [] } : null
        }
        if (overlay.revision !== revision || overlay.count !== totalMessages) return null
        return capturedOnce(overlay, overlay.version, revision, () => ({
            revision, totalMessages,
            edits: overlay.captureJournalRanges().map(({ start, deleteCount, messages }) => ({ start, deleteCount, messages })).filter(changesRows),
        }))
    }
    const session = store.getActiveConversationSession()
    if (!session?.isActive || session.characterId !== characterId || session.conversationId !== conversationId) return null
    const { storeRevision: revision, totalMessages } = session
    if (session.contentVersion <= session.persistedVersion) return { revision, totalMessages, edits: [] }
    // Without residency the session keeps no edits, only the whole conversation.
    if (session.residencyFallbackActive) return null
    return capturedOnce(session, session.version, revision, () => ({
        revision, totalMessages,
        edits: session.pendingMutations.map(({ start, deleteCount, messages }) => ({ start, deleteCount, messages })).filter(changesRows),
    }))
}

function isOpen(store: DisplayHistoryStore, characterId: string, conversationId: string): boolean {
    const open = store.captureSelectedConversationAuthority() ?? store.getActiveConversationSession()
    return open?.characterId === characterId && open.conversationId === conversationId
}

/** Whether the save finished. Undefined when it could not run now or did not end in time. */
function savedWithin(save: Promise<boolean>, ms: number): Promise<boolean | undefined> {
    return new Promise((resolve) => {
        const limit = setTimeout(resolve, ms)
        save.catch(() => undefined).then(resolve).finally(() => clearTimeout(limit))
    })
}

/** The open conversation as it is on screen: what the store holds and the rows that are not saved yet. */
export function openDisplayHistory(
    store: DisplayHistoryStore, characterId: string, conversationId: string, row: DisplayHistoryRow = {},
): DisplayHistorySource {
    const conversation = JSON.stringify([characterId, conversationId])
    const open = () => isOpen(store, characterId, conversationId)
    const revision = () => (store.captureSelectedConversationAuthority() ?? store.getActiveConversationSession())?.storeRevision ?? null
    const begin = (history: DisplayHistory): CapturedDisplayHistory => {
        const version = row.snapshot?.()?.historyVersion
        return {
            history,
            read(reads) {
                const { dependencies } = row
                if (!reads || !dependencies) return
                if (reads.all) dependencies.all = true
                if (reads.count) dependencies.count = true
                for (const [start, end] of reads.rows ?? []) dependencies.range(start, end)
                // The row's owner compares later edits only. One made during the pass is noticed here.
                const snapshot = row.snapshot?.()
                if (snapshot && hasCbsHistoryChanges(snapshot, version, dependencies)) row.onStale?.()
            },
        }
    }
    const current = () => {
        const history = openHistory(store, characterId, conversationId)
        return history && untrack(() => store.peekDisplayRecordRevision(characterId, conversationId)) === history.revision ? history : null
    }
    const capture = () => {
        const history = current()
        return history && begin(history)
    }
    const awaitSave = async () => {
        const deadline = Date.now() + SAVE_WAIT_MS
        while (open()) {
            const flush = async () => store.flushPendingDataLocallyForCheckpoint('display')
            const saved = await savedWithin(flush(), Math.max(0, deadline - Date.now()))
            if (saved || current()) return
            if (saved === false || Date.now() >= deadline) return watchLateSave()
            await new Promise(resolve => setTimeout(resolve, SAVE_POLL_MS))
        }
    }
    /** From now on the rows show what the store has at once. They render again when the late save lands. */
    const watchLateSave = () => {
        const known = lateSaves.get(conversation)
        if (known) { known.revision = revision(); return }
        const late = { revision: revision(), rows: new Set<() => void>() }
        lateSaves.set(conversation, late)
        const timer = setInterval(() => {
            const landed = !!current()
            if (!landed && open()) return
            clearInterval(timer)
            lateSaves.delete(conversation)
            if (landed) for (const render of late.rows) render()
        }, LATE_POLL_MS)
    }
    return {
        pass: row.pass ?? 'ordered',
        capture,
        async settle(signal) {
            if (!open()) return null
            // Another revision means that saves work again.
            if (lateSaves.get(conversation)?.revision !== revision()) {
                let save = saves.get(conversation)
                if (!save) saves.set(conversation, save = awaitSave().finally(() => saves.delete(conversation)))
                await (signal ? untilAborted(save, signal) : save)
                if (!open()) return null
                const captured = capture()
                if (captured) return captured
            }
            const { onStale } = row
            const rows = lateSaves.get(conversation)?.rows
            if (rows && onStale) {
                rows.add(onStale)
                signal?.addEventListener('abort', () => rows.delete(onStale), { once: true })
            }
            const history = openHistory(store, characterId, conversationId)
            return history && begin(history)
        },
    }
}

/** One stored revision, as an export renders it. */
export function pinnedDisplayHistory(history: DisplayHistory): DisplayHistorySource {
    const pinned: CapturedDisplayHistory = { history, read() {} }
    return { pass: 'detached', capture: () => pinned, settle: async () => pinned }
}
