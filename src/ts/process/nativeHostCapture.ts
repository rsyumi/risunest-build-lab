import { capturePluginParticipation } from '../plugins/plugins.svelte'
import { getRuntimePerformanceProfile } from '../runtimePerformanceProfile'
import { appVer, getDatabase, type Database } from '../storage/database.svelte'
import { getStartupExclusions } from '../storage/deviceSettings'
import type { NativeGenerationHost } from '../storage/nativeGeneration'
import { isStartupExcluded } from '../storage/recoveryMode.svelte'
import type { ModelModeExtended } from './request/shared'

const hour = 3_600_000
const day = 24 * hour

/**
 * The offsets `Date`'s local getters add from the first of December two years back to 30 days after `now`, sampled
 * each hour and located to the millisecond, so a local new year's eve before `now` is inside. `dateTimeFormat` names
 * months and weekdays through `Intl.DateTimeFormat`, whose default time zone engines take from the same ICU default as
 * `Date`.
 */
export function localTimeZone(now = Date.now()): NativeGenerationHost['timeZone'] {
    const offset = (t: number) => {
        const date = new Date(t)
        return Date.UTC(date.getFullYear(), date.getMonth(), date.getDate(), date.getHours(), date.getMinutes(),
            date.getSeconds(), date.getMilliseconds()) - t
    }
    const start = Date.UTC(new Date(now).getUTCFullYear() - 2, 11, 1)
    const end = now + 30 * day
    const transitions: [number, number][] = [[start, offset(start)]]
    for (let t = start; t < end;) {
        const next = Math.min(t + hour, end)
        if (offset(next) === offset(t)) {
            t = next
            continue
        }
        let low = t
        let high = next
        while (high - low > 1) {
            const middle = Math.floor((low + high) / 2)
            if (offset(middle) === offset(low)) low = middle
            else high = middle
        }
        if (high < end) transitions.push([high, offset(high)])
        t = high
    }
    return { transitions, end }
}

export type NativeSendPreset = Partial<Pick<Database,
    'aiModel' | 'customAPIFormat' | 'useInstructPrompt' | 'seperateModelsForAxModels' | 'seperateModels'>>

export function nativeRequestModel(preset: NativeSendPreset, db: Database): string | undefined {
    const settings = db.doNotChangeSeperateModels ? db : preset
    const models = settings.seperateModels
    const model = models && typeof models === 'object' && 'model' in models ? models.model : undefined
    return settings.seperateModelsForAxModels && typeof model === 'string' && model ? model : preset.aiModel
}

export function captureNativeEnvironment(now: number) {
    const { language } = getDatabase()
    return {
        cbs: {
            screenWidth: window.innerWidth,
            screenHeight: window.innerHeight,
            appVersion: appVer,
            language: typeof language === 'object' ? '' : String(language ?? ''),
            browserLanguage: navigator.language,
        },
        timeZone: localTimeZone(now),
        regexExcluded: isStartupExcluded('regex', getStartupExclusions()),
    }
}

/** The WebView state the native route reads at reservation. */
export function captureNativeHost(now = Date.now(), mode?: ModelModeExtended | 'send'): NativeGenerationHost {
    // Send and preview have applied the target's preset and can also request a memory summary.
    const db = mode === 'send' ? getDatabase() : undefined
    return {
        ...captureNativeEnvironment(now),
        plugins: capturePluginParticipation(mode === 'send' ? 'memory' : mode, db && nativeRequestModel(db, db)),
        ...(getRuntimePerformanceProfile() === 'low-spec' && { lowSpec: true }),
    }
}
