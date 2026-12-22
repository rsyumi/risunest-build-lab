// @vitest-environment happy-dom

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'

vi.mock('@tauri-apps/api/core', async () => (await import('src/ts/globalApi.testSupport')).tauriCoreModule())

const opened = vi.hoisted(() => [] as string[])
vi.mock(import('src/ts/globalApi.svelte'), () => ({ openURL: (url: string) => { opened.push(url) } }))

const local = vi.hoisted(() => ({ load: vi.fn(), pipeline: vi.fn() }))
vi.mock('@huggingface/transformers', () => ({ AutoTokenizer: { from_pretrained: local.load }, pipeline: local.pipeline, env: {} }))

const initialize = { protocolVersion: '2025-03-26', capabilities: { tools: {} }, serverInfo: { name: 'Remote', version: '1.0.0' } }
const tools = [{ name: 'lookup', description: 'Lookup', inputSchema: { type: 'object' } }]
const content = [{ type: 'text', text: 'found' }, { type: 'image', data: 'iVBORw0KGgo=', mimeType: 'image/png' }]
// What `MCPClient.callTool` returns for a JSON-RPC error.
const toolError = [{ type: 'text', text: 'Error calling broken: {"code":-32601,"message":"Method not found"}' }]

/** The page as the app starts it: in the WebView or not, with remote entries on the native client or not. */
async function load({ tauri, gate }: { tauri: boolean, gate: boolean }) {
    vi.resetModules()
    if (tauri) Object.defineProperty(window, '__TAURI_INTERNALS__', {
        configurable: true,
        value: { metadata: { currentWindow: { label: 'main' }, currentWebview: { label: 'main' } } },
    })
    localStorage.setItem('risuNestNativeOllamaGeneration', gate ? 'true' : 'false')
    const markers = await import('src/ts/storage/deviceMarkers')
    markers.installDeviceMarkers(markers.createLocalDeviceMarkers(localStorage))
    const { invoke } = await import('@tauri-apps/api/core')
    vi.mocked(invoke).mockReset()
    return { invoke: vi.mocked(invoke), native: await import('./nativeMcp') }
}

type Command = { command: string, args: Record<string, unknown> }

/** A native owner whose client answers as the remote server above does. */
function owner(invoke: Awaited<ReturnType<typeof load>>['invoke'], answer: (sent: Command) => unknown) {
    const sent: Command[] = []
    invoke.mockImplementation(async (command: string, args?: unknown) => {
        const call = { command, args: (args ?? {}) as Record<string, unknown> }
        sent.push(call)
        if (command === 'native_mcp_page_next') return { state: 'closed' }
        return answer(call)
    })
    return sent
}

function standard({ command, args }: Command): unknown {
    switch (command) {
        case 'native_mcp_open': return { state: 'opened', instance: 7 }
        case 'native_mcp_connect': return { state: 'returned', value: initialize, serverInfo: initialize }
        case 'native_mcp_list_tools': return { state: 'returned', value: tools, serverInfo: initialize }
        case 'native_mcp_call_tool': {
            const { name } = JSON.parse(args.call as string)
            if (name === 'broken') return { state: 'returned', value: toolError, serverInfo: initialize }
            if (name === 'unsupported') return { state: 'threw', error: 'Error: MCP Server does not support tools', serverInfo: initialize }
            return { state: 'returned', value: content, serverInfo: initialize }
        }
        default: return undefined
    }
}

afterEach(() => {
    Reflect.deleteProperty(window, '__TAURI_INTERNALS__')
    opened.length = 0
    localStorage.clear()
})

async function loadGooglePageStores() {
    // Run Svelte effects only after Vite initializes the cyclic stores, parser and database imports.
    vi.useFakeTimers({ toFake: ['queueMicrotask'] })
    try {
        const stores = await import('src/ts/stores.svelte')
        await import('src/ts/alert')
        vi.runAllTicks()
        return stores
    } finally {
        vi.useRealTimers()
    }
}

async function servedPage() {
    const { invoke, native } = await load({ tauri: true, gate: true })
    const { DBState, alertStore } = await loadGooglePageStores()
    let deliver!: (batch: unknown) => void
    const answers = new Map<number, unknown>()
    invoke.mockImplementation(async (command, args) => {
        if (command === 'native_mcp_page_next') return new Promise(resolve => { deliver = resolve })
        if (command !== 'native_mcp_page_answer') throw new Error(command)
        const { id, answer } = args as { id: number, answer: unknown }
        answers.set(id, answer)
    })
    native.serveNativeMcpPage()
    return {
        db: DBState.db, alertStore,
        async request(id: number, kind: string, fields: Record<string, unknown> = {}) {
            deliver({ state: 'requests', through: id, requests: [{ id, kind, ...fields }] })
            await vi.waitFor(() => expect(answers.has(id)).toBe(true))
            return answers.get(id)
        },
        close() { deliver({ state: 'closed' }) },
    }
}

describe('native MCP Google Search', () => {
    let page: Awaited<ReturnType<typeof servedPage>>

    beforeEach(async () => {
        page = await servedPage()
        return page.close
    }, 30_000) // The first page imports the full app store graph through Vite.

    it('reads and stores only the Google Search pair', async () => {
        const { db, request } = page
        db.risunestGoogleSearchApiKey = ' old '
        db.risunestGoogleSearchEngineId = 'engine'
        db.username = 'unchanged'
        expect(await request(1, 'loadGoogleSearch')).toBe(JSON.stringify([' old ', 'engine']))
        expect(await request(2, 'storeGoogleSearch', {
            loadId: 1, key: 'next-key', engine: 'next-engine', username: 'ignored',
        })).toBe('true')
        expect(db.risunestGoogleSearchApiKey).toBe('next-key')
        expect(db.risunestGoogleSearchEngineId).toBe('next-engine')
        expect(db.username).toBe('unchanged')
    })

    it('preserves Google Search edits during a prompt', async () => {
        const { db, request, alertStore } = page
        expect(await request(1, 'loadGoogleSearch')).toBe('[null,null]')
        const message = 'Please enter your Google Custom Search API Key:'
        const input = request(2, 'prompt', { message })
        await vi.waitFor(() => expect(get(alertStore)).toMatchObject({ type: 'input', msg: message }))
        db.risunestGoogleSearchApiKey = 'edited'
        alertStore.set({ type: 'none', msg: 'prompt-key' })
        expect(await input).toBe('"prompt-key"')
        expect(await request(3, 'storeGoogleSearch', { loadId: 1, key: 'prompt-key', engine: 'engine' })).toBeNull()
        expect(db.risunestGoogleSearchApiKey).toBe('edited')
        expect(db.risunestGoogleSearchEngineId).toBeUndefined()
    })

    it('protects malformed Google Search settings', async () => {
        const { db, request } = page
        Object.assign(db, { risunestGoogleSearchApiKey: { nested: 'unused' }, risunestGoogleSearchEngineId: 7 })
        expect(await request(1, 'loadGoogleSearch')).toBe(JSON.stringify([{}, '7']))
        db.risunestGoogleSearchEngineId = ''
        expect(await request(2, 'loadGoogleSearch')).toBe('[{},""]')
        expect(await request(3, 'storeGoogleSearch', { loadId: 2, key: 'fresh', engine: 'engine' })).toBe('false')
        expect(db.risunestGoogleSearchApiKey).toEqual({ nested: 'unused' })
        expect(db.risunestGoogleSearchEngineId).toBe('')
    })
})

describe('native Hugging Face models', () => {
    it('answers with the token ids and the reply of the model, or with what it threw', async () => {
        vi.stubGlobal('caches', { open: vi.fn().mockResolvedValue({}) })
        const logged = vi.spyOn(console, 'error').mockImplementation(() => {})
        const page = await servedPage()
        const ask = async (id: number, kind: string, fields: Record<string, unknown>) =>
            JSON.parse(await page.request(id, kind, { model: 'synthetic/model', ...fields }) as string)
        try {
            const encode = vi.fn().mockReturnValue([1, 42, 2])
            local.load.mockResolvedValue({ encode })
            expect(await ask(1, 'tokenizeLocal', { text: 'Hi \ud800' })).toEqual({ value: [1, 42, 2] })
            expect(local.load).toHaveBeenCalledExactlyOnceWith('synthetic/model')
            expect(encode).toHaveBeenCalledExactlyOnceWith('Hi \ud800')

            const generate = vi.fn().mockResolvedValue([{ generated_text: 'Prompt and reply' }])
            local.pipeline.mockResolvedValue(Object.assign(generate, { dispose: vi.fn() }))
            const config = { temperature: 0.8, max_new_tokens: 300 }
            expect(await ask(2, 'generateLocal', { prompt: 'Prompt', config })).toEqual({ value: 'Prompt and reply' })
            expect(local.pipeline).toHaveBeenCalledExactlyOnceWith('text-generation', 'synthetic/model', { device: 'wasm' })
            expect(generate).toHaveBeenCalledExactlyOnceWith('Prompt', config)
            generate.mockResolvedValue([{}])
            expect(await ask(3, 'generateLocal', { prompt: 'Prompt', config })).toEqual({ value: '' })

            local.pipeline.mockRejectedValue(new Error('Could not locate file'))
            expect(await ask(4, 'generateLocal', { prompt: 'Prompt', config })).toEqual({ error: 'Could not locate file' })
            expect(logged).toHaveBeenCalledOnce()
        } finally {
            page.close()
            logged.mockRestore()
            vi.unstubAllGlobals()
        }
    }, 30_000) // Imports the full app store graph through Vite when it runs first.
})

describe('native MCP forwarding', () => {
    it('resumes an interrupted page poll from the last received batch', async () => {
        const { invoke, native } = await load({ tauri: true, gate: true })
        const url = 'https://auth.test/authorize'
        let close!: () => void
        const closed = new Promise<void>(resolve => { close = resolve })
        let poll = 0
        let resumed: unknown
        invoke.mockImplementation(async (command: string, args?: unknown) => {
            if (command !== 'native_mcp_page_next') throw new Error(command)
            const { after } = args as { after: number }
            poll++
            if (poll === 1 && after === 0) return { state: 'requests', through: 1, requests: [{ kind: 'openUrl', id: 1, url }] }
            if (poll <= 5) throw new Error('Lost poll reply')
            resumed = after
            await closed
            return { state: 'closed' }
        })
        vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
        try {
            native.serveNativeMcpPage()
            await vi.advanceTimersByTimeAsync(3000)
            expect(resumed, 'page poll skipped or repeated a request').toBe(1)
            vi.useRealTimers()
            await vi.waitFor(() => expect(opened).toEqual([url]))
        } finally {
            vi.useRealTimers()
            close()
        }
    })

    it('returns what the client returned and throws what it threw', async () => {
        const { invoke, native } = await load({ tauri: true, gate: true })
        const sent = owner(invoke, standard)
        const client = await native.openRemoteMCP('entry-a', 'https://remote.test/mcp', () => { throw new Error('TypeScript client') })
        expect(client).toBeInstanceOf(native.NativeMCPClient)
        expect(client.serverInfo).toBeUndefined()

        await expect(client.checkHandshake()).resolves.toEqual(initialize)
        expect(client.serverInfo).toEqual(initialize)
        await expect(client.getToolList()).resolves.toEqual(tools)
        await expect(client.callTool('lookup', { q: 'x' })).resolves.toEqual(content)
        await expect(client.callTool('broken', undefined)).resolves.toEqual(toolError)
        const unsupported = client.callTool('unsupported', {})
        await expect(unsupported).rejects.toBeInstanceOf(Error)
        await expect(unsupported).rejects.toThrow('MCP Server does not support tools')
        client.destroy()

        expect(sent.filter(({ command }) => command !== 'native_mcp_page_next')).toEqual([
            { command: 'native_mcp_open', args: { entry: 'entry-a', url: 'https://remote.test/mcp' } },
            { command: 'native_mcp_connect', args: { instance: 7 } },
            { command: 'native_mcp_list_tools', args: { instance: 7 } },
            { command: 'native_mcp_call_tool', args: { instance: 7, call: '{"name":"lookup","arguments":{"q":"x"}}' } },
            { command: 'native_mcp_call_tool', args: { instance: 7, call: '{"name":"broken"}' } },
            { command: 'native_mcp_call_tool', args: { instance: 7, call: '{"name":"unsupported","arguments":{}}' } },
            { command: 'native_mcp_close', args: { instance: 7 } },
        ])
    })

    it('rethrows what TypeScript threw as it was', async () => {
        const { invoke, native } = await load({ tauri: true, gate: true })
        const thrown = ['MCP Handshake Failed', 'TypeError: Failed to fetch', 'AbortError: The operation was aborted.']
        owner(invoke, ({ command }) => command === 'native_mcp_open'
            ? { state: 'opened', instance: 1 }
            : { state: 'threw', error: thrown.shift() })
        const client = await native.openRemoteMCP('entry-b', 'https://remote.test/mcp', () => null)
        await expect(client!.checkHandshake()).rejects.toBe('MCP Handshake Failed')
        const failed = await client!.checkHandshake().catch((error: unknown) => error)
        expect(failed).toBeInstanceOf(TypeError)
        expect(String(failed)).toBe('TypeError: Failed to fetch')
        const aborted = await client!.checkHandshake().catch((error: unknown) => error)
        expect(String(aborted)).toBe('AbortError: The operation was aborted.')
    })

    it('replaces a client the native owner stopped, not one that destroy() cut off', async () => {
        const { invoke, native } = await load({ tauri: true, gate: true })
        let instance = 0
        let cutOff: ((reply: unknown) => void) | undefined
        const sent = owner(invoke, (call) => {
            if (call.command === 'native_mcp_open') return { state: 'opened', instance: ++instance }
            if (call.args.instance === 1) return { state: 'gone' }
            if (call.command === 'native_mcp_call_tool') {
                const { name } = JSON.parse(call.args.call as string)
                if (name === 'stale' && call.args.instance === 2) return { state: 'notStarted' }
                if (name === 'lost' && call.args.instance === 3) return { state: 'gone' }
                if (name === 'held') return new Promise((resolve) => { cutOff = resolve })
            }
            return standard(call)
        })
        const client = await native.openRemoteMCP('entry-c', 'https://remote.test/mcp', () => null)
        await expect(client!.getToolList()).resolves.toEqual(tools)
        await expect(client!.callTool('lookup', {})).resolves.toEqual(content)
        await expect(client!.callTool('stale', {})).resolves.toEqual(content)
        await expect(client!.callTool('lost', {}), 'lost reply replayed the tool').rejects.toThrow('MCP client stopped')

        // The native owner answers a call that its client's close cut off with `gone`; TypeScript's call never settles.
        let settled = false
        void client!.callTool('held', {}).finally(() => { settled = true })
        await vi.waitFor(() => expect(cutOff).toBeDefined())
        client!.destroy()
        cutOff!({ state: 'gone' })
        await new Promise((resolve) => setTimeout(resolve))
        expect(settled).toBe(false)
        expect(sent.filter(({ command }) => command !== 'native_mcp_page_next').map(({ command, args }) => [command, args.instance])).toEqual([
            ['native_mcp_open', undefined], ['native_mcp_list_tools', 1], ['native_mcp_open', undefined],
            ['native_mcp_list_tools', 2], ['native_mcp_call_tool', 2], ['native_mcp_call_tool', 2], ['native_mcp_open', undefined],
            ['native_mcp_call_tool', 3], ['native_mcp_call_tool', 3], ['native_mcp_call_tool', 3], ['native_mcp_close', 3],
        ])
    })

    it('keeps the TypeScript client on a decline, on the web build and with the native route off', async () => {
        const typescript = { kind: 'TypeScript client' }
        const declining = await load({ tauri: true, gate: true })
        const sent = owner(declining.invoke, () => ({ state: 'declined' }))
        await expect(declining.native.openRemoteMCP('https://[::1]/mcp', 'https://[::1]/mcp', () => typescript)).resolves.toBe(typescript)
        expect(sent.map(({ command }) => command)).toEqual(['native_mcp_open'])

        for (const shape of [{ tauri: false, gate: true }, { tauri: true, gate: false }]) {
            Reflect.deleteProperty(window, '__TAURI_INTERNALS__')
            const { invoke, native } = await load(shape)
            await expect(native.openRemoteMCP('entry-d', 'https://remote.test/mcp', () => typescript)).resolves.toBe(typescript)
            expect(invoke).not.toHaveBeenCalled()
        }
    })

    it('orders the clients as the native registry orders the selected entries', async () => {
        const { invoke, native } = await load({ tauri: true, gate: true })
        owner(invoke, ({ args }) => ['internal:dice', 'https://b.test/mcp', 'https://a.test/mcp', 'internal:risuai']
            .filter((entry) => (args.selected as string[]).includes(entry)))
        const clients: Record<string, unknown> = { 'https://a.test/mcp': 'a', 'internal:dice': 'dice', 'https://b.test/mcp': 'b' }
        const order = await native.orderNativeMCPs(['https://a.test/mcp', 'internal:dice', 'https://b.test/mcp', 'internal:risuai'], ['internal:risuai'])
        native.applyNativeMCPOrder(clients, order)
        expect(Object.entries(clients)).toEqual([['internal:dice', 'dice'], ['https://b.test/mcp', 'b'], ['https://a.test/mcp', 'a']])
        expect(invoke).toHaveBeenCalledWith('native_mcp_order', {
            selected: ['https://a.test/mcp', 'internal:dice', 'https://b.test/mcp', 'internal:risuai'], callOnly: ['internal:risuai'],
        })
    })
})
