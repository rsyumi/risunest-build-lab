import { invoke } from '@tauri-apps/api/core'
import { alertError } from '../alert'
import { recordNativeLogError } from '../nativeLog'
import { answerNeed, read, wire, type WireNeed, type WireText } from '../nativeServices'
import { nativeTurns } from '../nativeTurns'
import { isTauri } from '../platform'
import { getRuntimePerformanceBudgets, subscribeRuntimePerformanceProfile } from '../runtimePerformanceProfile'
import { getDatabase, type Database } from '../storage/database.svelte'

type WireOutcome = { returned: WireText, alert: WireText | null } | { threw: WireText }

type TranslationResponse =
    | { done: WireOutcome }
    | { session: number, need: WireNeed }
    | { declined: string }
    | { failed: string }

interface WireSettings {
    translatorType: WireText
    translator: WireText
    inputLanguage: WireText
    aiModel: WireText
    usePlainFetch: boolean
    deeplKey: WireText
    deeplFreeApi: boolean
    deeplxUrl: WireText | null
    deeplxToken: WireText
    experimentalGoogle: boolean
    userAgent: WireText
}

// The session cache follows the runtime performance profile as the TS cache does: a new generation asks the app core
// for a new cache with the profile's budget.
let generation = 0
subscribeRuntimePerformanceProfile(() => { generation++ })

export function cacheState() {
    return { generation, bytes: getRuntimePerformanceBudgets().translationCacheBytes }
}

/** Whether translations may run in the app core. */
export function nativeTranslationRoute(): boolean {
    return isTauri
}

export function webViewTranslator(db: Database): boolean {
    return db.translatorType === 'llm' || db.translatorType === 'bergamot'
}

/**
 * The settings a translation reads, as the text a request shows them as. Speech needs them also when the page translates,
 * and passes `translates: false` when nothing does.
 */
export function wireSettings(db: Database, translates = true): WireSettings {
    const type: unknown = translates ? db.translatorType : ''
    let deeplKey: WireText = ''
    let deeplFreeApi = false
    let deeplxUrl: WireText | null = null
    let deeplxToken: WireText = ''
    if (type === 'deepl') {
        deeplKey = wire(`${db.deeplOptions.key}`)
        deeplFreeApi = !!db.deeplOptions.freeApi
    }
    if (type === 'deeplX') {
        const { url, token } = db.deeplXOptions
        deeplxUrl = url == null ? null : wire(url)
        deeplxToken = token.trim() === '' ? '' : wire(token)
    }
    return {
        translatorType: typeof type === 'string' ? wire(type) : '',
        translator: wire(`${db.translator}`), inputLanguage: wire(`${db.translatorInputLanguage}`), aiModel: wire(`${db.aiModel}`),
        usePlainFetch: !!getDatabase().usePlainFetch, deeplKey, deeplFreeApi, deeplxUrl, deeplxToken,
        experimentalGoogle: !!db.useExperimentalGoogleTranslator, userAgent: wire(navigator.userAgent),
    }
}

/** What the call threw, from its `String(error)`: an error of the named kind, or the thrown string itself. */
export function thrown(message: string): unknown {
    const match = /^([A-Za-z]*Error)(?:: ([\s\S]*))?$/.exec(message)
    const constructor = match ? (globalThis as Record<string, unknown>)[match[1]] : undefined
    if (typeof constructor === 'function' && (constructor === Error || constructor.prototype instanceof Error)) {
        return new (constructor as ErrorConstructor)(match![2] ?? '')
    }
    return message
}

/** A call the app core could not take or finish, which is not asked again. `unlogged` is a reason the app core did not log. */
function failed(text: string, errorMode: 'alert' | 'throw', unlogged?: string): NativeTranslation {
    if (unlogged !== undefined) void recordNativeLogError(unlogged).catch(() => {})
    const message = 'ERR::Translation failed'
    if (errorMode === 'throw') throw new Error(message)
    alertError(message)
    return { value: text, translated: false }
}

/** Translations the app core runs at once, fewer than the sessions it keeps; later calls wait their turn. */
export const NATIVE_TRANSLATIONS_AT_ONCE = 12
const turn = nativeTurns(NATIVE_TRANSLATIONS_AT_ONCE)

/** What the app core returned, and whether it is a translation rather than the text an alert or a failure gave back. */
export interface NativeTranslation {
    value: string
    translated: boolean
}

/**
 * `runTranslator(text, reverse, from, target)` in the app core. Undefined means that the page has this translator.
 * The app core keeps its own session cache of live translations.
 */
export async function nativeRunTranslator(
    text: string, reverse: boolean, from: string, target: string, db: Database, live: boolean, errorMode: 'alert' | 'throw',
): Promise<NativeTranslation | undefined> {
    if (webViewTranslator(db)) return undefined
    const request = {
        settings: wireSettings(db), text: wire(text), reverse, from: wire(`${from}`), target: wire(`${target}`), live,
        throws: errorMode === 'throw', cache: cacheState(),
    }
    const end = await turn()
    let open: number | null = null
    try {
        let response: TranslationResponse
        try {
            response = await invoke<TranslationResponse>('translation_start', { request })
        } catch {
            return failed(text, errorMode, 'translation route: a start was rejected')
        }
        try {
            while ('need' in response) {
                open = response.session
                const reply = await answerNeed(response.need)
                response = await invoke<TranslationResponse>('translation_resume', { session: open, reply })
                open = null
            }
        } catch {
            return failed(text, errorMode, 'translation route: a session stopped in the page')
        }
        if ('declined' in response) return failed(text, errorMode, `translation route: declined (${response.declined})`)
        if ('failed' in response) return failed(text, errorMode)
        const outcome = response.done
        if ('threw' in outcome) throw thrown(read(outcome.threw))
        if (outcome.alert !== null) {
            alertError(read(outcome.alert))
            return { value: read(outcome.returned), translated: false }
        }
        return { value: read(outcome.returned), translated: true }
    } finally {
        if (open === null) end()
        else void invoke('translation_cancel', { session: open }).catch(() => {}).finally(end)
    }
}
