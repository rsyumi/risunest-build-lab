import { canonicalJson } from './saveCoordinatorHelpers'
import type { DataRevision, HeldRevision, HeldRevisionQuery, HeldRevisionRequest, PersistentDataStore, PersistentRevisionLease } from './persistentDataStore'

/**
 * Gives `store` the leases that the app core opens for a page while it answers a commit. The leases read the store, so
 * a test sees what an adoption reads and through which lease, and `open` names those that nobody released.
 */
export function holdTakeovers(store: PersistentDataStore) {
    const open = new Map<string, PersistentRevisionLease>()
    const requests: HeldRevisionRequest[] = []
    const reads: HeldRevisionQuery[] = []
    /** The reads through a lease that its request did not name. */
    const missed: HeldRevisionQuery[] = []
    const release = async (name: string) => {
        const lease = open.get(name)
        open.delete(name)
        await lease?.release()
    }
    Object.assign(store, { heldRevisions: {
        request(asked) {
            const request = { lease: `snapshot-${crypto.randomUUID()}`, document: 'page', reads: asked }
            requests.push(request)
            return request
        },
        open({ lease: name }) {
            const lease = open.get(name)!
            const asked = requests.find((request) => request.lease === name)!.reads.map(canonicalJson)
            const note = (query: HeldRevisionQuery) => {
                reads.push(query)
                if (!asked.includes(canonicalJson(query))) missed.push(query)
            }
            return {
                ...lease,
                ...(lease.readWorkingSetChangePage && { readWorkingSetChangePage: (afterRevision, afterKey, limit) => {
                    note({ read: 'workingSetChanges', afterRevision, afterKey, limit })
                    return lease.readWorkingSetChangePage!(afterRevision, afterKey, limit)
                } }),
                readConversationMetadata(characterId, conversationId) {
                    note({ read: 'conversationMetadata', characterId, conversationId })
                    return lease.readConversationMetadata(characterId, conversationId)
                },
                readConversationWindow(query) {
                    note({ read: 'conversationWindow', query })
                    return lease.readConversationWindow(query)
                },
                release: () => release(name),
            } satisfies PersistentRevisionLease
        },
        abandon: ({ lease }) => release(lease),
    } satisfies PersistentDataStore['heldRevisions'] })
    const answer = async (request: HeldRevisionRequest | undefined, committed: DataRevision): Promise<{ takeover?: HeldRevision }> => {
        if (!request) return {}
        const [lease, libraryIdentity] = [await store.acquireCurrentRevision(), await store.readLibraryIdentity!()]
        if (lease.revision < committed) throw new Error('The commit is missing from the store')
        open.set(request.lease, lease)
        return { takeover: { lease: request.lease, revision: lease.revision, libraryIdentity: libraryIdentity!, reads: [] } }
    }
    return {
        open, requests, reads, missed,
        /** Leases the current revision, as the command does after its commit. */
        answer,
        /** Runs a command without the request for a takeover and adds the takeover to what it answers of a commit. */
        async invoke<Reply>(run: (args: Record<string, any>) => Promise<Reply>, { takeover, ...args }: Record<string, any> = {}): Promise<Reply> {
            const reply = await run(args)
            const committed = reply as { kind?: string; at?: string; revision: DataRevision } | undefined
            return takeover && (committed?.kind === 'committed' || committed?.at) ? { ...reply, ...await answer(takeover, committed.revision) } : reply
        },
    }
}
