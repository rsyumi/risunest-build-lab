/** How long a call may hold its turn. A server that never answers must not hold the calls behind it for longer. */
const HELD_MS = 600_000

/**
 * Lets `atOnce` calls run at once, fewer than the sessions the app core keeps. Later calls wait in the order they came,
 * and an aborted one leaves the queue. The function a turn gives back ends it. A call that is still running after ten
 * minutes passes its turn on and keeps its session.
 */
export function nativeTurns(atOnce: number): (signal?: AbortSignal | null) => Promise<() => void> {
    let running = 0
    const waiting = new Set<() => void>()
    const pass = () => {
        const [next] = waiting
        if (!next) {
            running--
            return
        }
        waiting.delete(next)
        next()
    }
    return async signal => {
        signal?.throwIfAborted()
        if (running < atOnce) running++
        else await new Promise<void>((resolve, reject) => {
            const start = () => {
                signal?.removeEventListener('abort', leave)
                resolve()
            }
            const leave = () => {
                waiting.delete(start)
                reject(signal!.reason)
            }
            waiting.add(start)
            signal?.addEventListener('abort', leave, { once: true })
        })
        let held = true
        const end = () => {
            if (!held) return
            held = false
            clearTimeout(timer)
            pass()
        }
        const timer = setTimeout(end, HELD_MS)
        return end
    }
}
