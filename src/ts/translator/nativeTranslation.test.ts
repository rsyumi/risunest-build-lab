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
// The app build answers this module with its sibling.
const page = vi.hoisted(() => ({ web: false, parts: [] as string[] }))
vi.mock('./webTranslator', async importOriginal => {
    const web = await importOriginal<typeof import('./webTranslator')>()
    const app = await import('./webTranslator.native')
    return { webTranslate: (...args) => (page.web ? web : app).webTranslate(...args) } satisfies typeof web
})
vi.mock('./bergamotTranslator', () => ({
    // The user picks DeepLX while the first part is translated.
    bergamotTranslate: async () => {
        boundary.db.translatorType = 'deeplX'
        return page.parts.shift()
    },
}))
vi.mock('../storage/database.svelte', () => ({
    getDatabase: () => boundary.db as unknown as ReturnType<typeof import('../storage/database.svelte').getDatabase>,
    getCurrentCharacter: () => undefined,
    getCurrentChat: () => undefined,
} satisfies Partial<typeof import('../storage/database.svelte')>))

import { invoke } from '@tauri-apps/api/core'
import { doingChat } from '../process/generationState'
import { getRuntimePerformanceBudgets, setRuntimePerformanceProfile } from '../runtimePerformanceProfile'
import { getDatabase } from '../storage/database.svelte'
// The translator first: imported after `./nativeTranslation`, it takes the real alert module instead of the mock.
import { runTranslator, translate, translateHTML, type TranslateHTMLContext } from './translator'
import { NATIVE_TRANSLATIONS_AT_ONCE } from './nativeTranslation'

type Sent = [command: string, args: Record<string, any>]
let sent: Sent[] = []

/** The app core's commands, answered by `answer`; every command the page sends is kept in `sent`. */
function core(answer: (command: string, args: Record<string, any>) => unknown) {
    vi.mocked(invoke).mockImplementation((async (command: string, args?: Record<string, any>) => {
        sent.push([command, args ?? {}])
        return answer(command, args ?? {})
    }) as typeof invoke)
}

function webFetch(answer: (url: string, init: RequestInit) => Response) {
    const fetch = vi.fn(async (url: URL | string, init: RequestInit = {}) => answer(String(url), init))
    vi.stubGlobal('fetch', fetch)
    return fetch
}

const base64 = (text: string) => Buffer.from(text).toString('base64')
const deeplxNeed = (maxResponseBytes = 1024, readBody = 'always') => ({
    kind: 'fetch', url: 'http://127.0.0.1:1188/translate', method: 'POST', headers: [['Content-Type', 'application/json']],
    body: { text: '{"text":"Hello","target_lang":"KO","source_lang":"EN"}' }, maxResponseBytes, readBody,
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
    page.web = false
    boundary.alerts.length = 0
    boundary.db = {
        characters: [], presetRegex: [], translator: 'ko', translatorInputLanguage: 'en', aiModel: 'gpt', translatorType: 'deeplX',
        deeplOptions: { freeApi: false, key: '' }, deeplXOptions: { url: 'http://127.0.0.1:1188', token: '' },
        noWaitForTranslate: true, useExperimentalGoogleTranslator: false, usePlainFetch: false,
    }
    boundary.tauri = true
    vi.mocked(invoke).mockReset()
})

afterEach(() => {
    doingChat.set(false)
    vi.unstubAllGlobals()
})

// The TS session cache and the limit on calls at once are module state, so every test translates its own texts.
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

    it('sends every settings string as the app core takes it', async () => {
        core(() => ({ done: { returned: 'x', alert: null } }))
        boundary.db = { ...boundary.db, translator: 'k\udc00', deeplXOptions: { url: 'http://127.0.0.1:1188', token: '\ud800t' } }
        await runTranslator('Hello', false, 'k\udc00', 'en')
        expect(commands('translation_start')[0].request).toMatchObject({
            settings: { translatorType: 'deeplX', translator: { u: [0x6b, 0xdc00] }, deeplxToken: { u: [0xd800, 0x74] }, inputLanguage: 'en' },
            from: { u: [0x6b, 0xdc00] },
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

    it('cancels a refused body the call does not read, and hands back an empty one', async () => {
        core(command => command === 'translation_start' ? { session: 2, need: deeplxNeed(1024, 'whenOk') } : { done: { returned: 'x', alert: null } })
        const release = vi.fn()
        webFetch(() => new Response(new ReadableStream({
            start(controller) { controller.enqueue(new TextEncoder().encode('refused')) },
            cancel: release,
        }), { status: 429 }))
        await runTranslator('Hello', false, 'ko', 'en')
        webFetch(() => new Response(null, { status: 204 }))
        await runTranslator('Hello', false, 'ko', 'en')
        expect(commands('translation_resume').map(({ reply }) => [reply.status, reply.body])).toEqual([[429, ''], [204, '']])
        expect(release).toHaveBeenCalledOnce()
    })

    it('hands back what fetch threw', async () => {
        core(command => command === 'translation_start' ? { session: 1, need: deeplxNeed() } : { done: { returned: 'x', alert: null } })
        webFetch(() => { throw new TypeError('Failed to fetch') })
        await runTranslator('Hello', false, 'ko', 'en')
        expect(commands('translation_resume')).toEqual([{ session: 1, reply: { kind: 'failed', error: 'TypeError: Failed to fetch' } }])
    })

    it('reports a start the app core declines or never answers without asking the service from the page', async () => {
        const fetch = webFetch(() => new Response('{"data":"TS"}'))
        core(() => ({ declined: 'services-budget' }))
        await expect(runTranslator('declined text', false, 'ko', 'en')).resolves.toBe('declined text')
        await expect(runTranslator('declined text', false, 'ko', 'en', undefined, undefined, 'throw')).rejects.toThrow(new Error('ERR::Translation failed'))
        expect(boundary.alerts).toEqual(['ERR::Translation failed'])
        core(() => { throw 'command translation_start not found' })
        await expect(runTranslator('unanswered text', false, 'ko', 'en')).resolves.toBe('unanswered text')
        expect(boundary.alerts).toEqual(['ERR::Translation failed', 'ERR::Translation failed'])
        expect(commands('translation_start')).toHaveLength(3)
        expect(fetch).not.toHaveBeenCalled()
    })

    it('reads settings of another type as TS does', async () => {
        core(() => ({ done: { returned: 'x', alert: null } }))
        boundary.db = { ...boundary.db, translatorType: 5, translator: 7, translatorInputLanguage: null, deeplXOptions: undefined }
        await runTranslator('Hello', false, 'ko', 'en')
        expect(commands('translation_start')[0].request.settings).toMatchObject({ translatorType: '', translator: '7', inputLanguage: 'null' })
        // TS throws on these too.
        for (const deeplXOptions of [undefined, { url: 'http://127.0.0.1:1188', token: 7 }]) {
            Object.assign(boundary.db, { translatorType: 'deeplX', deeplXOptions })
            await expect(runTranslator('Hello', false, 'ko', 'en')).rejects.toThrow(TypeError)
        }
        expect(commands('translation_start')).toHaveLength(1)
    })

    it('goes on in the app core when the translator changes between two parts of a text', async () => {
        boundary.db.translatorType = 'bergamot'
        const fetch = webFetch(() => new Response('{"data":"TS"}'))
        const answers = [{ done: { returned: 'second', alert: null } }, { done: { threw: 'Error: ERR::DeepLX API Error429' } }]
        core(command => command === 'translation_start' ? answers.shift() : undefined)
        page.parts = ['first', 'first']
        await expect(runTranslator('one\n\ntwo', true, 'en', 'ja')).resolves.toBe('first\n\nsecond')
        expect(commands('translation_start')[0].request).toMatchObject({ text: 'two', reverse: true, from: 'en', target: 'ja', live: false })
        boundary.db.translatorType = 'bergamot'
        await expect(runTranslator('three\n\nfour', true, 'en', 'ja')).resolves.toBe('three\n\nfour')
        expect(boundary.alerts).toEqual(['ERR::DeepLX API Error429'])
        expect(fetch).not.toHaveBeenCalled()
    })

    it('translates in the page in the web build', async () => {
        page.web = true
        const fetch = webFetch(url => new Response(JSON.stringify({ data: `TS ${new URL(url).pathname}` })))
        boundary.tauri = false
        await expect(translate('web text', false)).resolves.toBe('TS /translate')
        expect(sent).toEqual([])
        expect(fetch).toHaveBeenCalledTimes(1)
    })

    it('shows the alert and throws the error TS shows and throws', async () => {
        webFetch(() => { throw new TypeError('Failed to fetch') })
        page.web = true
        boundary.tauri = false
        await expect(runTranslator('Hello', false, 'ko', 'en')).resolves.toBe('Hello')
        const typescript = { alerts: [...boundary.alerts], thrown: String(await runTranslator('Hello', false, 'ko', 'en', undefined, undefined, 'throw').catch(error => error)) }
        expect(typescript).toEqual({ alerts: ['ERR::DeepLX API ErrorTypeError: Failed to fetch'], thrown: 'Error: ERR::DeepLX API ErrorTypeError: Failed to fetch' })

        boundary.alerts.length = 0
        page.web = false
        boundary.tauri = true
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
        // A name that is no error class stays the string the call threw.
        core(() => ({ done: { threw: 'AbortError: x' } }))
        await expect(runTranslator('Hello', false, 'ko', 'en')).rejects.toBe('AbortError: x')
    })

    it('reports a translation that stopped after its request went out, and cancels the session it cannot resume', async () => {
        webFetch(() => new Response('{}'))
        core(command => command === 'translation_start' ? { session: 3, need: deeplxNeed() } : { failed: 'services-budget' })
        await expect(runTranslator('Hello', false, 'ko', 'en')).resolves.toBe('Hello')
        await expect(runTranslator('Hello', false, 'ko', 'en', undefined, undefined, 'throw')).rejects.toThrow(new Error('ERR::Translation failed'))
        expect(boundary.alerts).toEqual(['ERR::Translation failed'])
        // The app core logged its own failure.
        expect(commands('native_log_error')).toEqual([])
        expect(commands('translation_cancel')).toEqual([])

        core(command => {
            if (command === 'translation_resume') throw 'the page is closing'
            return command === 'translation_start' ? { session: 4, need: deeplxNeed() } : undefined
        })
        await expect(runTranslator('Hello', false, 'ko', 'en')).resolves.toBe('Hello')
        expect(commands('translation_cancel')).toEqual([{ session: 4 }])
        expect(boundary.alerts.at(-1)).toBe('ERR::Translation failed')
        expect(commands('native_log_error')).toEqual([{ message: 'translation route: a session stopped in the page' }])
    })
})

describe('the session cache', () => {
    it('keeps what the app core translated where TS reads it, in both directions and with the route turned off', async () => {
        const fetch = webFetch(() => new Response('{"data":"공유"}'))
        core(command => command === 'translation_start' ? { session: 5, need: deeplxNeed() } : { done: { returned: '공유', alert: null } })
        await expect(Promise.all([translate('cached text', false), translate('cached text', false)])).resolves.toEqual(['공유', '공유'])
        expect(sent.map(([command]) => command)).toEqual(['translation_start', 'translation_resume'])
        expect(commands('translation_start')[0].request).toMatchObject({ text: 'cached text', from: 'ko', target: 'en', live: true })

        sent = []
        await expect(translate('cached text', false)).resolves.toBe('공유')
        await expect(translate('공유', true)).resolves.toBe('cached text')
        // A live row keeps it while a reply is generated.
        doingChat.set(true)
        await expect(translateHTML('<p>cached text</p>', false, '', 0, false, liveRowContext())).resolves.toBe('<p>공유</p>')
        expect(sent).toEqual([])

        doingChat.set(false)
        boundary.tauri = false
        await expect(translate('cached text', false)).resolves.toBe('공유')
        await expect(translateHTML('<p>cached text</p>', false, '', 0, false, liveRowContext())).resolves.toBe('<p>공유</p>')
        expect(sent).toEqual([])
        expect(fetch).toHaveBeenCalledOnce()
    })

    it('translates a live row in the app core once', async () => {
        webFetch(() => new Response('{"data":"행"}'))
        core(command => command === 'translation_start' ? { session: 6, need: deeplxNeed() } : { done: { returned: '행', alert: null } })
        await expect(translateHTML('<p>row text</p>', false, '', 0, false, liveRowContext())).resolves.toBe('<p>행</p>')
        expect(sent.map(([command]) => command)).toEqual(['translation_start', 'translation_resume'])
        sent = []
        await expect(translateHTML('<p>row text</p>', false, '', 0, false, liveRowContext())).resolves.toBe('<p>행</p>')
        expect(sent).toEqual([])
    })

    it('sends again after a call that showed an alert', async () => {
        core(() => ({ done: { returned: 'alerted text', alert: 'ERR::DeepLX API Error429' } }))
        await expect(translate('alerted text', false)).resolves.toBe('alerted text')
        await expect(translate('alerted text', false)).resolves.toBe('alerted text')
        expect(commands('translation_start')).toHaveLength(2)
        expect(boundary.alerts).toEqual(['ERR::DeepLX API Error429', 'ERR::DeepLX API Error429'])
    })

    it('asks the app core for a new cache with the budget of a new performance profile', async () => {
        core(() => ({ done: { returned: 'x', alert: null } }))
        const normal = getRuntimePerformanceBudgets().translationCacheBytes
        await translate('profile first', false)
        setRuntimePerformanceProfile('low-spec')
        const lowSpec = getRuntimePerformanceBudgets().translationCacheBytes
        try {
            await translate('profile second', false)
        } finally {
            setRuntimePerformanceProfile('normal')
        }
        const [before, after] = commands('translation_start').map(({ request }) => request.cache)
        expect([before.bytes, after]).toEqual([normal, { generation: before.generation + 1, bytes: lowSpec }])
        expect(lowSpec).toBeLessThan(normal)
    })
})

// Last, so a call it leaves waiting under a break holds no turn another test needs.
describe('the limit on calls at once', () => {
    it('runs more calls than its limit in the app core, in the order they came', async () => {
        const total = NATIVE_TRANSLATIONS_AT_ONCE + 3
        const answers: (() => void)[] = []
        vi.stubGlobal('fetch', vi.fn(() => new Promise<Response>(resolve => { answers.push(() => resolve(new Response('{"data":"TS"}'))) })))
        core((command, args) => command === 'translation_start'
            ? { session: Number(args.request.text.split(' ')[1]), need: deeplxNeed() }
            : { done: { returned: `native ${args.session}`, alert: null } })
        const calls = Array.from({ length: total }, (_, index) => runTranslator(`queued ${index}`, false, 'ko', 'en'))
        await vi.waitFor(() => expect(answers).toHaveLength(NATIVE_TRANSLATIONS_AT_ONCE))
        expect(commands('translation_start')).toHaveLength(NATIVE_TRANSLATIONS_AT_ONCE)
        for (let index = 0; index < total; index++) {
            await vi.waitFor(() => expect(answers.length).toBeGreaterThan(index))
            answers[index]()
        }
        await expect(Promise.all(calls)).resolves.toEqual(Array.from({ length: total }, (_, index) => `native ${index}`))
        expect(commands('translation_start').map(({ request }) => request.text)).toEqual(Array.from({ length: total }, (_, index) => `queued ${index}`))
    })
})
