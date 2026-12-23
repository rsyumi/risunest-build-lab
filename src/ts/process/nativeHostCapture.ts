import { get } from 'svelte/store'
import { getModelInfo, getRegisteredModel } from '../model/modellist'
import { LLMFormat } from '../model/types'
import { pluginStartupGate } from '../plugins/pluginStartupGate'
import { capturePluginParticipation, pluginV2 } from '../plugins/plugins.svelte'
import { getRuntimePerformanceProfile } from '../runtimePerformanceProfile'
import { CurrentTriggerIdStore } from '../stores.svelte'
import { appVer, getDatabase, type Database } from '../storage/database.svelte'
import { getStartupExclusions } from '../storage/deviceSettings'
import type { NativeGenerationHost } from '../storage/nativeGeneration'
import { prepareNativePersistenceValue } from '../storage/nativePersistenceValue'
import { isStartupExcluded } from '../storage/recoveryMode.svelte'
import type { ModelModeExtended } from './request/shared'
import { captureLocaleFormats } from './localeFormats'
import { localTimeZone } from './localTimeZone'
import { serveNativeMcpPage } from './mcp/nativeMcp'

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
    'aiModel' | 'customAPIFormat' | 'useInstructPrompt' | 'seperateModelsForAxModels' | 'seperateModels' | 'fallbackModels'>>

export function nativeRequestModel(preset: NativeSendPreset, db: Database): string | undefined {
    const settings = db.doNotChangeSeperateModels ? db : preset
    const models = settings.seperateModels
    const model = models && typeof models === 'object' && 'model' in models ? models.model : undefined
    return settings.seperateModelsForAxModels && typeof model === 'string' && model ? model : preset.aiModel
}

function primaryFallbacks(preset: NativeSendPreset, db: Database) {
    const models = (db.doNotChangeFallbackModels ? db : preset).fallbackModels?.model
    return Array.isArray(models) ? models : undefined
}

export function nativePrimaryRequestModel(preset: NativeSendPreset, db: Database): string | undefined {
    const first = primaryFallbacks(preset, db)?.[0]
    return typeof first === 'string' && first ? first : nativeRequestModel(preset, db)
}

/** Keep the participating wrappers in this document, outside the reservation payload. */
export function pinNativeProviders(plugins: NativeGenerationHost['plugins']): typeof pluginV2.providers | undefined {
    if (!plugins?.provider && !plugins?.requestProvider && !plugins?.fallbackProviders?.length) return
    const pins: typeof pluginV2.providers = new Map()
    for (const entry of [plugins.provider, plugins.requestProvider, ...(plugins.fallbackProviders ?? [])]) {
        if (!entry?.registered) continue
        const provider = pluginV2.providers.get(entry.name)
        if (provider) pins.set(entry.name, provider)
    }
    return pins
}

/** Pins the wrappers of the requests a send makes besides its own reply. */
export function capturePreparingProviders(plugins: NativeGenerationHost['plugins']) {
    const providers: typeof pluginV2.providers = new Map()
    for (const selected of [plugins?.scriptProviders, plugins?.auxProviders, plugins?.viewProviders]) {
        for (const { name, registered } of selected ?? []) {
            const provider = registered && pluginV2.providers.get(name)
            if (provider) providers.set(name, provider)
        }
    }
    return providers
}

export function captureNativeEnvironment(now: number) {
    const { language } = getDatabase()
    const triggerId = get(CurrentTriggerIdStore)
    return {
        cbs: {
            screenWidth: window.innerWidth,
            screenHeight: window.innerHeight,
            appVersion: appVer,
            language: typeof language === 'object' ? '' : String(language ?? ''),
            browserLanguage: navigator.language,
            localeFormats: captureLocaleFormats(),
            ...(triggerId !== null && { triggerId }),
        },
        timeZone: localTimeZone(now),
        regexExcluded: isStartupExcluded('regex', getStartupExclusions()),
    }
}

/** Whether a request can reach a Google model. Any of them can answer with an image, which the page stores. */
export function selectsGoogleModel(db: Database = getDatabase()): boolean {
    return [...selectedModelIds(db)].some(id => {
        const format = id === 'reverse_proxy' ? db.customAPIFormat : getModelInfo(id, db).format
        return format === LLMFormat.GoogleCloud || format === LLMFormat.VertexAIGemini
    })
}

/** Every model the settings select, for each request mode. `requested` is a model a caller names itself. */
function selectedModelIds(db: Database, requested?: string) {
    const ids: unknown[] = [db.aiModel, db.subModel, ...Object.values(db.seperateModels ?? {}), ...Object.values(db.fallbackModels ?? {}).flat(), requested]
    return new Set(ids.filter((id): id is string => typeof id === 'string'))
}

export function captureSelectedModels(db: Database = getDatabase(), requested?: string): NonNullable<NativeGenerationHost['models']> {
    const models: NonNullable<NativeGenerationHost['models']> = []
    for (const id of selectedModelIds(db, requested)) {
        const model = getRegisteredModel(id)
        if (model === undefined) continue
        if (!model) {
            models.push({ id })
            continue
        }
        const { name, shortName, internalID, provider, format, flags, parameters, tokenizer } = model
        models.push({ id, live: { name, shortName, internalID, provider, format, flags, parameters, tokenizer } })
    }
    return prepareNativePersistenceValue(models, 'selected models')
}

/** The WebView state the native route reads at reservation. `nestedRequests` adds the models of a send's own triggers and views. */
export function captureNativeHost(now = Date.now(), mode?: ModelModeExtended | 'send', nestedRequests = false,
    requestedModel?: string): NativeGenerationHost {
    // Send and preview have applied the target's preset and can also request a memory summary.
    const db = mode === 'send' ? getDatabase() : undefined
    const models = captureSelectedModels(undefined, requestedModel)
    // The app core asks this page to run a Hugging Face model.
    if ([...selectedModelIds(getDatabase(), requestedModel)].some(id => id.startsWith('hf:::'))) serveNativeMcpPage()
    return {
        ...captureNativeEnvironment(now),
        plugins: capturePluginParticipation(mode === 'send' ? 'memory' : mode,
            db && nativeRequestModel(db, db), db && primaryFallbacks(db, db), nestedRequests),
        ...(models.length && { models }),
        ...(getRuntimePerformanceProfile() === 'low-spec' && { lowSpec: true }),
    }
}

/**
 * The host state of a run that has waited for the plugins. What a plugin has not registered yet is left out, as a
 * request of the page leaves it out. Only plugins that wait for the first sync still count as starting.
 */
export function captureStartedHost(...capture: Parameters<typeof captureNativeHost>): NativeGenerationHost {
    const host = captureNativeHost(...capture)
    return { ...host, ...(host.plugins && { plugins: { ...host.plugins, settled: !pluginStartupGate.holding } }) }
}
