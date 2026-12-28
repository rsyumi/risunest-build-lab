import sendSound from '../../etc/send.mp3'
import type { NativeGenerationRouteStatus } from '../storage/nativeGenerationPort'
import type { PersistentDataStore } from '../storage/persistentDataStore'
import { allowNativeGenerationNavigation, reserveGeneration, type GenerationReservation } from './generationState'

/** The page state of a native send that outlived the page which started it. */
export interface RestoredGeneration {
    /**
     * Shows a running send as this page's own. While the page is reserved, a later status tries again.
     * A send whose process has ended runs no more, so it holds no other conversation back.
     */
    follow(status: NativeGenerationRouteStatus): void
    /** Announces the reply of a completed send after its adoption. */
    completed(status: NativeGenerationRouteStatus): void
    release(): void
}

// A page has one reservation, so every send that outlived the last page shares it.
const running = new Set<() => void>()
let reservation: GenerationReservation | null = null
let stoppedByUser = false

function reserve(): GenerationReservation | null {
    const stopAll = () => { for (const stop of [...running]) stop() }
    const reserved = reserveGeneration(() => {
        stoppedByUser = true
        stopAll()
    }, 'earlier-page')
    if (!reserved) return null
    stoppedByUser = false
    // The page starts without a selection, so the user must be able to open the conversation to see or stop the send.
    allowNativeGenerationNavigation(reserved)
    reserved.background?.signal.addEventListener('abort', stopAll, { once: true })
    return reserved
}

async function reportBackgroundExpiry(): Promise<void> {
    const [{ alertNormal }, { language }] = await Promise.all([import('../alert'), import('../../lang')])
    alertNormal(language.generationInterruptedInBackground)
}

async function announceReply(store: Pick<PersistentDataStore, 'readConversationWindow'>, status: NativeGenerationRouteStatus): Promise<void> {
    const { characterId, conversationId, messageId } = status
    const output = status.output === 'committed' && messageId
        ? await store.readConversationWindow({
            characterId, conversationId, anchorMessageId: messageId, anchorOccurrence: 'last', before: 0, after: 0, limit: 1,
        }) : null
    const [{ notifyGenerationCompletion }, { getDatabase }] = await Promise.all([
        import('./index.svelte'), import('../storage/database.svelte'),
    ])
    await notifyGenerationCompletion(output?.value.messages.find(row => row.chatId === messageId)?.data ?? '')
    if (getDatabase().playMessage) new Audio(sendSound).play().catch(() => {})
}

export function restoreGeneration(
    store: Pick<PersistentDataStore, 'readConversationWindow'>,
    stop: () => void,
): RestoredGeneration {
    const stopThis = () => stop()
    let released = false
    return {
        follow(status) {
            if (released) return
            if (status.phase === 'running' && !status.recovering && !running.has(stopThis)) {
                reservation ??= reserve()
                if (reservation) running.add(stopThis)
            }
            if (!running.has(stopThis)) return
            if (status.dispatch === 'issued') reservation?.background?.progress(1)
            if (status.phase === 'completed') reservation?.background?.settle(true)
        },
        completed(status) {
            // A reroll candidate is restored by its own recovery, not announced as a new reply.
            if (status.rerollPending || (status.output !== 'committed' && status.output !== 'emptyChoices')) return
            void announceReply(store, status).catch(error => console.error('Generation completion notice failed', error))
        },
        release() {
            released = true
            if (!running.delete(stopThis) || running.size > 0) return
            const ended = reservation
            reservation = null
            if (ended?.background?.takeExpiry() && !stoppedByUser) void reportBackgroundExpiry().catch(console.error)
            ended?.release()
        },
    }
}
