import { capturePluginParticipation } from '../plugins/plugins.svelte'
import { getRuntimePerformanceProfile } from '../runtimePerformanceProfile'
import { appVer, getDatabase, type Database } from '../storage/database.svelte'
import { getStartupExclusions } from '../storage/deviceSettings'
import type { NativeGenerationHost } from '../storage/nativeGeneration'
import { isStartupExcluded } from '../storage/recoveryMode.svelte'
import type { ModelModeExtended } from './request/shared'
import { localTimeZone } from './localTimeZone'

export { localTimeZone }

// Jinja's %b and %B use the WebView's default locale, independently of the app's language.
export function templateMonthNames() {
    const names = (month: 'short' | 'long') => {
        const formatter = new Intl.DateTimeFormat(undefined, { month })
        return Array.from({ length: 12 }, (_, index) => formatter.format(new Date(2000, index, 15)))
    }
    return { short: names('short'), long: names('long') }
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
