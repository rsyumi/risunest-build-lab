import { getRuntimePerformanceBudgets, subscribeRuntimePerformanceProfile } from '../runtimePerformanceProfile'
import { ByteBudgetLru } from '../util/byteBudgetLru'

// `stores.svelte.ts` resets this cache while it loads, so nothing here may import the stores, as the script engine does.

/**
 * Script results by text, rules and position. Null marks a pass that ran but has to run again, because the rules
 * read or wrote something the key does not hold.
 */
export function createScriptCache() {
    const budgets = getRuntimePerformanceBudgets()
    return new ByteBudgetLru<string, string | null>(
        budgets.scriptResultCacheBytes,
        (key, result) => 2 * (key.length + (result?.length ?? 0)),
        budgets.scriptResultCacheEntries,
    )
}

let processScriptCache = createScriptCache()

subscribeRuntimePerformanceProfile(resetScriptCache)

export function getScriptCache(hash: string) {
    return processScriptCache.get(hash)
}

export function cacheScript(hash: string, data: string | null) {
    processScriptCache.set(hash, data)
}

export function resetScriptCache() {
    processScriptCache = createScriptCache()
}
