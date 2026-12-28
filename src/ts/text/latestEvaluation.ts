/**
 * Runs one evaluation at a time, and after it only the newest one asked for meanwhile. An evaluation that a newer one or
 * `cancel` replaced resolves to undefined, whatever its outcome.
 */
export function latestEvaluation() {
    let running: Promise<unknown> | null = null
    let latest = 0
    return Object.assign(async function run<T>(evaluate: () => Promise<T>): Promise<T | undefined> {
        const own = ++latest
        while (running) {
            await running.catch(() => {})
            if (own !== latest) return undefined
        }
        const task = evaluate()
        running = task
        try {
            const result = await task
            return own === latest ? result : undefined
        } catch (error) {
            if (own !== latest) return undefined
            throw error
        } finally {
            if (running === task) running = null
        }
    }, { cancel() { latest++ } })
}
