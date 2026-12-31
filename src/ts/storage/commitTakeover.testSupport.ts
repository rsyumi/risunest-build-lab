import type { DataRevision, HeldRevision, HeldRevisionRequest, PersistentDataStore, PersistentRevisionLease } from './persistentDataStore'

/**
 * Gives `store` the leases that the app core opens for a page while it answers a commit. The leases read the store, so
 * a test sees what an adoption reads and through which lease, and `open` names those that nobody released.
 */
export function holdTakeovers(store: PersistentDataStore) {
    const open = new Map<string, PersistentRevisionLease>()
    const requests: HeldRevisionRequest[] = []
    const release = async (name: string) => {
        const lease = open.get(name)
        open.delete(name)
        await lease?.release()
    }
    Object.assign(store, { heldRevisions: {
        request(reads) {
            const request = { lease: `snapshot-${crypto.randomUUID()}`, document: 'page', reads }
            requests.push(request)
            return request
        },
        open: ({ lease: name }) => ({ ...open.get(name)!, release: () => release(name) }),
        abandon: ({ lease }) => release(lease),
    } satisfies PersistentDataStore['heldRevisions'] })
    return {
        open, requests,
        /** Leases the current revision, as the command does after its commit. */
        async answer(request: HeldRevisionRequest | undefined, committed: DataRevision): Promise<{ takeover?: HeldRevision }> {
            if (!request) return {}
            const [lease, libraryIdentity] = [await store.acquireCurrentRevision(), await store.readLibraryIdentity!()]
            if (lease.revision < committed) throw new Error('The commit is missing from the store')
            open.set(request.lease, lease)
            return { takeover: { lease: request.lease, revision: lease.revision, libraryIdentity, reads: [] } }
        },
    }
}
