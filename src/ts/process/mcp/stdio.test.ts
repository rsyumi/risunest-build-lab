import { beforeEach, describe, expect, it, vi } from 'vitest'

const mocks = vi.hoisted(() => ({
    configured: [] as string[],
    input: vi.fn(),
    confirm: vi.fn(),
    error: vi.fn(),
    database: { modules: [] as Array<{ mcp: { url: string } }> },
    desktop: true,
}))
vi.mock('@tauri-apps/api/core', async () => (await import('src/ts/globalApi.testSupport')).tauriCoreModule())
vi.mock(import('src/ts/globalApi.svelte'), () => ({ fetchNative: vi.fn(), openURL: vi.fn() }))
vi.mock('src/ts/storage/database.svelte', () => ({ getDatabase: () => mocks.database, getCurrentChat: vi.fn() }))
vi.mock('src/ts/stores.svelte', () => ({ DBState: { db: {} } }))
vi.mock('../modules', () => ({ getModuleMcps: () => [...mocks.configured] }))
vi.mock('src/ts/alert', () => ({ alertError: mocks.error, alertInput: mocks.input, alertConfirm: mocks.confirm, alertNormal: vi.fn() }))
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule(() => ({ runtime: mocks.desktop ? 'tauri' : 'web', os: 'windows' })))
vi.mock('./pluginmcp', () => ({ registeredCustomPluginMCPs: new Map() }))
// The app build answers this module with its sibling.
vi.mock('./remoteClient', () => import('./remoteClient.native'))

const serverInfo = { serverInfo: { name: 'Synthetic MCP', version: '1' } }

async function nativePage() {
    const { invoke } = await import('@tauri-apps/api/core')
    const mcp = await import('./mcp')
    mcp.MCPs['internal:risuai'] = { checkHandshake: async () => ({}) } as never
    return { ...mcp, invoke: vi.mocked(invoke) }
}

/** An app core that opens every client it is asked for. */
function serveClients(invoke: Awaited<ReturnType<typeof nativePage>>['invoke'], onOpen = () => {}) {
    invoke.mockImplementation(async (command: string, data?: unknown) => {
        switch (command) {
            case 'native_mcp_order': return (data as Record<string, unknown>).selected
            case 'native_mcp_open':
                onOpen()
                return { state: 'opened', instance: 1 }
            case 'native_mcp_connect': return { state: 'returned', value: serverInfo, serverInfo }
            case 'native_mcp_page_next': return { state: 'closed' }
            default: throw new Error(command)
        }
    })
}

async function sendApproval(entry: string, answer: (value: unknown) => void) {
    const { invoke } = await import('@tauri-apps/api/core')
    const { serveNativeMcpPage } = await import('./nativeMcp')
    let close!: () => void
    let requested = false
    const closed = new Promise<void>(resolve => { close = resolve })
    vi.mocked(invoke).mockImplementation(async (command: string, data?: unknown) => {
        const args = data as Record<string, unknown>
        if (command === 'native_mcp_page_next') {
            const id = args.after as number + 1
            if (!requested) {
                requested = true
                return { state: 'requests', through: id, requests: [{ kind: 'approveStdio', entry, id }] }
            }
            await closed
            return { state: 'closed' }
        }
        if (command === 'native_mcp_page_answer') {
            answer(args.answer)
            close()
            return
        }
        throw new Error(command)
    })
    serveNativeMcpPage()
}

describe('local MCP servers of the desktop app', () => {
    beforeEach(() => {
        vi.resetModules()
        vi.clearAllMocks()
        localStorage.removeItem('mcpStdioApprovals')
        mocks.configured = []
        mocks.database.modules = []
        mocks.desktop = true
        mocks.confirm.mockResolvedValue(false)
    })

    it('registers the native selection before opening clients and keeps the returned order', async () => {
        const { invoke, getMCPTools } = await nativePage()
        const remote = 'https://synthetic.invalid/mcp'
        const entry = 'stdio:{"command":"node","args":["local.js"]}'
        mocks.configured = [remote]
        const registrations: unknown[] = []
        let firstSelection: unknown
        invoke.mockImplementation(async (command: string, data?: unknown) => {
            const args = data as Record<string, unknown>
            switch (command) {
                case 'native_mcp_order':
                    registrations.push(args)
                    return [entry, remote, 'internal:risuai']
                case 'native_mcp_open':
                    if (args.entry === remote) firstSelection = registrations.at(-1)
                    return { state: 'opened', instance: args.entry === remote ? 1 : 2 }
                case 'native_mcp_page_next': return { state: 'closed' }
                case 'native_mcp_connect': return { state: 'returned' }
                case 'native_mcp_list_tools': return { state: 'returned', value: [{ name: 'lookup' }] }
                default: throw new Error(command)
            }
        })
        const tools = await getMCPTools([entry])
        const selection = { selected: [remote, entry, 'internal:risuai'], callOnly: ['internal:risuai'] }
        expect(firstSelection, 'native selection at first open').toEqual(selection)
        expect(registrations).toEqual([selection])
        expect(tools.map(tool => tool.mcpURL)).toEqual([entry, remote])
    })

    it('does not replace newer page clients after a slow native listing', async () => {
        const { invoke, getMCPMeta, MCPs } = await nativePage()
        const slow = 'https://slow.invalid/mcp'
        const current = 'stdio:{"command":"node","args":["current.js"]}'
        let resume!: () => void
        const pending = new Promise<void>(resolve => { resume = resolve })
        let waiting = false
        invoke.mockImplementation(async (command: string, data?: unknown) => {
            const args = data as Record<string, unknown>
            switch (command) {
                case 'native_mcp_order': return args.selected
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
        await expect(first).rejects.toThrow('MCP client changed')
        expect(Object.keys(MCPs), 'clients after late native listing').toEqual([current])
    })

    it('authorizes the exact native stdio registration before exposing tools', async () => {
        const { invoke, getMCPTools, MCPs } = await nativePage()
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
                case 'native_mcp_order': return args.selected
                case 'native_mcp_list_tools': return { state: 'returned', value: [tool] }
                case 'native_mcp_call_tool': return { state: 'gone' }
                default: throw new Error(command)
            }
        })
        try {
            await expect(getMCPTools([entry])).resolves.toEqual([{ ...tool, mcpURL: entry }])
            expect(mocks.confirm).toHaveBeenCalledExactlyOnceWith((await import('src/lang')).language.mcpStdioRegisterConfirm + '\n\n' + JSON.stringify(config, null, 2))
            expect(JSON.parse(localStorage.getItem('mcpStdioApprovals')!)).toEqual([expect.stringMatching(/^[a-f0-9]{64}$/)])
            await expect(MCPs[entry].callTool('lookup', {})).rejects.toThrow('MCP client stopped')
            expect(invoke.mock.calls.filter(([name]) => name === 'native_mcp_call_tool')).toHaveLength(1)
        } finally {
            close()
        }
    })

    it('skips denied native stdio but stops on launch failure', async () => {
        const { invoke, getMCPMeta, MCPs } = await nativePage()
        const denied = 'stdio:{"command":"node","args":["denied.js"]}'
        const failure = 'Failed to initialize stdio MCP: Could not start MCP command'
        invoke.mockImplementation(async (command: string, data?: unknown) => {
            const args = data as Record<string, unknown>
            if (command === 'native_mcp_page_next') return { state: 'closed' }
            if (command === 'native_mcp_order') return args.selected
            if (command === 'native_mcp_open') return args.entry === denied
                ? { state: 'denied' } : { state: 'failed', message: failure }
            throw new Error(command)
        })
        await expect(getMCPMeta([denied])).resolves.toEqual({})
        MCPs['internal:risuai'] = { checkHandshake: async () => ({}) } as never
        await expect(getMCPMeta(['stdio:{"command":"node","args":["failed.js"]}'])).rejects.toThrow(failure)
    })

    it('prefers the remote URL in a mixed native stdio entry', async () => {
        const { invoke, getMCPMeta } = await nativePage()
        const url = 'https://synthetic.invalid/mcp'
        const entry = `stdio:${JSON.stringify({ url, command: 'node', args: [] })}`
        const info = { serverInfo: { name: 'Remote', version: '1' } }
        invoke.mockImplementation(async (command: string, data?: unknown) => {
            const args = data as Record<string, unknown>
            if (command === 'native_mcp_page_next') return { state: 'closed' }
            if (command === 'native_mcp_order') return args.selected
            if (command === 'native_mcp_open' && args.url === url && args.entry === entry) return { state: 'opened', instance: 7 }
            if (command === 'native_mcp_connect') return { state: 'returned', value: info, serverInfo: info }
            throw new Error(command)
        })
        await expect(getMCPMeta([entry])).resolves.toEqual({ [entry]: info })
        expect(mocks.confirm).not.toHaveBeenCalled()
    })

    it('does not start or register a directly entered local MCP when confirmation is declined', async () => {
        const configuration = { command: 'node', args: ['synthetic.js'], env: { PATH: '/synthetic/bin' } }
        mocks.input.mockResolvedValue(`stdio:${JSON.stringify(configuration)}`)
        const { importMCPModule, invoke } = await nativePage()
        await importMCPModule()
        expect(invoke).not.toHaveBeenCalled()
        expect(mocks.confirm).toHaveBeenCalledOnce()
        expect(mocks.confirm.mock.calls[0][0]).toContain(JSON.stringify(configuration, null, 2))
        expect(mocks.database.modules).toEqual([])
    })

    it('confirms before starting a directly registered MCP and does not ask again on initialization', async () => {
        const configuration = { command: 'node', args: ['synthetic.js'] }
        const url = `stdio:${JSON.stringify(configuration)}`
        mocks.input.mockResolvedValue(url)
        mocks.confirm.mockResolvedValue(true)
        const { importMCPModule, invoke } = await nativePage()
        let confirmedAtOpen: boolean | undefined
        serveClients(invoke, () => { confirmedAtOpen = mocks.confirm.mock.calls.length === 1 })
        await importMCPModule()
        expect(mocks.error).not.toHaveBeenCalled()
        expect(confirmedAtOpen).toBe(true)
        expect(mocks.database.modules).toEqual([expect.objectContaining({ mcp: { url } })])

        let reply: unknown
        await sendApproval(url, value => { reply = value })
        await vi.waitFor(() => expect(reply).toBe('true'))
        expect(mocks.confirm).toHaveBeenCalledOnce()
    })

    it('drops the approval of a confirmed local MCP that could not be added', async () => {
        mocks.input.mockResolvedValue('stdio:{"command":"node","args":["synthetic.js"]}')
        mocks.confirm.mockResolvedValue(true)
        const { importMCPModule, invoke } = await nativePage()
        invoke.mockImplementation(async (command: string, data?: unknown) => {
            if (command === 'native_mcp_order') return (data as Record<string, unknown>).selected
            if (command === 'native_mcp_open') return { state: 'failed', message: 'Synthetic start failure' }
            if (command === 'native_mcp_page_next') return { state: 'closed' }
            throw new Error(command)
        })
        await importMCPModule()
        expect(mocks.confirm).toHaveBeenCalledOnce()
        expect(mocks.database.modules).toEqual([])
        expect(localStorage.getItem('mcpStdioApprovals')).toBeNull()
    })

    it.each(['https://synthetic.invalid/mcp', 'stdio:{"url":"https://synthetic.invalid/mcp"}'])('registers %s without a local process confirmation', async url => {
        mocks.input.mockResolvedValue(url)
        const { importMCPModule, invoke } = await nativePage()
        serveClients(invoke)
        await importMCPModule()
        expect(mocks.confirm).not.toHaveBeenCalled()
        expect(mocks.error).not.toHaveBeenCalled()
        expect(mocks.database.modules).toEqual([expect.objectContaining({ mcp: { url } })])
    })

    it('keeps direct local MCP registration unavailable outside desktop', async () => {
        mocks.desktop = false
        mocks.input.mockResolvedValue('stdio:{"command":"node","args":["synthetic.js"]}')
        const { importMCPModule } = await import('./mcp')
        await importMCPModule()
        expect(mocks.confirm).not.toHaveBeenCalled()
        expect(mocks.database.modules).toEqual([])
        expect(mocks.error).toHaveBeenCalledWith(expect.objectContaining({ message: (await import('src/lang')).language.mcpDesktopOnly }))
    })

    it('rejects local MCP runtime initialization outside desktop with localized copy', async () => {
        mocks.desktop = false
        const { getMCPMeta, MCPs } = await import('./mcp')
        MCPs['internal:risuai'] = { checkHandshake: async () => ({}) } as never
        await expect(getMCPMeta(['stdio:{"command":"node","args":[]}'])).rejects.toThrow((await import('src/lang')).language.mcpDesktopOnly)
    })

    it('requires local approval for a module arriving in the working set and remembers a decline for this session', async () => {
        await nativePage()
        for (let request = 0; request < 2; request++) {
            let reply: unknown
            await sendApproval('stdio:{"command":"node","args":["remote.js"]}', value => { reply = value })
            await vi.waitFor(() => expect(reply).toBe('false'))
        }
        expect(mocks.confirm).toHaveBeenCalledOnce()
    })
})
