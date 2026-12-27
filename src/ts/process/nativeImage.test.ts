import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from 'vitest'

vi.mock('@tauri-apps/plugin-fs', async () => (await import('../storage/tauriFs.testSupport')).pluginFsModule({
    readFile: vi.fn<typeof import('@tauri-apps/plugin-fs').readFile>(),
}))
const runtime = vi.hoisted(() => ({ tauri: false }))
const pipeline = vi.hoisted(() => vi.fn())
vi.mock('@huggingface/transformers', () => ({ env: {}, pipeline }))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() => (
    runtime.tauri ? { runtime: 'tauri', os: 'windows' } : { runtime: 'web', os: 'windows' }
)))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), ...(await import('../globalApi.testSupport')).tauriCoreModule(),
}))
// Startup store effects normally run after a database has loaded.
vi.mock('../parser/parser.svelte', async () => (await import('../parser/parser.testSupport')).parserStubModule())

// The app build answers these modules with their siblings. The first is part of an import cycle, so it loads on a call.
vi.mock('./stableDiff', () => ({
    generateAIImage: async (...args) => (await import('./stableDiff.native')).generateAIImage(...args),
}) satisfies Partial<typeof import('./stableDiff')>)
vi.mock('./wavespeedModels', () => import('./wavespeedModels.native'))

import { invoke } from '@tauri-apps/api/core'
import { mount, tick, unmount } from 'svelte'
import { get } from 'svelte/store'
import { alertStore, CharEmotion, selectedCharID } from '../stores.svelte'
import { getDatabase, setDatabaseLite, type character, type Database } from '../storage/database.svelte'
import { loadWavespeedModels } from './wavespeedModels'
import { generateAIImage } from './stableDiff.native'
import { startNativeInteractionHost, startNativePluginHost } from './nativePluginHost'
import { configureActiveBlobStore, getBlobStore } from '../storage/platformBlobStore'
import { createStorageMutationGate } from '../storage/storageMutationGate'
import { getPersistentDataRuntime } from '../storage/persistentDataRuntime.svelte'
import { deferred } from '../storage/saveCoordinator.testSupport'
import { language } from 'src/lang'
import OtherBotSettings from 'src/lib/Setting/Pages/OtherBotSettings.svelte'

const char = { chaId: 'synthetic', image: 'assets/synthetic.png' } as character
const image = 'data:image/png;base64,AP8='
const done = { outcome: { returned: image }, alerts: [], emotion: null }
const need = {
    kind: 'fetch', url: 'https://image.example.invalid/generate', method: 'POST',
    headers: [['content-type', 'multipart/form-data; boundary=synthetic']],
    body: { base64: 'AP8=' }, maxResponseBytes: 1024, readBody: 'always',
}

function core(answer: (command: string, args: Record<string, any>) => unknown) {
    vi.mocked(invoke).mockImplementation((async (command: string, args?: Record<string, any>) =>
        command === 'native_asset_bytes_probe' ? false : answer(command, args ?? {})) as typeof invoke)
}

beforeEach(() => {
    runtime.tauri = true
    vi.stubGlobal('__TAURI_INTERNALS__', { transformCallback: () => 1 })
    setDatabaseLite({ sdProvider: 'stability', stabilityModel: 'core', stabilityKey: 'synthetic' } as Database)
    vi.spyOn(console, 'error').mockImplementation(() => {})
    vi.stubGlobal('fetch', async () => new Response('fallback'))
})

afterEach(() => {
    runtime.tauri = false
    alertStore.set({ type: 'none', msg: '' })
    CharEmotion.set({})
    localStorage.removeItem('fallbackRisuToken')
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
})

describe('WaveSpeed model refresh', () => {
    const edit = { model_id: 'a/edit', name: 'Zoom', base_price: '0.10', type: 'image-to-image', supportsImageInput: true, supportsLoras: true }
    const draw = { model_id: 'z/draw', name: 'Draw', base_price: 0, type: 'text-to-image', supportsImageInput: false, supportsLoras: false }

    function button(label: string) {
        return [...document.querySelectorAll('button')].find(node => node.textContent.trim() === label)!
    }

    function option(id: string) {
        return document.querySelector<HTMLOptionElement>(`option[value="${id}"]`)
    }

    async function enter(previous: string, value: string) {
        const input = [...document.querySelectorAll('input')].find(field => field.value === previous)!
        input.value = value
        input.dispatchEvent(new Event('input', { bubbles: true }))
        await tick()
    }

    const saved = [1, 2, 3, 4].map(i => ({ path: `owner/lora-${i}`, scale: i / 10 }))

    async function openSettings(model = '') {
        const db = getDatabase()
        db.supaModelType = 'none'
        db.sdProvider = 'wavespeed'
        db.wavespeedImage = {
            key: 'synthetic-key', model,
            loras: structuredClone(saved),
            reference_mode: 'character', reference_image: char.image, reference_base64image: 'AP8=',
        }
        const settings = mount(OtherBotSettings, { target: document.body })
        onTestFinished(() => unmount(settings))
        await tick()
        return db.wavespeedImage
    }

    it('preserves saved WaveSpeed inputs until selecting a model without support', async () => {
        core(() => ({ done: { models: [{ ...edit, base_price: null }, draw] } }))
        const config = await openSettings(edit.model_id)
        expect(config.loras).toEqual(saved)

        button(language.imageGeneration).click()
        await tick()
        button('Refresh Models').click()
        await vi.waitFor(() => expect(option(draw.model_id)).not.toBeNull())
        alertStore.set({ type: 'none', msg: '' })
        expect(option(draw.model_id).textContent).toContain(`${language.modelSettings.price}: 0`)
        expect(option(edit.model_id).textContent).not.toContain('price:')
        await enter(saved[0].path, 'owner/updated')
        const edited = [{ ...saved[0], path: 'owner/updated' }, ...saved.slice(1)]
        expect(config.loras).toEqual(edited)

        const selector = option(edit.model_id).closest('select')!
        // Happy DOM implements :checked for inputs only. Svelte queries it on select elements.
        const querySelector = selector.querySelector.bind(selector)
        vi.spyOn(selector, 'querySelector').mockImplementation(query => query === ':checked'
            ? [...selector.options].find(option => option.selected) ?? null
            : querySelector(query))
        for (const model of ['', edit.model_id, draw.model_id]) {
            selector.value = model
            selector.dispatchEvent(new Event('change', { bubbles: true }))
            await tick()
            expect(config.model).toBe(model)
            if (model !== draw.model_id) {
                expect(config).toMatchObject({
                    loras: edited, reference_mode: 'character', reference_image: char.image, reference_base64image: 'AP8=',
                })
            }
        }
        expect(config.loras).toBeUndefined()
        expect(config.reference_mode).toBe('')
        expect(config.reference_image).toBeUndefined()
        expect(config.reference_base64image).toBeUndefined()
    })

    it('allows a new WaveSpeed key to refresh without a stale list or alert', async () => {
        const started = deferred<void>()
        const pending = deferred<unknown>()
        core((command, args) => {
            if (command !== 'native_image_start') return
            if (args.request.wavespeedModels === 'synthetic-key') {
                started.resolve()
                return pending.promise
            }
            return { done: { models: [draw] } }
        })
        await openSettings()
        button(language.imageGeneration).click()
        await tick()
        const refresh = button('Refresh Models')
        refresh.click()
        await started.promise
        expect(refresh.disabled).toBe(true)
        await enter('synthetic-key', 'second-key')
        expect(refresh.disabled).toBe(false)
        refresh.click()
        await vi.waitFor(() => expect(option(draw.model_id)).not.toBeNull())
        expect(get(alertStore).type).toBe('normal')
        alertStore.set({ type: 'none', msg: '' })

        pending.resolve({ done: { models: [edit] } })
        await new Promise<void>(resolve => setImmediate(resolve))
        expect(get(alertStore).type).toBe('none')
        expect(option(edit.model_id)).toBeNull()
        expect(option(draw.model_id)).not.toBeNull()
        await enter('second-key', 'third-key')
        expect(option(draw.model_id)).toBeNull()
    })

    it('sends only the WaveSpeed key and sorts the projected models', async () => {
        let request: unknown
        core((command, args) => {
            if (command === 'native_image_start') request = args.request
            return { done: { models: [edit, draw] } }
        })
        const result = await loadWavespeedModels('synthetic-key', new AbortController().signal)
        expect(request).toEqual({ wavespeedModels: 'synthetic-key' })
        expect(result).toEqual({ models: [draw, edit] })
    })

    it('projects the models in the web build', async () => {
        runtime.tauri = false
        getDatabase().usePlainFetch = true
        let sent: Request
        vi.stubGlobal('fetch', async (url: URL, init: RequestInit) => {
            sent = new Request(url, init)
            return Response.json({ code: 200, data: [
                { model_id: edit.model_id, name: edit.name, base_price: edit.base_price, type: edit.type,
                    api_schema: { api_schemas: [{}, { request_schema: { properties: { loras: null } } }] } },
                { type: 'text-to-video' },
                { model_id: draw.model_id, name: draw.name, base_price: draw.base_price, type: draw.type },
            ] })
        })
        const web = await vi.importActual<typeof import('./wavespeedModels')>('./wavespeedModels')
        const result = await web.loadWavespeedModels('synthetic-key', new AbortController().signal)
        expect(result).toEqual({ models: [draw, edit] })
        expect(sent.url).toBe('https://api.wavespeed.ai/api/v3/models')
        expect(sent.method).toBe('GET')
        expect(sent.headers.get('authorization')).toBe('Bearer synthetic-key')
    })

    it('hides IPC errors without retrying in the page', async () => {
        getDatabase().usePlainFetch = true
        const network = vi.fn()
        vi.stubGlobal('fetch', network)
        core(() => { throw new Error('synthetic-key') })
        await expect(loadWavespeedModels('synthetic-key', new AbortController().signal)).resolves.toEqual({ error: 'fetch' })
        expect(network).not.toHaveBeenCalled()
    })

    it('cancels a refresh that publishes its session after navigation', async () => {
        const controller = new AbortController()
        let cancelled: unknown
        core((command, args) => {
            if (command === 'native_image_start') {
                controller.abort()
                args.onStarted.onmessage(42)
                return { done: { models: [] } }
            }
            if (command === 'native_image_cancel') cancelled = args
        })
        await expect(loadWavespeedModels('synthetic-key', controller.signal)).rejects.toBe(controller.signal.reason)
        expect(cancelled).toEqual({ session: 42 })
    })
})

describe('native image generation', () => {
    it('sends the current configuration and inlay inputs, and returns the native image', async () => {
        let request
        core((command, args) => {
            if (command === 'native_image_start') request = args.request
            return { done }
        })
        getDatabase().stabilityModel = 'ultra'
        await expect(generateAIImage('sky', char, 'fog', 'inlay', { orientation: 'portrait' })).resolves.toBe(image)
        expect(request).toMatchObject({
            prompt: 'sky', negative: 'fog', returnSdData: 'inlay', orientation: 'portrait', characterImage: char.image,
        })
        expect(JSON.parse(request.settings)).toEqual({ sdProvider: 'stability', stabilityModel: 'ultra', stabilityKey: 'synthetic' })
    })

    it('sends the prebuilt multipart bytes with their boundary and returns the WebView response to the session', async () => {
        let sent: Request
        vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
            sent = new Request(url, init)
            return new Response(new Uint8Array([255, 0]), { status: 202, headers: { 'x-image': 'synthetic' } })
        })
        let resumed
        core((command, args) => {
            if (command === 'native_image_start') return { session: 7, need }
            if (command === 'native_image_resume') resumed = args
            return { done }
        })
        await expect(generateAIImage('sky', char, '', 'inlay')).resolves.toBe(image)
        expect(sent.url).toBe(need.url)
        expect(sent.method).toBe('POST')
        expect(sent.headers.get('content-type')).toBe('multipart/form-data; boundary=synthetic')
        expect(new Uint8Array(await sent.arrayBuffer())).toEqual(new Uint8Array([0, 255]))
        expect(resumed).toEqual({ session: 7, reply: {
            kind: 'response', status: 202, headers: expect.arrayContaining([['x-image', 'synthetic']]), body: '/wA=',
        } })
    })

    it('updates only the requested character and preserves an empty result', async () => {
        CharEmotion.set({ other: [['old', 'old', 5]] })
        core(() => ({ done: { ...done, outcome: { returned: '' }, emotion: { image, time: 123 } } }))
        await expect(generateAIImage('sky', char, '', '')).resolves.toBe('')
        expect(get(CharEmotion)).toEqual({ other: [['old', 'old', 5]], synthetic: [[image, image, 123]] })
    })

    it('restores the kei account before sending and preserves a subsequent login', async () => {
        getDatabase().sdProvider = 'kei'
        const account = { token: 'synthetic', id: 'test' }
        localStorage.setItem('fallbackRisuToken', JSON.stringify(account))
        let sent
        core((_command, { request }) => {
            sent = JSON.parse(request.settings).account
            return { done }
        })
        const pending = generateAIImage('sky', char, '', 'inlay')
        expect(getDatabase().account).toEqual(account)
        getDatabase().account.token = 'new'
        await pending
        expect(sent).toEqual(account)
        expect(getDatabase().account.token).toBe('new')
    })

    it.each([
        { alert: { message: 'Error: refused' }, visible: 'Error: refused' },
        { alert: { error: 'TypeError: invalid response' }, visible: 'invalid response' },
    ])('shows $visible and returns false', async ({ alert, visible }) => {
        core(() => ({ done: { ...done, outcome: { returned: false }, alerts: [alert] } }))
        await expect(generateAIImage('sky', char, '', 'inlay')).resolves.toBe(false)
        expect(get(alertStore)).toMatchObject({ type: 'error', msg: visible })
    })

    it('answers a failed WebView fetch and propagates the rejected generation to its caller', async () => {
        vi.stubGlobal('fetch', async () => { throw new TypeError('unreachable') })
        let failure
        core((command, args) => {
            if (command === 'native_image_start') return { session: 8, need }
            failure = args.reply
            return { done: { ...done, outcome: { threw: 'TypeError: unreachable' } } }
        })
        await expect(generateAIImage('sky', char, '', 'inlay')).rejects.toThrow(new TypeError('unreachable'))
        expect(failure).toEqual({ kind: 'failed', error: 'TypeError: unreachable' })
    })

    it.each(['declined', 'lost'])('reports a %s start without a second request', async start => {
        const requests: string[] = []
        vi.stubGlobal('fetch', async () => {
            requests.push('page')
            return new Response('fallback')
        })
        core(command => {
            requests.push(command)
            if (start === 'lost') throw new Error('IPC interrupted')
            return { declined: 'services-budget' }
        })
        await expect(generateAIImage('sky', char, '', 'inlay')).resolves.toBe(false)
        expect(requests).toEqual(['native_image_start'])
        expect(get(alertStore)).toMatchObject({ type: 'error', msg: 'Image generation failed' })
    })

    it('starts a fourth image after one of three ends, unless it was stopped or lost its reply', async () => {
        const started: string[] = []
        const ends = new Map<string, () => void>()
        core((command, { request }) => {
            if (command !== 'native_image_start') return
            started.push(request.prompt)
            return new Promise(resolve => ends.set(request.prompt, () => resolve({ done })))
        })
        const generate = (prompt: string, signal?: AbortSignal, ownsReply = true) => generateAIImage(prompt, char, '', 'inlay', undefined, signal,
            { ownsReply: async () => ownsReply, onAccountRestored() {} })
        const stop = new AbortController()
        const running = ['a', 'b', 'c'].map(prompt => generate(prompt))
        const stopped = generate('stopped', stop.signal)
        const lost = generate('lost', undefined, false)
        const last = generate('d')
        await vi.waitFor(() => expect(started).toEqual(['a', 'b', 'c']))
        stop.abort(new Error('stopped'))
        await expect(stopped).rejects.toThrow('stopped')
        ends.get('b')!()
        await expect(lost).resolves.toBe(false)
        await vi.waitFor(() => expect(started).toEqual(['a', 'b', 'c', 'd']))
        for (const prompt of ['a', 'c', 'd']) ends.get(prompt)!()
        await expect(Promise.all([...running, last])).resolves.toEqual([image, image, image, image])
        expect(get(alertStore).type).toBe('none')
    })

    it('starts a fourth image after one of three ends, unless it was stopped or lost its reply', async () => {
        const started: string[] = []
        const ends = new Map<string, () => void>()
        core((command, { request }) => {
            if (command !== 'native_image_start') return
            started.push(request.prompt)
            return new Promise(resolve => ends.set(request.prompt, () => resolve({ done })))
        })
        const generate = (prompt: string, signal?: AbortSignal, ownsReply = true) => generateAIImage(prompt, char, '', 'inlay', undefined, signal,
            { ownsReply: async () => ownsReply, onAccountRestored() {} })
        const stop = new AbortController()
        const running = ['a', 'b', 'c'].map(prompt => generate(prompt))
        const stopped = generate('stopped', stop.signal)
        const lost = generate('lost', undefined, false)
        const last = generate('d')
        await vi.waitFor(() => expect(started).toEqual(['a', 'b', 'c']))
        stop.abort(new Error('stopped'))
        await expect(stopped).rejects.toThrow('stopped')
        ends.get('b')!()
        await expect(lost).resolves.toBe(false)
        await vi.waitFor(() => expect(started).toEqual(['a', 'b', 'c', 'd']))
        for (const prompt of ['a', 'c', 'd']) ends.get(prompt)!()
        await expect(Promise.all([...running, last])).resolves.toEqual([image, image, image, image])
        expect(get(alertStore).type).toBe('none')
    })

    it('does not replay a request that failed inside the native command', async () => {
        core(() => ({ failed: 'services-budget' }))
        await expect(generateAIImage('sky', char, '', 'inlay')).resolves.toBe(false)
        expect(get(alertStore).type).toBe('error')
    })

    it('cancels an interrupted resume without replaying a sent request', async () => {
        let cancelled
        core((command, args) => {
            if (command === 'native_image_start') return { session: 9, need }
            if (command === 'native_image_cancel') cancelled = args.session
            else throw new Error('IPC interrupted')
        })
        await expect(generateAIImage('sky', char, '', 'inlay')).resolves.toBe(false)
        expect(cancelled).toBe(9)
    })
})

describe('inlay page calls', () => {
    it('reads images before dispatch without writing or asking native to retry an unsupported conversion', async () => {
        const store = getBlobStore()
        const gate = createStorageMutationGate()
        const database = JSON.stringify(getDatabase())
        const write = vi.fn(async (): Promise<never> => { throw new Error('Unexpected blob write') })
        configureActiveBlobStore(gate, {
            ...store, put: write, putNewInlayImage: write, putVerified: write, remove: write,
            async stat(key) {
                if (key === 'missing') return null
                return { key, kind: 'inlay', inlayType: 'image', size: 2, mime: 'image/avif', name: key, ext: 'avif' }
            },
            async read() { return Uint8Array.of(0, 255) },
        })
        vi.stubGlobal('caches', { open: async () => ({}) })
        pipeline.mockResolvedValue(Object.assign(
            async (data: string) => [{ generated_text: `caption of ${data}` }], { dispose: async () => {} },
        ))
        vi.stubGlobal('createImageBitmap', vi.fn().mockResolvedValueOnce({ width: 5, height: 3 })
            .mockRejectedValue(new Error('Cannot decode')))
        vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue({ drawImage() {} } as unknown as CanvasRenderingContext2D)
        vi.spyOn(HTMLCanvasElement.prototype, 'toBlob').mockImplementation(callback => {
            callback(new Blob([Uint8Array.of(1, 2)], { type: 'image/webp' }))
        })
        const { readFile } = await import('@tauri-apps/plugin-fs')
        vi.mocked(readFile).mockImplementation(async path => {
            if (path === 'synthetic.png') return Uint8Array.of(2, 3)
            throw new Error('Missing file')
        })
        const calls = [
            { kind: 'inlayImage', key: 'converted' },
            { kind: 'inlayImage', key: 'unreadable' },
            { kind: 'inlayImage', key: 'missing' },
            { kind: 'inlayCaption', key: 'caption' },
            { kind: 'assetImage', path: 'synthetic.png' },
            { kind: 'assetImage', path: 'absent.png' },
        ]
        const conversions: string[] = []
        const answers: unknown[] = []
        const observer = deferred<unknown>()
        core((command, args) => {
            if (command === 'native_media_provider_image') {
                conversions.push(args.key)
                return { kind: 'stored', size: 2 }
            }
            if (command !== 'native_generation_host_exchange') throw new Error(command)
            if (!args.serve) return observer.promise
            if (args.answer) answers.push(JSON.parse(args.answer.text))
            const call = calls[answers.length]
            return call ? { state: 'call', id: String(answers.length + 1), call } : { state: 'closed' }
        })
        const host = startNativePluginHost({ epoch: '2', sequence: '4' }, undefined, { requestPhase: new Promise<void>(() => {}) })
        try {
            await host.finished
            expect(write).not.toHaveBeenCalled()
            expect(JSON.stringify(getDatabase())).toBe(database)
            expect(conversions).toEqual(['caption'])
            expect(answers).toEqual([
                { ok: true, value: { data: 'data:image/webp;base64,AQI=', width: 5, height: 3 } },
                { ok: true, value: 'stored' },
                { ok: true, value: null },
                { ok: true, value: 'caption of data:image/avif;base64,AP8=' },
                { ok: true, value: 'data:image/png;base64,AgM=' },
                { ok: false, message: 'Missing file' },
            ])
        } finally {
            host.stop()
            observer.resolve({ state: 'closed' })
            configureActiveBlobStore(gate, store, { alreadyGuarded: true })
        }
    })
})

describe('script image page calls', () => {
    const ticket = { epoch: '1', sequence: '3' }
    const call = { kind: 'image', prompt: 'sky', negative: 'fog', orientation: 'landscape', character: char, v2: false }

    it.each(['send', 'interaction'])('pins the Lua character, follows the live bound persona and rewrites a reused avatar alias (%s)', async kind => {
        const store = getBlobStore()
        const gate = createStorageMutationGate()
        const previous = get(selectedCharID)
        const pinned = 'assets/assets/avatar.png'
        const bound = 'assets/bound.png'
        setDatabaseLite({
            ...getDatabase(), userIcon: 'assets/default.png', personas: [{ id: 'live', icon: bound }],
            characters: [
                { ...char, image: pinned, chatPage: 0, chats: [{}] },
                { chaId: 'other', image: 'assets/other.png', chatPage: 0, chats: [{ bindedPersona: 'live' }] },
            ],
        } as Database)
        selectedCharID.set(1)
        const aliases = new Map<string, unknown>()
        let version = 1
        configureActiveBlobStore(gate, {
            ...store,
            async read(key) { return Uint8Array.of(key === pinned ? version : key === bound ? 3 : 4) },
            async putNewInlayImage(key, data, input) {
                input.assertCurrent?.()
                aliases.set(key, { name: input.name, data: [...data], metadata: input.metadata })
                return { key, kind: 'inlay', inlayType: 'image', size: data.length, mime: 'image/png', name: input.name, ext: 'png' }
            },
            async remove(key) { aliases.delete(key) },
        })
        const answers: unknown[] = []
        const observer = deferred<unknown>()
        const avatars = ['character', 'character', 'persona', 'persona']
        core((command, args) => {
            if (command !== (kind === 'send' ? 'native_generation_host_exchange' : 'native_script_input_host_exchange')) throw new Error(command)
            if (!args.serve) return observer.promise
            if (args.answer) {
                answers.push(JSON.parse(args.answer.text))
                if (answers.length === 1) version = 2
                if (answers.length === 3) getDatabase().personas[0].icon = ''
                if (answers.length === avatars.length) return { state: 'closed' }
            }
            return { state: 'call', id: String(7 + answers.length),
                call: { kind: 'luaAvatar', avatar: avatars[answers.length], characterId: char.chaId, ...(kind === 'interaction' && { preparing: true }) } }
        })
        const avatarTarget = { characterId: char.chaId, assertCurrent() {} }
        const host = kind === 'send'
            ? startNativePluginHost(ticket, undefined, { avatarTarget, beforeNextChoice: async () => () => true })
            : startNativeInteractionHost('synthetic', { target: { characterId: char.chaId, conversationId: 'chat' }, avatarTarget, preparingProviders: new Map() })
        try {
            await host.finished
            expect(answers).toEqual(['{{inlayed::avatar.png}}', '{{inlayed::avatar.png}}', '{{inlayed::bound.png}}', '']
                .map(value => ({ ok: true, value })))
            const metadata = { createdAt: expect.any(Number) }
            expect([...aliases]).toEqual([
                ['avatar.png', { name: pinned, data: [2], metadata }],
                ['bound.png', { name: bound, data: [3], metadata }],
            ])
        } finally {
            host.stop()
            observer.resolve({ state: 'closed' })
            selectedCharID.set(previous)
            configureActiveBlobStore(gate, store, { alreadyGuarded: true })
        }
    })

    it('generates for the captured character before request dispatch and files the single inlay under the chat that asked', async () => {
        const store = getBlobStore()
        const gate = createStorageMutationGate()
        const writes: [string, number[], unknown][] = []
        const names: string[] = []
        const characters = [{ prompt: 'girl', negative: 'hat', x: 0.25, y: 0.75 }]
        let open = 'asked'
        const selection = vi.spyOn(getPersistentDataRuntime(), 'captureSelectedConversationTarget')
            .mockImplementation(() => ({ characterId: char.chaId, conversationId: open }) as never)
        configureActiveBlobStore(gate, {
            ...store,
            async putNewInlayImage(key, data, input) {
                writes.push([key, [...data], input.metadata])
                names.push(input.name)
                return { key, kind: 'inlay', inlayType: 'image', size: data.length, mime: 'image/png', name: key, ext: 'png' }
            },
        })
        const inputs: unknown[] = []
        const answers: unknown[] = []
        const observer = deferred<unknown>()
        vi.stubGlobal('fetch', async (url: string) => {
            if (url !== image) throw new Error('unexpected image URL')
            return new Response(Uint8Array.of(0, 255))
        })
        core((command, args) => {
            if (command === 'native_image_start') {
                inputs.push(args.request)
                open = 'opened later'
                return { done }
            }
            if (command !== 'native_generation_host_exchange') throw new Error(command)
            if (!args.serve) return observer.promise
            if (!args.answer) return { state: 'call', id: '7', call: { ...call, preparing: true,
                options: { characters, use_coords: false, name: 'Harbor' } } }
            answers.push(JSON.parse(args.answer.text))
            return { state: 'closed' }
        })
        const host = startNativePluginHost(ticket, undefined, { requestPhase: new Promise<void>(() => {}) })
        try {
            await host.finished
            expect(inputs).toEqual([expect.objectContaining({ prompt: 'sky', negative: 'fog', orientation: 'landscape',
                returnSdData: 'inlay', characterImage: char.image, characters: JSON.stringify(characters), useCoords: false })])
            expect(names).toEqual(['Harbor'])
            expect(writes).toEqual([[expect.any(String), [0, 255], { createdAt: expect.any(Number), charId: char.chaId, chatId: 'asked' }]])
            expect(answers).toEqual([{ ok: true, value: `{{inlay::${writes[0][0]}}}` }])
        } finally {
            selection.mockRestore()
            host.stop()
            observer.resolve({ state: 'closed' })
            configureActiveBlobStore(gate, store, { alreadyGuarded: true })
        }
    })

    it.each([
        { v2: true, value: 'null', result: 'false' },
        { v2: false, value: 'Error: Image generation failed', result: 'false' },
        { v2: true, value: 'null', result: 'lost start' },
    ])('answers $result without repeating the image request for v2=$v2', async ({ v2, value, result }) => {
        let answer
        const requests: string[] = []
        vi.stubGlobal('fetch', async () => {
            requests.push('web')
            return new Response(null, { status: 503 })
        })
        core((command, args) => {
            if (command === 'native_image_start') {
                requests.push('native')
                if (result === 'lost start') throw new Error('IPC interrupted')
                return { done: { ...done, outcome: { returned: false } } }
            }
            if (!args.serve) return new Promise(() => {})
            if (!args.answer) return { state: 'call', id: '7', call: { ...call, v2 } }
            answer = JSON.parse(args.answer.text)
            return { state: 'closed' }
        })
        await startNativePluginHost(ticket).finished
        expect(requests).toEqual(['native'])
        expect(answer).toEqual({ ok: true, value })
    })

    it.each(['starting', 'awaiting session id', 'fetching'])('hard stop cancels just the %s image without a resume or an answer', async phase => {
        const observer = deferred<unknown>()
        const entered = deferred<void>()
        const pending = deferred<unknown>()
        const after: unknown[] = []
        let network: AbortSignal | undefined
        let publish: ((session: number) => void) | undefined
        vi.stubGlobal('fetch', async (_url: string, init: RequestInit) => {
            network = init.signal ?? undefined
            entered.resolve()
            return pending.promise
        })
        core((command, args) => {
            if (command === 'native_image_start') {
                publish = args.onStarted.onmessage
                if (phase !== 'awaiting session id') publish!(31)
                if (phase === 'fetching') return { session: 31, need }
                entered.resolve()
                return pending.promise
            }
            if (command === 'native_generation_host_exchange') {
                if (!args.serve) return observer.promise
                if (!args.answer) return { state: 'call', id: '7', call }
            }
            after.push([command, args.session])
        })
        const host = startNativePluginHost(ticket)
        try {
            await entered.promise
            observer.resolve({ state: 'cancelled', id: '7' })
            await host.finished
            if (phase === 'awaiting session id') {
                expect(after).toEqual([])
                publish!(31)
            }
            if (phase === 'fetching') expect(network?.aborted).toBe(true)
            expect(after).toEqual([['native_image_cancel', 31]])
        } finally {
            host.stop()
            pending.resolve(phase === 'fetching' ? new Response('late') : { done })
        }
    })
})
