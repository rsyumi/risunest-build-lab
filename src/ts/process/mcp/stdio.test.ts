import { beforeEach, describe, expect, it, vi } from 'vitest'

const mocks = vi.hoisted(() => ({
    configured: [] as string[],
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
vi.mock('./risuaccess', () => ({ RisuAccessClient: class {
    async checkHandshake() {}
    async getToolList() { return [] }
} }))
vi.mock('./pluginmcp', () => ({ registeredCustomPluginMCPs: new Map() }))
// The app build answers this module with its sibling.
vi.mock('./remoteClient', () => import('./remoteClient.native'))

const serverInfo = { serverInfo: { name: 'Synthetic MCP', version: '1' } }

async function nativePage() {
    const { invoke } = await import('@tauri-apps/api/core')
    const mcp = await import('./mcp')
    return { ...mcp, invoke: vi.mocked(invoke) }
}

/** An app core that opens every client it is asked for. */
function serveClients(invoke: Awaited<ReturnType<typeof nativePage>>['invoke'], onOpen = () => {}) {
    invoke.mockImplementation(async (command: string) => {
        switch (command) {
            case 'native_mcp_order': return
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
                case 'native_mcp_order': return
                case 'native_mcp_list_tools': return { state: 'returned', value: [tool] }
                case 'native_mcp_call_tool': return { state: 'gone' }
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
        } finally {
            close()
        }
    })

    it('skips denied native stdio but stops on launch failure', async () => {
        const { invoke, getMCPMeta } = await nativePage()
        const denied = 'stdio:{"command":"node","args":["denied.js"]}'
        const failure = 'Failed to initialize stdio MCP: Could not start MCP command'
        invoke.mockImplementation(async (command: string) => {
            if (command === 'native_mcp_page_next') return { state: 'closed' }
            if (command === 'native_mcp_order') return
            if (command === 'native_mcp_open') return { state: 'failed', message: failure }
            throw new Error(command)
        })
        await expect(getMCPMeta([denied])).resolves.toEqual({})
        expect(invoke).not.toHaveBeenCalledWith('native_mcp_open', expect.anything())
        mocks.confirm.mockResolvedValue(true)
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
            if (command === 'native_mcp_order') return
            if (command === 'native_mcp_open' && args.url === url && args.entry === entry) return { state: 'opened', instance: 7 }
            if (command === 'native_mcp_connect') return { state: 'returned', value: info, serverInfo: info }
            throw new Error(command)
        })
        await expect(getMCPMeta([entry])).resolves.toEqual({ [entry]: info })
        expect(invoke, 'the user who adds a server can log in').toHaveBeenCalledWith('native_mcp_connect', { instance: 7, login: true })
        expect(mocks.confirm).not.toHaveBeenCalled()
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
        invoke.mockImplementation(async (command: string) => {
            if (command === 'native_mcp_order') return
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
        const { getMCPMeta } = await import('./mcp')
        await expect(getMCPMeta(['stdio:{"command":"node","args":[]}'])).rejects.toThrow((await import('src/lang')).language.mcpDesktopOnly)
    })

    it('leaves out a local server that does not start and uses it once it does', async () => {
        const url = 'stdio:{"command":"node","args":["synthetic.js"]}'
        mocks.confirm.mockResolvedValue(true)
        vi.spyOn(console, 'error').mockImplementation(() => undefined)
        const { invoke, getTools, getMCPMeta, MCPs } = await nativePage()
        MCPs['internal:dice'] = { checkHandshake: async () => ({}), getToolList: async () => [{ name: 'other' }], destroy() {} } as never
        mocks.configured = ['internal:dice', url]
        let starts = false
        invoke.mockImplementation(async (command: string) => {
            switch (command) {
                case 'native_mcp_order': return
                case 'native_mcp_open': return starts ? { state: 'opened', instance: 1 } : { state: 'failed', message: 'Synthetic start failure' }
                case 'native_mcp_connect': return { state: 'returned', value: serverInfo, serverInfo }
                case 'native_mcp_list_tools': return { state: 'returned', value: [{ name: 'local' }] }
                case 'native_mcp_page_next': return { state: 'closed' }
                default: throw new Error(command)
            }
        })
        await expect(getMCPMeta([url])).rejects.toThrow('Synthetic start failure')
        expect((await getTools()).map(tool => tool.name)).toEqual(['other'])

        starts = true
        expect((await getTools()).map(tool => tool.name)).toEqual(['other', 'local'])
    })

    it('requires local approval for a module arriving in the working set and remembers a decline for this session', async () => {
        mocks.configured = ['stdio:{"command":"node","args":["remote.js"]}']
        const { invoke, initializeMCPs } = await nativePage()
        invoke.mockImplementation(async (command: string) => {
            if (command !== 'native_mcp_order') throw new Error(command)
        })
        await initializeMCPs()
        for (let request = 0; request < 2; request++) {
            let reply: unknown
            await sendApproval('stdio:{"command":"node","args":["remote.js"]}', value => { reply = value })
            await vi.waitFor(() => expect(reply).toBe('false'))
        }
        expect(mocks.confirm).toHaveBeenCalledOnce()
    })
})
