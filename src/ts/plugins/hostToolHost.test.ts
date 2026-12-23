// @vitest-environment happy-dom

import { afterEach, describe, expect, it, vi } from 'vitest'
import type { MCPClient } from '../process/mcp/mcplib'

const state = vi.hoisted(() => ({
    moduleMcps: [] as string[],
    selected: { characterId: 'char-a', conversationId: 'conv-a' } as { characterId: string; conversationId: string } | null,
}))

// A remote MCP server the module set names; `held` keeps tool calls waiting until released.
const remote = vi.hoisted(() => ({
    url: 'https://remote.example/mcp',
    methods: [] as string[],
    held: null as Promise<void> | null,
    result(method: string, params?: { arguments?: unknown }) {
        return method === 'initialize'
            ? { protocolVersion: '2025-03-26', capabilities: { tools: {} }, serverInfo: { name: 'Remote', version: '1.0.0' } }
            : method === 'tools/list'
                ? { tools: [{ name: 'lookup', description: 'Lookup', inputSchema: {} }] }
                : { content: [{ type: 'text', text: `found ${JSON.stringify(params?.arguments)}` }] }
    },
}))

// The native MCP owner, whose client returns what `MCPClient` returns for the same server.
const native = vi.hoisted(() => ({ on: false, commands: [] as string[] }))

vi.mock(import('katex'), () => ({}))
vi.mock(import('src/ts/lite'), () => ({}))
vi.mock('src/ts/process/modules', () => ({ getModuleMcps: () => [...state.moduleMcps] }))
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule(() => ({ runtime: native.on ? 'tauri' : 'web', os: 'windows' })))
vi.mock('@tauri-apps/api/core', async () => ({
    ...(await import('src/ts/globalApi.testSupport')).tauriCoreModule(),
    invoke: vi.fn(async (command: string, args: Record<string, unknown>) => {
        native.commands.push(command)
        const returned = (value: unknown) => ({ state: 'returned', value, serverInfo: remote.result('initialize') })
        switch (command) {
            case 'native_mcp_open': return { state: 'opened', instance: 1 }
            case 'native_mcp_connect': return returned(remote.result('initialize'))
            case 'native_mcp_list_tools': return returned(remote.result('tools/list').tools)
            case 'native_mcp_call_tool': return returned(remote.result('tools/call', JSON.parse(args.call as string)).content)
            case 'native_mcp_order': return args.selected
            case 'native_mcp_page_next': return { state: 'closed' }
            default: return undefined
        }
    }),
}))
// The app build answers this module with its sibling.
vi.mock('src/ts/process/mcp/remoteClient', async (importOriginal) => {
    const page = await importOriginal<typeof import('src/ts/process/mcp/remoteClient')>()
    const app = await import('src/ts/process/mcp/remoteClient.native')
    return {
        openRemoteMCP: (entry, url) => (native.on ? app : page).openRemoteMCP(entry, url),
        isPageClient: (client): client is MCPClient => (native.on ? app : page).isPageClient(client),
    } satisfies typeof page
})
vi.mock('src/ts/globalApi.svelte', () => ({
    openURL: vi.fn(),
    fetchNative: vi.fn(async (url: string, init: { body?: string }) => {
        if (url !== remote.url) throw new Error(`Unexpected request to ${url}`)
        const message = JSON.parse(init.body ?? '{}')
        remote.methods.push(message.method)
        if (message.id === undefined) return new Response(null, { status: 202 })
        if (message.method === 'tools/call') await remote.held
        const result = remote.result(message.method, message.params)
        return new Response(JSON.stringify({ jsonrpc: '2.0', id: message.id, result }), { headers: { 'Content-Type': 'application/json' } })
    }),
}))
vi.mock('src/ts/storage/persistentDataRuntime.svelte', async (importOriginal) => ({
    ...(await importOriginal<Record<string, unknown>>()),
    captureSelectedConversationTarget: () => state.selected,
}))
vi.mock('src/ts/alert', () => ({ alertConfirm: vi.fn(async () => false), alertInput: vi.fn(), alertError: vi.fn(), alertNormal: vi.fn() }))
vi.mock('src/ts/stores.svelte', () => ({
    DBState: { db: { characters: [], enabledModules: [], authRefreshes: [], modules: [{ id: 'module-a', name: 'Module A', description: '', lorebook: [], regex: [] }] } },
    selIdState: { selId: 0 },
}))

import { alertConfirm } from 'src/ts/alert'
import { DBState } from 'src/ts/stores.svelte'
import { hostToolBridge, registerOwnedPluginMCP } from './hostToolHost'
import { registeredCustomPluginMCPs } from '../process/mcp/pluginmcp'
import { callMCPTool, createNativeMCPDispatch, getMCPMeta, getMCPTools, initializeMCPs, MCPs, releaseUnselectedFileMCP } from '../process/mcp/mcp'
import { NativeMCPClient } from '../process/mcp/nativeMcp'

const plugin = (identifier: string) => [
    { identifier, name: identifier, version: '1.0.0', description: '' },
    async () => [{ name: 'echo', description: 'Echo', inputSchema: {} }],
    async (_tool: string, args: unknown) => [{ type: 'text' as const, text: `${identifier}:${JSON.stringify(args)}` }],
] as const

function gate() {
    let open!: () => void
    const opened = new Promise<void>((resolve) => { open = resolve })
    return { opened, open }
}

describe('host tool bridge wiring', () => {
    it('revokes plugin MCP callbacks and refreshes selected MCP clients on restart', async () => {
        state.moduleMcps = ['plugin:restart']
        const disposeOld = await registerOwnedPluginMCP('owner', ...plugin('plugin:restart'))
        await initializeMCPs()
        const old = MCPs['plugin:restart']
        const disposeNew = await registerOwnedPluginMCP('owner', ...plugin('plugin:restart'))
        disposeOld()
        await initializeMCPs()
        expect(MCPs['plugin:restart']).not.toBe(old)
        await expect(old.getToolList()).resolves.toEqual([])
        await expect(old.callTool('echo', {})).rejects.toThrow('no longer registered')
        expect(registeredCustomPluginMCPs.has('plugin:restart')).toBe(true)
        disposeNew()
        await initializeMCPs()
        expect(MCPs['plugin:restart']).toBeUndefined()
        expect(registeredCustomPluginMCPs.has('plugin:restart')).toBe(false)
    })

    it('keeps an enabled plugin MCP usable after its module is deselected and reselected', async () => {
        await registerOwnedPluginMCP('owner', ...plugin('plugin:module'))
        state.moduleMcps = ['plugin:module']
        await initializeMCPs()
        state.moduleMcps = []
        await initializeMCPs()
        state.moduleMcps = ['plugin:module']
        await initializeMCPs()
        await expect(MCPs['plugin:module'].getToolList()).resolves.toHaveLength(1)
    })

    afterEach(async () => {
        registeredCustomPluginMCPs.clear()
        Reflect.deleteProperty(window, 'showDirectoryPicker')
        state.moduleMcps = []
        remote.held = null
        // The registry drops every client the module set no longer names.
        await initializeMCPs()
        native.on = false
        native.commands.length = 0
        remote.methods.length = 0
        vi.mocked(alertConfirm).mockReset().mockResolvedValue(false)
        DBState.db.modules[0].name = 'Module A'
    })

    it('initializes the module MCPs and leaves out the MCPs the caller registered', async () => {
        state.moduleMcps = [remote.url]
        await registerOwnedPluginMCP('plugin-a', ...plugin('plugin:a'))
        await registerOwnedPluginMCP('plugin-b', ...plugin('plugin:b'))

        const sources = new Set((await hostToolBridge.forPlugin('plugin-a').listTools()).tools.map((tool) => tool.source))
        expect(remote.methods).toEqual(['initialize', 'notifications/initialized', 'tools/list'])
        expect(sources).toEqual(new Set([
            remote.url, 'internal:risuai', 'internal:aiaccess', 'internal:googlesearch',
            'internal:graphmem', 'internal:dice', 'plugin:b',
        ]))
        const forB = await hostToolBridge.forPlugin('plugin-b').listTools()
        expect(forB.tools.map((tool) => tool.source)).toContain('plugin:a')
        await expect(hostToolBridge.forPlugin('plugin-b').callTool({ scope: forB.scope, source: 'plugin:a', name: 'echo', arguments: { x: 1 } }))
            .resolves.toEqual([{ type: 'text', text: 'plugin:a:{"x":1}' }])
        await expect(hostToolBridge.forPlugin('plugin-b').callTool({ scope: forB.scope, source: remote.url, name: 'lookup', arguments: { q: 'b' } }))
            .resolves.toEqual([{ type: 'text', text: 'found {"q":"b"}' }])
    })

    it('gives the Playground and the host tool calls the same values from the native client', async () => {
        const values = async () => {
            const meta = await getMCPMeta()
            const tools = await getMCPTools()
            const called = await callMCPTool('lookup', { q: 'playground' })
            const access = hostToolBridge.forPlugin('caller')
            const listed = await access.listTools()
            const hosted = await access.callTool({ scope: listed.scope, source: remote.url, name: 'lookup', arguments: { q: 'host' } })
            return { meta: meta[remote.url], tools, called, listed: listed.tools.filter((tool) => tool.source === remote.url), hosted }
        }
        state.moduleMcps = [remote.url]
        const typescript = await values()
        expect(native.commands).toEqual([])
        state.moduleMcps = []
        await initializeMCPs()
        remote.methods.length = 0

        native.on = true
        state.moduleMcps = [remote.url]
        expect(await values()).toEqual(typescript)
        expect(MCPs[remote.url]).toBeInstanceOf(NativeMCPClient)
        expect(remote.methods).toEqual([])
        expect(native.commands).toContain('native_mcp_call_tool')
    })

    it('retains a selected file permission across native and page listings until deselection', async () => {
        const entry = 'internal:fs'
        const initialize = () => createNativeMCPDispatch(new AbortController().signal)({ kind: 'mcp', entry, action: 'initialize' })
        const picker = vi.fn().mockResolvedValueOnce({ name: 'synthetic' }).mockRejectedValue(new Error('cancelled'))
        Object.defineProperty(window, 'showDirectoryPicker', { configurable: true, value: picker })
        state.moduleMcps = [entry]
        await expect(initialize()).resolves.toBe(true)
        expect(await getMCPTools()).toContainEqual(expect.objectContaining({ mcpURL: entry, name: 'fs_read_file' }))
        releaseUnselectedFileMCP()
        await expect(initialize()).resolves.toBe(true)

        state.moduleMcps = []
        releaseUnselectedFileMCP()
        state.moduleMcps = [entry]
        await expect(initialize()).rejects.toThrow('Directory selection cancelled or failed')
        expect(MCPs[entry]).toBeUndefined()
    })

    it('discards a directory grant returned after deselection', async () => {
        const entered = gate()
        const release = gate()
        const entry = 'internal:fs'
        Object.defineProperty(window, 'showDirectoryPicker', { configurable: true, value: async () => {
            entered.open()
            await release.opened
            return { name: 'synthetic' }
        } })
        state.moduleMcps = [entry]
        const dispatch = createNativeMCPDispatch(new AbortController().signal)
        const opening = dispatch({ kind: 'mcp', entry, action: 'initialize' })
        await entered.opened
        state.moduleMcps = []
        releaseUnselectedFileMCP()
        release.open()
        await expect(opening).rejects.toThrow('File MCP is no longer selected')
        expect(MCPs[entry]).toBeUndefined()
    })

    it.each([
        ['port closure', 'read'],
        ['port closure', 'write'],
        ['port closure', 'close'],
        ['deselection', 'close'],
    ])('stops a file move on %s during %s', async (reason, stage) => {
        const entered = gate()
        const release = gate()
        const pause = async (step: string) => {
            if (step !== stage) return
            entered.open()
            await release.opened
        }
        const files = new Map([['source', 7]])
        let writerOpen = false
        const directory = {
            name: 'synthetic',
            async getFileHandle(name: string, { create }: { create: boolean }) {
                if (create) files.set(name, 0)
                return {
                    getFile: async () => ({
                        async arrayBuffer() {
                            await pause('read')
                            return Uint8Array.of(files.get(name)!).buffer
                        },
                    }),
                    async createWritable() {
                        writerOpen = true
                        let pending = 0
                        return {
                            async write(data: ArrayBuffer) {
                                pending = new Uint8Array(data)[0]
                                await pause('write')
                            },
                            async abort() { writerOpen = false },
                            async close() {
                                writerOpen = false
                                files.set(name, pending)
                                await pause('close')
                            },
                        }
                    },
                }
            },
            async removeEntry(name: string) { files.delete(name) },
        }
        Object.defineProperty(window, 'showDirectoryPicker', { configurable: true, value: async () => directory })
        const port = new AbortController()
        const dispatch = createNativeMCPDispatch(port.signal)
        const entry = 'internal:fs'
        state.moduleMcps = [entry]
        await dispatch({ kind: 'mcp', entry, action: 'initialize' })
        await dispatch({ kind: 'mcp', entry, action: 'list' })
        const move = dispatch({ kind: 'mcp', entry, action: 'call', name: 'fs_move_file',
            arguments: { source: 'source', destination: 'target' } })
        await entered.opened
        const next = createNativeMCPDispatch(new AbortController().signal)
        if (reason === 'deselection') {
            releaseUnselectedFileMCP([])
            await next({ kind: 'mcp', entry, action: 'initialize' })
        } else port.abort(new Error('Port closed'))
        release.open()
        await expect(move).rejects.toThrow(reason === 'deselection' ? 'File MCP is no longer selected' : 'Port closed')
        expect([...files]).toEqual(stage === 'read' ? [['source', 7]] : [['source', 7], ['target', stage === 'write' ? 0 : 7]])
        expect(writerOpen).toBe(false)
        if (reason === 'deselection') {
            await expect(next({ kind: 'mcp', entry, action: 'list' })).resolves.toContainEqual(expect.objectContaining({ name: 'fs_move_file' }))
        }
    })

    it('offers the file system source only where the folder picker exists', async () => {
        expect((await hostToolBridge.forPlugin('caller').listTools()).tools.map((tool) => tool.source)).not.toContain('internal:fs')
        Object.defineProperty(window, 'showDirectoryPicker', { configurable: true, value: vi.fn() })
        expect((await hostToolBridge.forPlugin('caller').listTools()).tools.map((tool) => tool.source)).toContain('internal:fs')
    })

    it('prevents a late RisuAccess approval from renaming a module after port closure', async () => {
        const entered = gate()
        const release = gate()
        vi.mocked(alertConfirm).mockImplementationOnce(async () => {
            entered.open()
            await release.opened
            return true
        })
        const port = new AbortController()
        const dispatch = createNativeMCPDispatch(port.signal)
        const entry = 'internal:risuai'
        await dispatch({ kind: 'mcp', entry, action: 'initialize' })
        await dispatch({ kind: 'mcp', entry, action: 'list' })
        const rename = dispatch({ kind: 'mcp', entry, action: 'call', name: 'risu-set-module-info',
            arguments: { id: 'module-a', data: { name: 'Renamed' } } })
        await entered.opened
        port.abort(new Error('Port closed'))
        release.open()
        await expect(rename).rejects.toThrow('Port closed')
        expect(DBState.db.modules[0].name).toBe('Module A')
    })

    it('keeps the host confirmation of internal:risuai writes', async () => {
        const access = hostToolBridge.forPlugin('caller')
        const { scope } = await access.listTools()

        await expect(access.callTool({ scope, source: 'internal:risuai', name: 'risu-set-module-info', arguments: { id: 'module-a', data: { name: 'Renamed' } } }))
            .resolves.toEqual([{ type: 'text', text: 'Access denied by user.' }])
        expect(alertConfirm).toHaveBeenCalledTimes(1)
        expect(DBState.db.modules[0].name).toBe('Module A')
        const rolled = await access.callTool({ scope, source: 'internal:dice', name: 'rollDice', arguments: { notation: '1d6' } })
        expect(rolled).toHaveLength(1)
    })

    it('lists the tools while a generation waits on a remote tool call, without dropping its reply', async () => {
        state.moduleMcps = [remote.url]
        const held = gate()
        remote.held = held.opened
        const generation = callMCPTool('lookup', { q: 'held' })
        await vi.waitFor(() => expect(remote.methods).toContain('tools/call'))
        const client = MCPs[remote.url]

        const listed = await hostToolBridge.forPlugin('caller').listTools()
        expect(listed.tools.filter((tool) => tool.source === remote.url).map((tool) => tool.name)).toEqual(['lookup'])
        expect(MCPs[remote.url]).toBe(client)
        held.open()

        await expect(generation).resolves.toEqual([{ type: 'text', text: 'found {"q":"held"}' }])
        expect(remote.methods.filter((method) => method === 'initialize')).toHaveLength(1)
    })

    it('returns the reply of a call whose MCP a listing for another module set removed', async () => {
        state.moduleMcps = [remote.url]
        const held = gate()
        remote.held = held.opened
        const generation = callMCPTool('lookup', { q: 'moved' })
        await vi.waitFor(() => expect(remote.methods).toContain('tools/call'))

        state.moduleMcps = []
        const listed = await hostToolBridge.forPlugin('caller').listTools()
        expect(listed.tools.map((tool) => tool.source)).not.toContain(remote.url)
        expect(MCPs[remote.url]).toBeUndefined()
        held.open()

        await expect(generation).resolves.toEqual([{ type: 'text', text: 'found {"q":"moved"}' }])
    })

    it('applies an internal:risuai write the user confirms after a listing taken while it waited', async () => {
        const confirmation = gate()
        vi.mocked(alertConfirm).mockImplementation(async () => {
            await confirmation.opened
            return true
        })
        const generation = callMCPTool('risu-set-module-info', { id: 'module-a', data: { name: 'Renamed' } })
        await vi.waitFor(() => expect(alertConfirm).toHaveBeenCalledTimes(1))

        const listed = await hostToolBridge.forPlugin('caller').listTools()
        expect(listed.tools.some((tool) => tool.source === 'internal:risuai' && tool.name === 'risu-set-module-info')).toBe(true)
        confirmation.open()

        await generation
        expect(DBState.db.modules[0].name).toBe('Renamed')
        expect(alertConfirm).toHaveBeenCalledTimes(1)
    })
})
