import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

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

import { invoke } from '@tauri-apps/api/core'
import { get } from 'svelte/store'
import { alertStore, CharEmotion, selectedCharID } from '../stores.svelte'
import { getDatabase, setDatabaseLite, type character, type Database } from '../storage/database.svelte'
import { loadDeviceSettings } from '../storage/deviceSettings'
import { generateAIImage } from './stableDiff'
import { startNativePluginHost } from './nativePluginHost'
import { configureActiveBlobStore, getBlobStore } from '../storage/platformBlobStore'
import { createStorageMutationGate } from '../storage/storageMutationGate'
import { deferred } from '../storage/saveCoordinator.testSupport'

const char = { chaId: 'synthetic', image: 'assets/synthetic.png' } as character
const image = 'data:image/png;base64,AP8='
const done = { outcome: { returned: image }, alerts: [], emotion: null }
const need = {
    kind: 'fetch', url: 'https://image.example.invalid/generate', method: 'POST',
    headers: [['content-type', 'multipart/form-data; boundary=synthetic']],
    body: { base64: 'AP8=' }, maxResponseBytes: 1024, readBody: 'always',
}

function nativeSetting(enabled: boolean) {
    const markers = new Map([['risuNestNativeOllamaGeneration', String(enabled)]])
    loadDeviceSettings({
        getItem: key => markers.get(key) ?? null, setItem: (key, value) => { markers.set(key, value) },
        removeItem: key => { markers.delete(key) }, flush: async () => {},
    })
}

function core(answer: (command: string, args: Record<string, any>) => unknown) {
    vi.mocked(invoke).mockImplementation((async (command: string, args?: Record<string, any>) =>
        command === 'native_asset_bytes_probe' ? false : answer(command, args ?? {})) as typeof invoke)
}

beforeEach(() => {
    runtime.tauri = true
    vi.stubGlobal('__TAURI_INTERNALS__', { transformCallback: () => 1 })
    nativeSetting(true)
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

    it.each(['web', 'disabled', 'declined'])('runs the TypeScript provider for %s', async mode => {
        runtime.tauri = mode !== 'web'
        nativeSetting(mode !== 'disabled')
        core(() => mode === 'declined' ? { declined: 'image-comfy-workflow-form' } : { done })
        await expect(generateAIImage('sky', char, '', 'inlay')).resolves.toBe('data:image/png;base64,ZmFsbGJhY2s=')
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

    it('pins the Lua character, follows the live bound persona and rewrites a reused avatar alias', async () => {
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
            if (command !== 'native_generation_host_exchange') throw new Error(command)
            if (!args.serve) return observer.promise
            if (args.answer) {
                answers.push(JSON.parse(args.answer.text))
                if (answers.length === 1) version = 2
                if (answers.length === 3) getDatabase().personas[0].icon = ''
                if (answers.length === avatars.length) return { state: 'closed' }
            }
            return { state: 'call', id: String(7 + answers.length),
                call: { kind: 'luaAvatar', avatar: avatars[answers.length], characterId: char.chaId } }
        })
        const host = startNativePluginHost(ticket, undefined, {
            avatarTarget: { characterId: char.chaId, assertCurrent() {} },
            beforeNextChoice: async () => () => true,
        })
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

    it('generates for the captured character before request dispatch and returns the single written inlay', async () => {
        const store = getBlobStore()
        const gate = createStorageMutationGate()
        const writes: [string, number[]][] = []
        configureActiveBlobStore(gate, {
            ...store,
            async putNewInlayImage(key, data) {
                writes.push([key, [...data]])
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
                return { done }
            }
            if (command !== 'native_generation_host_exchange') throw new Error(command)
            if (!args.serve) return observer.promise
            if (!args.answer) return { state: 'call', id: '7', call: { ...call, preparing: true } }
            answers.push(JSON.parse(args.answer.text))
            return { state: 'closed' }
        })
        const host = startNativePluginHost(ticket, undefined, { requestPhase: new Promise<void>(() => {}) })
        try {
            await host.finished
            expect(inputs).toEqual([expect.objectContaining({ prompt: 'sky', negative: 'fog', orientation: 'landscape',
                returnSdData: 'inlay', characterImage: char.image })])
            expect(writes).toEqual([[expect.any(String), [0, 255]]])
            expect(answers).toEqual([{ ok: true, value: `{{inlay::${writes[0][0]}}}` }])
        } finally {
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
