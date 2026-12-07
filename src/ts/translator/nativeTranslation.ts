import { invoke } from '@tauri-apps/api/core'
import { alertError } from '../alert'
import { recordNativeLogError } from '../nativeLog'
import { isTauri } from '../platform'
import { getRuntimePerformanceBudgets, subscribeRuntimePerformanceProfile } from '../runtimePerformanceProfile'
import { getDatabase, type Database } from '../storage/database.svelte'
import { getNativeOllamaGeneration } from '../storage/deviceSettings'

/** A string as the app core takes and returns it: UTF-16 units when it holds an isolated surrogate. */
type WireText = string | { u: number[] }

type WireNeed =
    | {
        kind: 'fetch', url: string, method: string, headers: [string, string][], body: { text: string } | { base64: string } | null,
        maxResponseBytes: number, readBody: 'always' | 'whenOk',
    }
    | { kind: 'selectText', html: WireText, selector: string }

type WireReply =
    | { kind: 'response', status: number, headers: [string, string][], body: string }
    | { kind: 'failed', error: WireText }
    | { kind: 'selectedText', text: WireText | null }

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

const isolatedSurrogate = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/

function wire(value: string): WireText {
    if (!isolatedSurrogate.test(value)) return value
    const u = new Array<number>(value.length)
    for (let index = 0; index < value.length; index++) u[index] = value.charCodeAt(index)
    return { u }
}

function read(value: WireText): string {
    if (typeof value === 'string') return value
    let text = ''
    for (let index = 0; index < value.u.length; index += 8192) text += String.fromCharCode(...value.u.slice(index, index + 8192))
    return text
}

// The session cache follows the runtime performance profile as the TS cache does: a new generation asks the app core
// for a new cache with the profile's budget.
let generation = 0
subscribeRuntimePerformanceProfile(() => { generation++ })

function cacheState() {
    return { generation, bytes: getRuntimePerformanceBudgets().translationCacheBytes }
}

/** Whether translations may run in the app core, which follows the native Send setting of this installation. */
export function nativeTranslationRoute(): boolean {
    return isTauri && getNativeOllamaGeneration()
}

/** The settings a translation reads, or undefined when TS translates with them (an LLM or Bergamot translator, or a value the app core does not take). */
function wireSettings(db: Database): WireSettings | undefined {
    const type: unknown = db.translatorType
    if (typeof type !== 'string' || type === 'llm' || type === 'bergamot') return undefined
    const { translator, translatorInputLanguage, aiModel } = db as { translator: unknown, translatorInputLanguage: unknown, aiModel: unknown }
    if (typeof translator !== 'string' || typeof translatorInputLanguage !== 'string' || typeof aiModel !== 'string') return undefined
    let deeplKey: WireText = ''
    let deeplFreeApi = false
    let deeplxUrl: WireText | null = null
    let deeplxToken: WireText = ''
    if (type === 'deepl') {
        const options = db.deeplOptions as { key?: unknown, freeApi?: unknown } | undefined
        if (typeof options?.key !== 'string') return undefined
        deeplKey = wire(options.key)
        deeplFreeApi = !!options.freeApi
    }
    if (type === 'deeplX') {
        const options = db.deeplXOptions as { url?: unknown, token?: unknown } | undefined
        const url = options?.url
        if ((url !== undefined && url !== null && typeof url !== 'string') || typeof options?.token !== 'string') return undefined
        deeplxUrl = typeof url === 'string' ? wire(url) : null
        deeplxToken = wire(options.token)
    }
    return {
        translatorType: wire(type), translator: wire(translator), inputLanguage: wire(translatorInputLanguage), aiModel: wire(aiModel),
        usePlainFetch: !!getDatabase().usePlainFetch, deeplKey, deeplFreeApi, deeplxUrl, deeplxToken,
        experimentalGoogle: !!db.useExperimentalGoogleTranslator, userAgent: wire(navigator.userAgent),
    }
}

function base64(bytes: Uint8Array): string {
    let binary = ''
    for (let index = 0; index < bytes.length; index += 0x8000) binary += String.fromCharCode(...bytes.subarray(index, index + 0x8000))
    return btoa(binary)
}

function bytes(encoded: string): Uint8Array<ArrayBuffer> {
    const binary = atob(encoded)
    const result = new Uint8Array(binary.length)
    for (let index = 0; index < binary.length; index++) result[index] = binary.charCodeAt(index)
    return result
}

/** The body, or its first `max + 1` bytes when it is longer, which the app core fails as too large. */
async function readBody(response: Response, max: number): Promise<Uint8Array> {
    const reader = response.body?.getReader()
    if (!reader) return new Uint8Array(0)
    const chunks: Uint8Array[] = []
    let length = 0
    for (;;) {
        const { done, value } = await reader.read()
        if (done) break
        chunks.push(value)
        length += value.byteLength
        if (length > max) {
            await reader.cancel().catch(() => {})
            break
        }
    }
    const body = new Uint8Array(Math.min(length, max + 1))
    let offset = 0
    for (const chunk of chunks) {
        if (offset === body.length) break
        const part = chunk.subarray(0, body.length - offset)
        body.set(part, offset)
        offset += part.length
    }
    return body
}

/**
 * Answers a need with the WebView's own `fetch` and `DOMParser`, as `translator.ts` uses them. A refused response whose
 * body the call does not read is cancelled unread, as `translator.ts` cancels it.
 */
async function answerNeed(need: WireNeed): Promise<WireReply> {
    if (need.kind === 'selectText') {
        const value = new DOMParser().parseFromString(read(need.html), 'text/html').querySelector(need.selector)?.textContent?.trim()
        return { kind: 'selectedText', text: value === undefined ? null : wire(value) }
    }
    const body = need.body === null ? undefined : 'text' in need.body ? need.body.text : bytes(need.body.base64)
    try {
        const response = await fetch(need.url, { method: need.method, headers: need.headers, body })
        if (need.readBody === 'whenOk' && !response.ok) {
            await response.body?.cancel().catch(() => {})
            return { kind: 'response', status: response.status, headers: [...response.headers], body: '' }
        }
        const received = await readBody(response, need.maxResponseBytes)
        return { kind: 'response', status: response.status, headers: [...response.headers], body: base64(received) }
    } catch (error) {
        return { kind: 'failed', error: wire(`${error}`) }
    }
}

/** What the call threw, from its `String(error)`: an error of the named kind, or the thrown string itself. */
function thrown(message: string): unknown {
    const match = /^([A-Za-z]*Error)(?:: ([\s\S]*))?$/.exec(message)
    const constructor = match ? (globalThis as Record<string, unknown>)[match[1]] : undefined
    if (typeof constructor === 'function' && (constructor === Error || constructor.prototype instanceof Error)) {
        return new (constructor as ErrorConstructor)(match![2] ?? '')
    }
    return message
}

/** A call that stopped after a request went out, which TS cannot repeat. `unlogged` is a reason the app core did not log. */
function failed(text: string, errorMode: 'alert' | 'throw', unlogged?: string): NativeTranslation {
    if (unlogged !== undefined) void recordNativeLogError(unlogged).catch(() => {})
    const message = 'ERR::Translation failed'
    if (errorMode === 'throw') throw new Error(message)
    alertError(message)
    return { value: text, translated: false }
}

/** Translations the app core runs at once, fewer than the sessions it keeps; later calls wait their turn. */
export const NATIVE_TRANSLATIONS_AT_ONCE = 12
let running = 0
const waiting: (() => void)[] = []

/** Waits for a turn, in the order the calls came, and gives back the function that ends it. */
async function turn(): Promise<() => void> {
    if (running < NATIVE_TRANSLATIONS_AT_ONCE) running++
    else await new Promise<void>(resolve => waiting.push(resolve))
    return () => {
        const next = waiting.shift()
        if (next) next()
        else running--
    }
}

/** What the app core returned, and whether it is a translation rather than the text an alert or a failure gave back. */
export interface NativeTranslation {
    value: string
    translated: boolean
}

/**
 * `runTranslator(text, reverse, from, target)` in the app core. Undefined means nothing was sent, and TS translates.
 * The app core keeps its own session cache of live translations.
 */
export async function nativeRunTranslator(
    text: string, reverse: boolean, from: string, target: string, db: Database, live: boolean, errorMode: 'alert' | 'throw',
): Promise<NativeTranslation | undefined> {
    const settings = wireSettings(db)
    if (!settings || typeof text !== 'string' || typeof from !== 'string' || typeof target !== 'string') return undefined
    const request = { settings, text: wire(text), reverse, from: wire(from), target: wire(target), live, throws: errorMode === 'throw', cache: cacheState() }
    const end = await turn()
    let open: number | null = null
    try {
        let response: TranslationResponse
        try {
            response = await invoke<TranslationResponse>('translation_start', { request })
        } catch {
            // The command answers every outcome; it rejects only when it never ran.
            return undefined
        }
        let answered = false
        try {
            while ('need' in response) {
                open = response.session
                const reply = await answerNeed(response.need)
                answered = true
                response = await invoke<TranslationResponse>('translation_resume', { session: open, reply })
                open = null
            }
        } catch {
            return failed(text, errorMode, 'translation route: a session stopped in the page')
        }
        if ('declined' in response) return answered ? failed(text, errorMode, `translation route: declined after a request (${response.declined})`) : undefined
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
