import type { GeneratingConversation } from './persistentDataStore'

export function createGeneratingConversationRegistry() {
    const entries = new Map<string, { target: GeneratingConversation; owners: Set<symbol> }>()
    const waiters = new Map<string, Set<() => void>>()
    const key = (target: GeneratingConversation) => JSON.stringify([target.characterId, target.conversationId])
    const released = (identity: string) => {
        const waiting = waiters.get(identity)
        waiters.delete(identity)
        for (const wake of waiting ?? []) wake()
    }
    return {
        register(target: GeneratingConversation): () => void {
            if (!target.characterId || !target.conversationId) throw new TypeError('Generation requires stable IDs')
            const identity = key(target), owner = Symbol()
            const entry = entries.get(identity) ?? { target: { ...target }, owners: new Set<symbol>() }
            entry.owners.add(owner)
            entries.set(identity, entry)
            return () => {
                entry.owners.delete(owner)
                if (!entry.owners.size && entries.get(identity) === entry) {
                    entries.delete(identity)
                    released(identity)
                }
            }
        },
        complete(target: GeneratingConversation): void {
            if (entries.delete(key(target))) released(key(target))
        },
        snapshot(): GeneratingConversation[] { return [...entries.values()].map((entry) => ({ ...entry.target })) },
        /**
         * Calls `listener` once no generation lists `target`: at once when none does, otherwise when the
         * last one releases it. Aborting `signal` ends the wait without calling it.
         */
        afterRelease(target: GeneratingConversation, listener: () => void, signal?: AbortSignal): void {
            if (signal?.aborted) return
            const identity = key(target)
            if (!entries.has(identity)) {
                listener()
                return
            }
            const stop = () => {
                const waiting = waiters.get(identity)
                waiting?.delete(wake)
                if (waiting?.size === 0) waiters.delete(identity)
            }
            const wake = () => {
                signal?.removeEventListener('abort', stop)
                listener()
            }
            signal?.addEventListener('abort', stop, { once: true })
            const waiting = waiters.get(identity) ?? new Set<() => void>()
            waiting.add(wake)
            waiters.set(identity, waiting)
        },
    }
}

export const generatingConversations = createGeneratingConversationRegistry()
export const registerGeneratingConversation = generatingConversations.register
