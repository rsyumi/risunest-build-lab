import { beforeEach, describe, expect, it, vi } from 'vitest'
import { spawnMCPProcess, writeMCPMessage } from './stdio'

const mocks = vi.hoisted(() => ({
    configured: [] as string[],
    stdout: undefined as undefined | ((line: string) => void),
    events: {} as Partial<Record<'close' | 'error', () => void>>,
    write: vi.fn(),
    spawn: vi.fn(),
    create: vi.fn(),
    input: vi.fn(),
    confirm: vi.fn(),
    error: vi.fn(),
    database: { modules: [] as Array<{ name?: string, mcp: { url: string } }> },
    desktop: true,
}))
vi.mock('@tauri-apps/api/core', async () => (await import('src/ts/globalApi.testSupport')).tauriCoreModule())
vi.mock(import('src/ts/globalApi.svelte'), () => ({ fetchNative: vi.fn(), openURL: vi.fn() }))
vi.mock('src/ts/storage/database.svelte', () => ({ getDatabase: () => mocks.database, getCurrentChat: vi.fn() }))
vi.mock('src/ts/stores.svelte', async () => ({
    DBState: { db: {} },
    alertStore: (await import('svelte/store')).writable({ type: 'none', msg: '' }),
}))
vi.mock('../modules', () => ({ getModuleMcps: () => [...mocks.configured] }))
vi.mock('src/ts/alert', () => ({ alertError: mocks.error, alertInput: mocks.input, alertConfirm: mocks.confirm, alertNormal: vi.fn(), alertToast: vi.fn() }))
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule(() => ({ runtime: mocks.desktop ? 'tauri' : 'web', os: 'windows' })))
vi.mock('src/ts/util', () => ({ sleep: (ms: number) => new Promise(resolve => setTimeout(resolve, ms)) }))
vi.mock('./risuaccess', () => ({ RisuAccessClient: class {
    async checkHandshake() {}
    async getToolList() { return [] }
} }))
vi.mock('./pluginmcp', () => ({ registeredCustomPluginMCPs: new Map() }))
vi.mock('@tauri-apps/plugin-shell', () => ({ Command: { create: mocks.create } }))
vi.mock('./mcplib', () => ({
    MCPLoginRequiredError: class extends Error { constructor() { super('The MCP server requires a login') } },
    MCPClient: class {
        serverInfo = { serverInfo: { name: 'Synthetic MCP', version: '1' } }
        customTransport?: { send(message: unknown): Promise<void> }
        initialized = false
        onDestroy?: () => void
        async checkHandshake() {
            await this.customTransport?.send({ jsonrpc: '2.0', id: 'init', method: 'initialize' })
            this.initialized = true
            return {}
        }
        async getToolList() { return [{ name: 'local' }] }
        destroy() { this.onDestroy?.() }
    },
}))

async function nativePage() {
    localStorage.setItem('risuNestNativeOllamaGeneration', 'true')
    const { invoke } = await import('@tauri-apps/api/core')
    const mcp = await import('./mcp')
    return { ...mcp, invoke: vi.mocked(invoke) }
}

async function sendApproval(entry: string, answer: (value: unknown) => void, release?: () => void) {
    const { invoke } = await import('@tauri-apps/api/core')
    const { serveNativeMcpPage } = await import('./nativeMcp')
    let close!: () => void
    const closed = new Promise<void>(resolve => { close = resolve })
    vi.mocked(invoke).mockImplementation(async (command: string, data?: unknown) => {
        const args = data as Record<string, unknown>
        if (command === 'native_mcp_page_next') {
            if (args.after === 0) return { state: 'requests', through: 1, requests: [{ kind: 'approveStdio', entry, id: 1 }] }
            await closed
            return { state: 'closed' }
        }
        if (command === 'native_mcp_page_answer') {
            answer(args.answer)
            close()
            return
        }
        if (command === 'native_mcp_close' && args.entry === entry) return release?.()
        throw new Error(command)
    })
    serveNativeMcpPage()
}

describe('desktop MCP stdio framing', () => {
    beforeEach(() => {
        vi.resetModules()
        vi.clearAllMocks()
        localStorage.removeItem('mcpStdioApprovals')
        localStorage.removeItem('risuNestNativeOllamaGeneration')
        mocks.stdout = undefined
        mocks.configured = []
        mocks.database.modules = []
        mocks.desktop = true
        mocks.confirm.mockResolvedValue(false)
        mocks.create.mockImplementation(() => {
            const events: typeof mocks.events = {}
            mocks.events = events
            return {
                on: (event: 'close' | 'error', listener: () => void) => { events[event] = listener },
                stdout: { on: (_event: string, listener: (line: string) => void) => { mocks.stdout = listener } },
                spawn: mocks.spawn,
            }
        })
        mocks.spawn.mockResolvedValue({ write: mocks.write, kill: vi.fn() })
    })

    it('registers the native selection before opening clients and lists their tools in the order of the modules', async () => {
        const { invoke, getMCPTools } = await nativePage()
        const remote = 'https://synthetic.invalid/mcp'
        const entry = 'stdio:{"command":"node","args":["local.js"]}'
        mocks.configured = [remote, entry]
        mocks.confirm.mockResolvedValue(true)
        const registrations: unknown[] = []
        let firstSelection: unknown
        invoke.mockImplementation(async (command: string, data?: unknown) => {
            const args = data as Record<string, unknown>
            switch (command) {
                case 'native_mcp_order':
                    registrations.push(args)
                    return
                case 'native_mcp_open':
                    if (args.entry === remote) firstSelection = registrations.at(-1)
                    return { state: 'opened', instance: args.entry === remote ? 1 : 2 }
                case 'native_mcp_page_next': return { state: 'closed' }
                case 'native_mcp_connect': return { state: 'returned' }
                case 'native_mcp_list_tools': return { state: 'returned', value: [{ name: 'lookup' }] }
                default: throw new Error(command)
            }
        })
        const tools = await getMCPTools()
        const selection = { selected: [remote, entry, 'internal:risuai'] }
        expect(firstSelection, 'native selection at first open').toEqual(selection)
        expect(registrations).toEqual([selection])
        expect(tools.map(tool => tool.mcpURL)).toEqual([remote, entry])
        expect(invoke, 'a message asked for a login').toHaveBeenCalledWith('native_mcp_connect', { instance: 1, login: false })
    })

    it('does not replace newer page clients after a slow native listing', async () => {
        const { invoke, getMCPMeta, MCPs } = await nativePage()
        const slow = 'https://slow.invalid/mcp'
        const current = 'stdio:{"command":"node","args":["current.js"]}'
        mocks.confirm.mockResolvedValue(true)
        let resume!: () => void
        const pending = new Promise<void>(resolve => { resume = resolve })
        let waiting = false
        invoke.mockImplementation(async (command: string, data?: unknown) => {
            const args = data as Record<string, unknown>
            switch (command) {
                case 'native_mcp_order': return
                case 'native_mcp_open': return { state: 'opened', instance: args.entry === slow ? 1 : 2 }
                case 'native_mcp_page_next': return { state: 'closed' }
                case 'native_mcp_connect':
                    if (args.instance === 1) {
                        waiting = true
                        await pending
                    }
                    return { state: 'returned' }
                default: throw new Error(command)
            }
        })
        const first = getMCPMeta([slow])
        try {
            await vi.waitFor(() => expect(waiting).toBe(true))
            await getMCPMeta([current])
        } finally {
            resume()
        }
        await expect(first).resolves.toEqual({})
        expect(Object.keys(MCPs), 'clients after late native listing').toEqual([current])
    })

    it('authorizes the exact native stdio registration before exposing tools', async () => {
        const { invoke, getMCPTools, getMCPMeta, MCPs } = await nativePage()
        const config = { command: 'node', args: 'synthetic.js', env: { B: 'two', A: 'one' } }
        const entry = `stdio:${JSON.stringify(config)}`
        const tool = { name: 'lookup', description: 'Lookup', inputSchema: { type: 'object' } }
        mocks.confirm.mockResolvedValue(true)
        let subscriber: unknown
        let reply: unknown
        let close!: () => void
        const closed = new Promise<void>(resolve => { close = resolve })
        invoke.mockImplementation(async (command: string, data?: unknown) => {
            const args = data as Record<string, unknown>
            switch (command) {
                case 'native_mcp_page_next':
                    if (args.after === 0) {
                        subscriber = args.consumer
                        return { state: 'requests', through: 1, requests: [{ kind: 'approveStdio', entry, id: 1 }] }
                    }
                    await closed
                    return { state: 'closed' }
                case 'native_mcp_page_answer':
                    reply = args
                    return
                case 'native_mcp_open':
                    if (!subscriber || args.consumer !== subscriber || args.entry !== entry || args.url !== '') throw new Error('Missing stdio subscriber')
                    await vi.waitFor(() => expect(reply).toEqual({ consumer: subscriber, id: 1, answer: 'true' }))
                    return { state: 'opened', instance: 9 }
                case 'native_mcp_connect': return { state: 'returned', serverInfo: { serverInfo: { name: 'Local' } } }
                case 'native_mcp_order': return
                case 'native_mcp_list_tools': return { state: 'returned', value: [tool] }
                case 'native_mcp_call_tool': return { state: 'gone' }
                case 'native_mcp_close': return
                default: throw new Error(command)
            }
        })
        try {
            mocks.configured = [entry]
            await expect(getMCPTools()).resolves.toEqual([{ ...tool, mcpURL: entry }])
            expect(mocks.confirm).toHaveBeenCalledExactlyOnceWith((await import('src/lang')).language.mcpStdioRegisterConfirm + '\n\n' + JSON.stringify(config, null, 2))
            expect(JSON.parse(localStorage.getItem('mcpStdioApprovals')!)).toEqual([expect.stringMatching(/^[a-f0-9]{64}$/)])
            await expect(MCPs[entry].callTool('lookup', {})).resolves.toEqual([{ type: 'text', text: 'Error calling lookup: Error: MCP client stopped' }])
            expect(invoke.mock.calls.filter(([name]) => name === 'native_mcp_call_tool')).toHaveLength(1)
            expect(mocks.create).not.toHaveBeenCalled()

            localStorage.setItem('risuNestNativeOllamaGeneration', 'false')
            mocks.write.mockImplementation(async (line: string) => {
                const message = JSON.parse(line)
                if (message.method === 'ping') mocks.stdout?.(JSON.stringify({ jsonrpc: '2.0', id: message.id, result: {} }))
            })
            await expect(getMCPMeta([entry])).resolves.toEqual({ [entry]: { serverInfo: { name: 'Synthetic MCP', version: '1' } } })
            expect(invoke).toHaveBeenCalledWith('native_mcp_close', { entry })
            expect(mocks.create).toHaveBeenCalledWith('node', [config.args], { env: config.env, encoding: 'utf-8' })
            expect(mocks.confirm).toHaveBeenCalledOnce()
        } finally {
            close()
        }
    })

    it('transfers the local client between the page and Send without overlapping children', async () => {
        const { getMCPMeta, MCPs } = await nativePage()
        const entry = 'stdio:{"command":"node","args":["handoff.js"]}'
        localStorage.setItem('risuNestNativeOllamaGeneration', 'false')
        let shellLive = false
        let nativeLive = false
        let overlap: boolean | undefined
        mocks.confirm.mockResolvedValue(true)
        mocks.spawn.mockImplementation(async () => {
            if (nativeLive || shellLive) throw new Error('overlapping children')
            shellLive = true
            return { write: mocks.write, kill: async () => { shellLive = false } }
        })
        mocks.write.mockImplementation(async (line: string) => {
            const message = JSON.parse(line)
            if (message.method === 'ping') mocks.stdout?.(JSON.stringify({ jsonrpc: '2.0', id: message.id, result: {} }))
        })
        await getMCPMeta([entry])
        expect(shellLive).toBe(true)
        localStorage.setItem('risuNestNativeOllamaGeneration', 'true')
        await sendApproval(entry, value => {
            overlap = shellLive
            nativeLive = value === 'true'
        }, () => { nativeLive = false })
        await vi.waitFor(() => expect(nativeLive).toBe(true))
        expect(overlap, 'old shell still live at native approval').toBe(false)
        expect(MCPs[entry]).toBeUndefined()

        localStorage.setItem('risuNestNativeOllamaGeneration', 'false')
        await getMCPMeta([entry])
        expect(nativeLive).toBe(false)
        expect(shellLive).toBe(true)
        expect(mocks.confirm).toHaveBeenCalledOnce()
    })

    async function pageShell() {
        const { getMCPMeta, MCPs } = await import('./mcp')
        const { MCPClient } = await vi.importActual<typeof import('./mcplib')>('./mcplib')
        const entry = 'stdio:{"command":"node","args":["local.js"]}'
        mocks.confirm.mockResolvedValue(true)
        mocks.write.mockImplementation(async (line: string) => {
            const { method, id } = JSON.parse(line)
            if (method === 'ping') mocks.stdout?.(JSON.stringify({ jsonrpc: '2.0', id, result: {} }))
        })
        const start = async () => {
            await getMCPMeta([entry])
            const client = new MCPClient(entry)
            client.customTransport = (MCPs[entry] as InstanceType<typeof MCPClient>).customTransport
            return client
        }
        return { entry, MCPs, start }
    }

    it('rejects an exit during page spawn', async () => {
        const { start, MCPs, entry } = await pageShell()
        mocks.spawn.mockImplementationOnce(async () => {
            mocks.events.close?.()
            return { write: mocks.write, kill: vi.fn() }
        })
        await expect(start(), 'early page exit').rejects.toThrow('MCP client stopped')
        expect(MCPs[entry]).toBeUndefined()
        expect(mocks.write).not.toHaveBeenCalled()
    })

    it.each(['close', 'error'] as const)('ends a pending page request on %s', async event => {
        const { start, MCPs, entry } = await pageShell()
        const client = await start()
        const previous = mocks.events
        mocks.write.mockImplementationOnce(async () => { previous[event]?.() })
        let failure: unknown
        const request = client.request('tools/list').catch(error => { failure = error })
        await vi.waitFor(() => expect(String(failure), 'lost page request').toContain('MCP client stopped'))
        await request
        expect(MCPs[entry]).toBeUndefined()
        await start()
        const replacement = MCPs[entry]
        previous.close?.()
        expect(MCPs[entry]).toBe(replacement)
    })

    it('rejects an ordinary failed page write', async () => {
        const { start } = await pageShell()
        const client = await start()
        mocks.write.mockRejectedValueOnce(new Error('synthetic private detail'))
        let failure: unknown
        const request = client.request('tools/call').catch(error => { failure = error })
        await vi.waitFor(() => expect(String(failure), 'failed page write').toBe('Error: Failed to send stdio MCP request'))
        await request
    })

    it('settles a pending page handshake when Send takes over', async () => {
        const { getMCPMeta, MCPs } = await nativePage()
        const entry = 'stdio:{"command":"node","args":["slow.js"]}'
        localStorage.setItem('risuNestNativeOllamaGeneration', 'false')
        const { MCPClient } = await vi.importActual<typeof import('./mcplib')>('./mcplib')
        const { MCPClient: fixture } = await import('./mcplib')
        vi.spyOn(fixture.prototype, 'checkHandshake').mockImplementationOnce(function (this: InstanceType<typeof MCPClient>) {
            const client = new MCPClient(entry)
            client.customTransport = this.customTransport
            return client.checkHandshake()
        })
        mocks.confirm.mockResolvedValue(true)
        let waiting = false
        mocks.write.mockImplementation(async (line: string) => {
            const message = JSON.parse(line)
            if (message.method === 'ping') mocks.stdout?.(JSON.stringify({ jsonrpc: '2.0', id: message.id, result: {} }))
            if (message.method === 'initialize') waiting = true
        })
        let failure: unknown
        const listing = getMCPMeta([entry]).catch(error => { failure = error })
        await vi.waitFor(() => expect(waiting).toBe(true))
        localStorage.setItem('risuNestNativeOllamaGeneration', 'true')
        let reply: unknown
        await sendApproval(entry, value => { reply = value })
        await vi.waitFor(() => expect(reply).toBe('true'))
        await vi.waitFor(() => expect(String(failure), 'pending page handshake').toContain('MCP client stopped'))
        await listing
        expect(MCPs[entry]).toBeUndefined()
    })

    it('refuses a pending native launch after switching off', async () => {
        await nativePage()
        mocks.confirm.mockImplementationOnce(async () => {
            localStorage.setItem('risuNestNativeOllamaGeneration', 'false')
            return true
        })
        let reply: unknown
        await sendApproval('stdio:{"command":"node","args":["pending.js"]}', value => { reply = value })
        await vi.waitFor(() => expect(reply).toBeDefined())
        expect(reply, 'stale native approval').toBeNull()
        expect(mocks.create).not.toHaveBeenCalled()
    })

    it('skips denied native stdio but stops on launch failure', async () => {
        const { invoke, getMCPMeta, MCPs } = await nativePage()
        const denied = 'stdio:{"command":"node","args":["denied.js"]}'
        const failure = 'Failed to initialize stdio MCP: Could not start MCP command'
        invoke.mockImplementation(async (command: string, data?: unknown) => {
            const args = data as Record<string, unknown>
            if (command === 'native_mcp_page_next') return { state: 'closed' }
            if (command === 'native_mcp_order') return
            if (command === 'native_mcp_open') return { state: 'failed', message: failure }
            throw new Error(command)
        })
        await expect(getMCPMeta([denied])).resolves.toEqual({})
        expect(invoke).not.toHaveBeenCalledWith('native_mcp_open', expect.anything())
        mocks.confirm.mockResolvedValue(true)
        await expect(getMCPMeta(['stdio:{"command":"node","args":["failed.js"]}'])).rejects.toThrow(failure)
        expect(mocks.create).not.toHaveBeenCalled()
    })

    it('prefers the remote URL in a mixed native stdio entry', async () => {
        const { invoke, getMCPMeta } = await nativePage()
        const url = 'https://synthetic.invalid/mcp'
        const entry = `stdio:${JSON.stringify({ url, command: 'node', args: [] })}`
        const info = { serverInfo: { name: 'Remote', version: '1' } }
        invoke.mockImplementation(async (command: string, data?: unknown) => {
            const args = data as Record<string, unknown>
            if (command === 'native_mcp_page_next') return { state: 'closed' }
            if (command === 'native_mcp_order') return
            if (command === 'native_mcp_open' && args.url === url && args.entry === entry) return { state: 'opened', instance: 7 }
            if (command === 'native_mcp_connect') return { state: 'returned', value: info, serverInfo: info }
            throw new Error(command)
        })
        await expect(getMCPMeta([entry])).resolves.toEqual({ [entry]: info })
        expect(invoke, 'the user who adds a server can log in').toHaveBeenCalledWith('native_mcp_connect', { instance: 7, login: true })
        expect(mocks.confirm).not.toHaveBeenCalled()
        expect(mocks.create).not.toHaveBeenCalled()
    })

    it('tells once which servers a native message goes without, and again after they worked', async () => {
        const { invoke } = await nativePage()
        const { serveNativeMcpPage } = await import('./nativeMcp')
        const { language } = await import('src/lang')
        const { alertToast } = await import('src/ts/alert')
        const [silent, locked] = ['https://silent.invalid/mcp', 'https://locked.invalid/mcp']
        mocks.configured = [silent, locked]
        mocks.database.modules = [{ name: 'Silent', mcp: { url: silent } }, { name: 'Locked', mcp: { url: locked } }]
        const outage = (entry: string, error: string) => ({ entry, error, retryMs: 0 })
        const down = [outage(silent, 'Error: MCP server did not answer in time'), outage(locked, 'Error: The MCP server requires a login')]
        const notices = [[down, []], [down, []], [[], [silent]], [[down[0]], []]]
        let close!: () => void
        const closed = new Promise<void>(resolve => { close = resolve })
        invoke.mockImplementation(async (command: string, data?: unknown) => {
            if (command !== 'native_mcp_page_next') throw new Error(command)
            const { after } = data as { after: number }
            const notice = notices[after]
            if (notice) return { state: 'requests', through: after + 1, requests: [{ kind: 'outages', id: after + 1, failed: notice[0], working: notice[1] }] }
            await closed
            return { state: 'closed' }
        })
        serveNativeMcpPage()
        await vi.waitFor(() => expect(vi.mocked(alertToast).mock.calls).toEqual([
            [`${language.mcpToolsUnavailable('Silent')} ${language.mcpLoginRequired('Locked')}`],
            [language.mcpToolsUnavailable('Silent')],
        ]))
        close()
    })

    it('does not start or register a directly entered local MCP when confirmation is declined', async () => {
        const configuration = { command: 'node', args: ['synthetic.js'], env: { PATH: '/synthetic/bin' } }
        mocks.input.mockResolvedValue(`stdio:${JSON.stringify(configuration)}`)
        const { importMCPModule } = await import('./mcp')
        await importMCPModule()
        expect(mocks.confirm).toHaveBeenCalledOnce()
        expect(mocks.confirm.mock.calls[0][0]).toContain(JSON.stringify(configuration, null, 2))
        expect(mocks.create).not.toHaveBeenCalled()
        expect(mocks.spawn).not.toHaveBeenCalled()
        expect(mocks.database.modules).toEqual([])
    })

    it('confirms before starting a directly registered MCP and does not ask again on initialization', async () => {
        const configuration = { command: 'node', args: ['synthetic.js'] }
        const url = `stdio:${JSON.stringify(configuration)}`
        mocks.input.mockResolvedValue(url)
        mocks.confirm.mockResolvedValue(true)
        mocks.write.mockImplementation(async (line: string) => {
            const message = JSON.parse(line)
            if (message.method === 'ping') mocks.stdout?.(JSON.stringify({ jsonrpc: '2.0', id: message.id, result: {} }))
        })
        const { importMCPModule, initializeMCPs } = await import('./mcp')
        await importMCPModule()
        expect(mocks.error).not.toHaveBeenCalled()
        expect(mocks.confirm).toHaveBeenCalledOnce()
        expect(mocks.confirm.mock.invocationCallOrder[0]).toBeLessThan(mocks.create.mock.invocationCallOrder[0])
        expect(mocks.spawn).toHaveBeenCalledOnce()
        expect(mocks.database.modules).toEqual([expect.objectContaining({ mcp: { url } })])

        mocks.configured = [url]
        await initializeMCPs()
        expect(mocks.confirm).toHaveBeenCalledOnce()
        expect(mocks.spawn).toHaveBeenCalledOnce()
    })

    it('drops the approval of a confirmed local MCP that could not be added', async () => {
        mocks.input.mockResolvedValue('stdio:{"command":"node","args":["synthetic.js"]}')
        mocks.confirm.mockResolvedValue(true)
        mocks.spawn.mockRejectedValue(new Error('Synthetic start failure'))
        const { importMCPModule } = await import('./mcp')
        await importMCPModule()
        expect(mocks.confirm).toHaveBeenCalledOnce()
        expect(mocks.database.modules).toEqual([])
        expect(localStorage.getItem('mcpStdioApprovals')).toBeNull()
    })

    it.each(['https://synthetic.invalid/mcp', 'stdio:{"url":"https://synthetic.invalid/mcp"}'])('registers %s without a local process confirmation', async url => {
        mocks.input.mockResolvedValue(url)
        const { importMCPModule } = await import('./mcp')
        await importMCPModule()
        expect(mocks.confirm).not.toHaveBeenCalled()
        expect(mocks.spawn).not.toHaveBeenCalled()
        expect(mocks.error).not.toHaveBeenCalled()
        expect(mocks.database.modules).toEqual([expect.objectContaining({ mcp: { url } })])
    })

    it('keeps direct local MCP registration unavailable outside desktop', async () => {
        mocks.desktop = false
        mocks.input.mockResolvedValue('stdio:{"command":"node","args":["synthetic.js"]}')
        const { importMCPModule } = await import('./mcp')
        await importMCPModule()
        expect(mocks.confirm).not.toHaveBeenCalled()
        expect(mocks.spawn).not.toHaveBeenCalled()
        expect(mocks.database.modules).toEqual([])
        expect(mocks.error).toHaveBeenCalledWith(expect.objectContaining({ message: (await import('src/lang')).language.mcpDesktopOnly }))
    })

    it('rejects local MCP runtime initialization outside desktop with localized copy', async () => {
        mocks.desktop = false
        const { getMCPMeta } = await import('./mcp')
        await expect(getMCPMeta(['stdio:{"command":"node","args":[]}'])).rejects.toThrow((await import('src/lang')).language.mcpDesktopOnly)
        expect(mocks.spawn).not.toHaveBeenCalled()
    })

    it('requires local approval for a module arriving in the working set and remembers a decline for this session', async () => {
        mocks.configured = ['stdio:{"command":"node","args":["remote.js"]}']
        const { initializeMCPs } = await import('./mcp')
        await initializeMCPs()
        await initializeMCPs()
        expect(mocks.confirm).toHaveBeenCalledOnce()
        expect(mocks.spawn).not.toHaveBeenCalled()
    })

    it('writes exactly one complete JSON line including messages containing newlines', async () => {
        const child = { write: vi.fn(async (_data: string) => {}) }
        const first = { jsonrpc: '2.0' as const, id: 1, method: 'ping' }
        const second = { jsonrpc: '2.0' as const, id: 2, method: 'tools/call', params: { text: 'first\nsecond\r\n한글' } }
        await writeMCPMessage(child, first)
        await writeMCPMessage(child, second)
        const wire = child.write.mock.calls.map(([line]) => line).join('')
        expect(wire.endsWith('\n')).toBe(true)
        expect(wire.split('\n').slice(0, -1).map(line => JSON.parse(line))).toEqual([first, second])
        expect(wire.split('\n')).toHaveLength(3)
    })

    it('uses the same framed writes for startup, handshake, and normal sends without changing PATH', async () => {
        const configuration = { command: 'node', args: ['synthetic.js'], env: { PATH: '/synthetic/bin' } }
        const url = `stdio:${JSON.stringify(configuration)}`
        mocks.confirm.mockResolvedValue(true)
        mocks.configured = [url]
        let unread = ''
        const received: Array<Record<string, unknown>> = []
        mocks.write.mockImplementation(async (value: string) => {
            unread += value
            while (unread.includes('\n')) {
                const newline = unread.indexOf('\n')
                const message = JSON.parse(unread.slice(0, newline))
                unread = unread.slice(newline + 1)
                received.push(message)
                if (message.method === 'ping') mocks.stdout?.(JSON.stringify({ jsonrpc: '2.0', id: message.id, result: {} }))
            }
        })
        const { initializeMCPs, MCPs } = await import('./mcp')
        await initializeMCPs()
        const normal = {
            jsonrpc: '2.0' as const, id: 'normal', method: 'tools/list', params: { text: 'one\ntwo' },
        }
        await (MCPs[url] as import('./mcplib').MCPClient).customTransport!.send(normal)
        expect(received.map(message => message.method)).toEqual(['ping', 'initialize', 'tools/list'])
        expect(unread).toBe('')
        expect(mocks.create).toHaveBeenCalledWith('node', ['synthetic.js'], { env: configuration.env, encoding: 'utf-8' })
        expect(mocks.spawn).toHaveBeenCalledOnce()
    })

    it('completes the handshake with a server that sends nothing after it', async () => {
        const { start } = await pageShell()
        const client = await start()
        mocks.write.mockImplementation(async (line: string) => {
            const { method, id } = JSON.parse(line)
            const result = method === 'initialize'
                ? { protocolVersion: '2025-03-26', capabilities: {}, serverInfo: { name: 'Local', version: '1' } } : undefined
            if (result) mocks.stdout?.(JSON.stringify({ jsonrpc: '2.0', id, result }))
        })
        let connected: unknown
        void client.handshake().then(info => { connected = info })

        await vi.waitFor(() => expect(connected).toMatchObject({ serverInfo: { name: 'Local' } }))
    })

    it('leaves out a local server that does not start and uses it once it does', async () => {
        const url = 'stdio:{"command":"node","args":["synthetic.js"]}'
        mocks.configured = [url]
        mocks.confirm.mockResolvedValue(true)
        mocks.spawn.mockRejectedValue(new Error('Synthetic start failure'))
        vi.spyOn(console, 'error').mockImplementation(() => undefined)
        const { getTools, getMCPMeta, MCPs } = await import('./mcp')
        const other = { checkHandshake: async () => ({}), getToolList: async () => [{ name: 'other' }], destroy() {} }
        MCPs['internal:dice'] = other as never
        mocks.configured = ['internal:dice', url]
        await expect(getMCPMeta([url])).rejects.toThrow('Synthetic start failure')
        expect((await getTools()).map(tool => tool.name)).toEqual(['other'])

        mocks.spawn.mockResolvedValue({ write: mocks.write, kill: vi.fn() })
        mocks.write.mockImplementation(async (line: string) => {
            mocks.stdout?.(JSON.stringify({ jsonrpc: '2.0', id: JSON.parse(line).id, result: {} }))
        })
        expect((await getTools()).map(tool => tool.name)).toEqual(['other', 'local'])
    })

    it.each(['spawn ENOENT', 'No such file or directory (os error 2)', 'The system cannot find the file specified.'])
    ('explains an unavailable executable without trying another command: %s', async detail => {
        const cause = new Error(detail)
        const spawn = vi.fn().mockRejectedValue(cause)
        await expect(spawnMCPProcess('node', spawn)).rejects.toMatchObject({
            message: expect.stringContaining('env.PATH'), cause,
        })
        expect(spawn).toHaveBeenCalledOnce()
    })

    it('preserves unrelated launch errors without calling them missing tools', async () => {
        await expect(spawnMCPProcess('node', async () => { throw new Error('Permission denied') }))
            .rejects.toThrow('Permission denied')
        await expect(spawnMCPProcess('node', async () => { throw new Error('Permission denied') }))
            .rejects.not.toThrow('env.PATH')
    })
})
