import { getRuntimePerformanceBudgets, subscribeRuntimePerformanceProfile } from '../runtimePerformanceProfile'
import { ByteBudgetLru } from '../util/byteBudgetLru'
import type { DisplayReadRecord } from './scriptVariableReads'

// `stores.svelte.ts` resets this cache while it loads, so nothing here may import the stores, as the script engine does.

interface CachedScriptResult {
    data: string
    /** Chat variables the cached regex work read, replayed into the row that reuses it. */
    reads: readonly string[]
    untrackedReads: boolean
}

function createScriptCache() {
    const budgets = getRuntimePerformanceBudgets()
    return new ByteBudgetLru<string, CachedScriptResult>(
        budgets.scriptResultCacheBytes,
        (key, result) => 2 * (
            key.length + result.data.length +
            result.reads.reduce((total, read) => total + read.length, 0)
        ),
        budgets.scriptResultCacheEntries,
    )
}

let processScriptCache = createScriptCache()

subscribeRuntimePerformanceProfile(resetScriptCache)

export function getScriptCache(hash: string) {
    return processScriptCache.get(hash)
}

export function cacheScript(hash: string, data: string, reads: DisplayReadRecord) {
    processScriptCache.set(hash, { data, reads: [...reads.keys], untrackedReads: reads.untracked })
}

export function resetScriptCache() {
    processScriptCache = createScriptCache()
}
