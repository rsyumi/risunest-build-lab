import type { DataRevision, HeldRevisionQuery, HeldRevisionRequest, HeldRevision, PersistentDataStore, PersistentRevisionLease } from './persistentDataStore'
import { releasePersistentRevisionLease } from './persistentRecordIterator'

/** The lease that a committing command answered with, together with what the adoption of its commit reads. */
export interface CommitTakeover {
    readonly revision: DataRevision
    readonly libraryIdentity: string
    readonly taken: boolean
    /** Hands the lease to the adoption that reads through it and then releases it. Only the first call gets it. */
    take(): PersistentRevisionLease | undefined
}

/** Invokes a command with a request for the reads. Every try goes through it, since a lease has the name of one request. */
export type TakeoverAsk = <Reply extends object>(invoke: (takeover?: HeldRevisionRequest) => Promise<Reply>) => Promise<Reply>

const logRelease = (error: unknown) => console.error('A revision lease was not released', error)

/**
 * Runs `operation`, which invokes a committing command through `ask` and adopts the commit with what `answered` has then.
 * A lease that nobody took by the end of it is released.
 */
export async function withCommitTakeover<T>(
    store: Pick<PersistentDataStore, 'heldRevisions'>,
    captureReads: () => readonly HeldRevisionQuery[],
    operation: (ask: TakeoverAsk, answered: () => CommitTakeover | undefined) => Promise<T>,
): Promise<T> {
    const held = store.heldRevisions
    if (!held) return operation(invoke => invoke(), () => undefined)
    let takeover: CommitTakeover | undefined
    const end = () => {
        const unused = takeover?.take()
        takeover = undefined
        if (unused) void releasePersistentRevisionLease(unused).catch(logRelease)
    }
    try {
        return await operation(async <Reply extends object>(invoke: (takeover?: HeldRevisionRequest) => Promise<Reply>) => {
            const request = held.request(captureReads())
            let reply: Reply & { takeover?: HeldRevision }
            try {
                reply = await invoke(request)
            } catch (error) {
                // The command can have leased the revision before its answer was lost.
                void held.abandon(request).catch(logRelease)
                throw error
            }
            end()
            const answer = reply.takeover
            if (answer) {
                delete reply.takeover
                let lease: PersistentRevisionLease | undefined = held.open(answer)
                takeover = {
                    revision: answer.revision, libraryIdentity: answer.libraryIdentity,
                    get taken() { return !lease },
                    take() {
                        const taken = lease
                        lease = undefined
                        return taken
                    },
                }
            }
            return reply
        }, () => takeover)
    } finally { end() }
}
