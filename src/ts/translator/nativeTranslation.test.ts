import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const boundary = vi.hoisted(() => ({ tauri: true, alerts: [] as unknown[], db: {} as Record<string, unknown> }))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() => (
    boundary.tauri ? { runtime: 'tauri', os: 'windows' } : { runtime: 'web', os: 'windows' }
)))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), ...(await import('../globalApi.testSupport')).tauriCoreModule(),
}))
vi.mock('@tauri-apps/plugin-http', async () => (await import('../globalApi.testSupport')).tauriHttpModule())
vi.mock('@tauri-apps/api/webviewWindow', async () => (await import('../globalApi.testSupport')).webviewWindowModule())
vi.mock('../alert', async importOriginal => ({
    ...await importOriginal<typeof import('../alert')>(), alertError: (message: string | Error) => { boundary.alerts.push(message) },
}))
vi.mock('localforage', async () => (await import('../plugins/localforage.testSupport')).localforageModule(new Map()))
vi.mock('../storage/database.svelte', () => ({
    getDatabase: () => boundary.db as unknown as ReturnType<typeof import('../storage/database.svelte').getDatabase>,
    getCurrentCharacter: () => undefined,
    getCurrentChat: () => undefined,
} satisfies Partial<typeof import('../storage/database.svelte')>))

import { invoke } from '@tauri-apps/api/core'
import { doingChat } from '../process/generationState'
import { getRuntimePerformanceBudgets, setRuntimePerformanceProfile } from '../runtimePerformanceProfile'
import { getDatabase } from '../storage/database.svelte'
import { loadDeviceSettings } from '../storage/deviceSettings'
import { runTranslator, translate, translateHTML, type TranslateHTMLContext } from './translator'

type Sent = [command: string, args: Record<string, any>]
let sent: Sent[] = []

/** The app core's commands, answered by `answer`; every command the page sends is kept in `sent`. */
function core(answer: (command: string, args: Record<string, any>) => unknown) {
    vi.mocked(invoke).mockImplementation((async (command: string, args?: Record<string, any>) => {
        sent.push([command, args ?? {}])
        return answer(command, args ?? {})
    }) as typeof invoke)
}

/** The native Send setting of this installation, which the route follows. */
function nativeSetting(enabled: boolean) {
    const markers = new Map([['risuNestNativeOllamaGeneration', String(enabled)]])
    loadDeviceSettings({ getItem: key => markers.get(key) ?? null, setItem: (key, value) => { markers.set(key, value) },
        removeItem: key => { markers.delete(key) }, flush: async () => {} })
}

function webFetch(answer: (url: string, init: RequestInit) => Response) {
    const fetch = vi.fn(async (url: URL | string, init: RequestInit = {}) => answer(String(url), init))
    vi.stubGlobal('fetch', fetch)
    return fetch
}

const base64 = (text: string) => Buffer.from(text).toString('base64')
const deeplxNeed = (maxResponseBytes = 1024) => ({
    kind: 'fetch', url: 'http://127.0.0.1:1188/translate', method: 'POST', headers: [['Content-Type', 'application/json']],
    body: { text: '{"text":"Hello","target_lang":"KO","source_lang":"EN"}' }, maxResponseBytes,
})
const commands = (name: string) => sent.filter(([command]) => command === name).map(([, args]) => args)

function liveRowContext(): TranslateHTMLContext {
    return {
        scriptContext: {
            presetRegex: [], moduleRegexScripts: [], moduleAssets: [], dynamicAssets: false, dynamicAssetsEditDisplay: false,
            parserContext: { database: getDatabase(), character: { type: 'simple', customscript: [], chaId: 'live' } },
        },
        liveProjection: true,
    } as unknown as TranslateHTMLContext
}

beforeEach(() => {
    sent = []
    boundary.tauri = true
    boundary.alerts.length = 0
    boundary.db = {
        characters: [], presetRegex: [], translator: 'ko', translatorInputLanguage: 'en', aiModel: 'gpt', translatorType: 'deeplX',
        deeplOptions: { freeApi: false, key: '' }, deeplXOptions: { url: 'http://127.0.0.1:1188', token: '' },
        noWaitForTranslate: true, useExperimentalGoogleTranslator: false, usePlainFetch: false,
    }
    nativeSetting(true)
    vi.mocked(invoke).mockReset()
})

afterEach(() => {
    doingChat.set(false)
    vi.unstubAllGlobals()
})

describe('translations in the app core', () => {
    it('returns the app core result and answers its needs with the WebView fetch and DOM parser', async () => {
        const page = { kind: 'selectText', html: '<div class="result-container">  page text \n</div>', selector: '.result-container' }
        core((command, args) => command === 'translation_start' ? { session: 7, need: deeplxNeed() }
            : args.reply.kind === 'response' ? { session: 7, need: page } : { done: { returned: '안녕', alert: null } })
        const fetch = webFetch(() => new Response('{"data":"안녕"}', { status: 202, headers: { 'X-Synthetic': 'yes' } }))

        await expect(runTranslator('Hello\ud800', false, 'ko', 'en')).resolves.toBe('안녕')
        // The keys `the_wire_matches_the_route` reads in Rust.
        expect(commands('translation_start')).toEqual([{ request: {
            settings: {
                translatorType: 'deeplX', translator: 'ko', inputLanguage: 'en', aiModel: 'gpt', usePlainFetch: false, deeplKey: '', deeplFreeApi: false,
                deeplxUrl: 'http://127.0.0.1:1188', deeplxToken: '', experimentalGoogle: false, userAgent: navigator.userAgent,
            },
            text: { u: [...'Hello'].map(unit => unit.charCodeAt(0)).concat(0xd800) }, reverse: false, from: 'ko', target: 'en', live: true, throws: false,
            cache: { generation: expect.any(Number), bytes: getRuntimePerformanceBudgets().translationCacheBytes },
        } }])
        expect(fetch.mock.calls).toEqual([['http://127.0.0.1:1188/translate',
            { method: 'POST', headers: [['Content-Type', 'application/json']], body: '{"text":"Hello","target_lang":"KO","source_lang":"EN"}' }]])
        const [response, selected] = commands('translation_resume')
        expect(response).toEqual({ session: 7, reply: { kind: 'response', status: 202, headers: expect.any(Array), body: base64('{"data":"안녕"}') } })
        expect(response.reply.headers.map(([name, value]: [string, string]) => [name.toLowerCase(), value])).toContainEqual(['x-synthetic', 'yes'])
        expect(selected).toEqual({ session: 7, reply: { kind: 'selectedText', text: 'page text' } })
        expect(boundary.alerts).toEqual([])
    })

    it('sends the DeepL key and API choice, and the plain fetch setting of the current database', async () => {
        core(() => ({ done: { returned: 'x', alert: null } }))
        boundary.db = { ...boundary.db, translatorType: 'deepl', deeplOptions: { key: 'synthetic-key', freeApi: 1 }, deeplXOptions: undefined, usePlainFetch: 'yes' }
        await runTranslator('Hello', true, 'ko', 'en', undefined, liveRowContext())
        expect(commands('translation_start')[0].request).toMatchObject({
            settings: { translatorType: 'deepl', deeplKey: 'synthetic-key', deeplFreeApi: true, deeplxUrl: null, deeplxToken: '', usePlainFetch: true },
            reverse: true, live: true,
        })
    })

    it('reads and hands back the response body only to one byte past what the need accepts', async () => {
        core(command => command === 'translation_start' ? { session: 1, need: deeplxNeed(4) } : { done: { returned: 'x', alert: null } })
        const release = vi.fn()
        let chunks = 0
        webFetch(() => new Response(new ReadableStream({
            pull(controller) { if (++chunks > 3) controller.close(); else controller.enqueue(new TextEncoder().encode('abcd')) },
            cancel: release,
        })))
        await runTranslator('Hello', false, 'ko', 'en')
        expect(commands('translation_resume').map(({ reply }) => Buffer.from(reply.body, 'base64').toString())).toEqual(['abcda'])
        expect(release).toHaveBeenCalledOnce()
    })

    it('hands back what fetch threw', async () => {
        core(command => command === 'translation_start' ? { session: 1, need: deeplxNeed() } : { done: { returned: 'x', alert: null } })
        webFetch(() => { throw new TypeError('Failed to fetch') })
        await runTranslator('Hello', false, 'ko', 'en')
        expect(commands('translation_resume')).toEqual([{ session: 1, reply: { kind: 'failed', error: 'TypeError: Failed to fetch' } }])
    })

    it('leaves the translation to TS when the app core declines it before any request, in web builds, and with the setting off', async () => {
        const fetch = webFetch(url => new Response(JSON.stringify({ data: `TS ${new URL(url).pathname}` })))
        core(() => ({ declined: 'translation-url-form' }))
        await expect(runTranslator('declined text', false, 'ko', 'en')).resolves.toBe('TS /translate')
        expect(sent.map(([command]) => command)).toEqual(['translation_start'])
        core(() => { throw 'command translation_start not found' })
        await expect(runTranslator('unanswered text', false, 'ko', 'en')).resolves.toBe('TS /translate')

        sent = []
        nativeSetting(false)
        await expect(translate('setting off text', false)).resolves.toBe('TS /translate')
        nativeSetting(true)
        boundary.tauri = false
        await expect(translate('web text', false)).resolves.toBe('TS /translate')
        boundary.tauri = true
        // A setting the app core does not take stays with TS, which throws on it here.
        boundary.db.deeplXOptions = { url: 'http://127.0.0.1:1188', token: 7 }
        await expect(runTranslator('odd token text', false, 'ko', 'en')).rejects.toThrow(TypeError)
        expect(sent).toEqual([])
        expect(fetch).toHaveBeenCalledTimes(4)
    })

    it('shows the alert and throws the error TS shows and throws', async () => {
        webFetch(() => { throw new TypeError('Failed to fetch') })
        nativeSetting(false)
        await expect(runTranslator('Hello', false, 'ko', 'en')).resolves.toBe('Hello')
        const typescript = { alerts: [...boundary.alerts], thrown: String(await runTranslator('Hello', false, 'ko', 'en', undefined, undefined, 'throw').catch(error => error)) }
        expect(typescript).toEqual({ alerts: ['ERR::DeepLX API ErrorTypeError: Failed to fetch'], thrown: 'Error: ERR::DeepLX API ErrorTypeError: Failed to fetch' })

        boundary.alerts.length = 0
        nativeSetting(true)
        core((_command, args) => args.request.throws ? { done: { threw: typescript.thrown } } : { done: { returned: 'Hello', alert: typescript.alerts[0] } })
        await expect(runTranslator('Hello', false, 'ko', 'en')).resolves.toBe('Hello')
        const thrown = await runTranslator('Hello', false, 'ko', 'en', undefined, undefined, 'throw').catch(error => error)
        expect({ alerts: boundary.alerts, thrown: String(thrown) }).toEqual(typescript)
        expect(thrown).toBeInstanceOf(Error)

        // The native HTTP client fails with a string, as the HTTP plugin does.
        core(() => ({ done: { threw: 'error sending request for url (http://127.0.0.1:9/)' } }))
        await expect(runTranslator('Hello', false, 'ko', 'en')).rejects.toBe('error sending request for url (http://127.0.0.1:9/)')
        core(() => ({ done: { threw: 'SyntaxError: Unexpected end of JSON input' } }))
        await expect(runTranslator('Hello', false, 'ko', 'en')).rejects.toEqual(new SyntaxError('Unexpected end of JSON input'))
    })

    it('reports a translation that stopped after its request went out, and cancels the session it cannot resume', async () => {
        webFetch(() => new Response('{}'))
        core(command => command === 'translation_start' ? { session: 3, need: deeplxNeed() } : { failed: 'services-budget' })
        await expect(runTranslator('Hello', false, 'ko', 'en')).resolves.toBe('Hello')
        await expect(runTranslator('Hello', false, 'ko', 'en', undefined, undefined, 'throw')).rejects.toThrow('ERR::Translation failed (services-budget)')
        expect(boundary.alerts).toEqual(['ERR::Translation failed (services-budget)'])
        expect(commands('translation_cancel')).toEqual([])

        core(command => {
            if (command === 'translation_resume') throw 'the page is closing'
            return command === 'translation_start' ? { session: 4, need: deeplxNeed() } : undefined
        })
        await expect(runTranslator('Hello', false, 'ko', 'en')).resolves.toBe('Hello')
        expect(commands('translation_cancel')).toEqual([{ session: 4 }])
        expect(boundary.alerts.at(-1)).toBe('ERR::Translation failed (the page is closing)')
    })
})

describe('the session cache in the app core', () => {
    it('sends one request for overlapping translations and reads the app core cache before sending', async () => {
        const cached = new Map<string, string>()
        core(async (command, args) => {
            if (command === 'translation_cached') return cached.get(args.request.text) ?? null
            await new Promise(resolve => setTimeout(resolve, 1))
            cached.set(args.request.text, '공유')
            return { done: { returned: '공유', alert: null } }
        })
        await expect(Promise.all([translate('shared text', false), translate('shared text', false)])).resolves.toEqual(['공유', '공유'])
        await expect(translate('shared text', false)).resolves.toBe('공유')
        expect(sent.map(([command]) => command)).toEqual(['translation_cached', 'translation_start', 'translation_cached'])
        expect(commands('translation_start')[0].request).toMatchObject({ from: 'ko', target: 'en', live: true })
        expect(commands('translation_cached')[0]).toEqual({ request: {
            settings: commands('translation_start')[0].request.settings, text: 'shared text', reverse: false, cache: commands('translation_start')[0].request.cache,
        } })
    })

    it('keeps a live row translated from the app core cache while a reply is generated', async () => {
        core((_command, args) => args.request.text === 'earlier reply' ? '이전 답변' : null)
        doingChat.set(true)
        await expect(translateHTML('<p>earlier reply</p>', false, '', 0, false, liveRowContext())).resolves.toBe('<p>이전 답변</p>')
        await expect(translateHTML('<p>earlier reply</p><p>newer reply</p>', false, '', 0, false, liveRowContext()))
            .resolves.toBe('<p>earlier reply</p><p>newer reply</p>')
        expect(new Set(sent.map(([command]) => command))).toEqual(new Set(['translation_cached']))
    })

    it('asks for a new cache with the budget of a new performance profile', async () => {
        core(() => null)
        doingChat.set(true)
        const normal = getRuntimePerformanceBudgets().translationCacheBytes
        await translateHTML('<p>first</p>', false, '', 0, false, liveRowContext())
        setRuntimePerformanceProfile('low-spec')
        const lowSpec = getRuntimePerformanceBudgets().translationCacheBytes
        try {
            await translateHTML('<p>second</p>', false, '', 0, false, liveRowContext())
        } finally {
            setRuntimePerformanceProfile('normal')
        }
        const [before, after] = commands('translation_cached').map(({ request }) => request.cache)
        expect([before.bytes, after]).toEqual([normal, { generation: before.generation + 1, bytes: lowSpec }])
        expect(lowSpec).toBeLessThan(normal)
    })
})
