// How long a send waits for another writer of the store. The app core waits as long in each step of an accepted send.
const LIMIT_MS = 30_000
const PAUSE_MS = 100

/** Whether another writer kept the store past the wait of a call, so the same call can succeed later. */
export function isStoreBusy(error: unknown): boolean {
    if (!error || typeof error !== 'object' || !('code' in error)) return false
    // A lock that outlasts the wait of SQLite has no code of its own.
    return error.code === 'commit-busy' || (error.code === 'store-error' && 'message' in error
        && (error.message === 'database is locked' || error.message === 'database table is locked'))
}

/** Repeats a call that a busy store refused until the store is free, the time is over or `goesOn` ends it. */
export async function onceStoreFree<T>(call: () => Promise<T>, goesOn: () => boolean): Promise<T> {
    const started = performance.now()
    for (;;) {
        try {
            return await call()
        } catch (error) {
            if (!isStoreBusy(error)) throw error
            await new Promise(resolve => setTimeout(resolve, PAUSE_MS))
            if (!goesOn() || performance.now() - started >= LIMIT_MS) throw error
        }
    }
}
