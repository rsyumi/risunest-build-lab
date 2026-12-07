import { invoke } from '@tauri-apps/api/core'
import { isTauri } from 'src/ts/platform'
import { getNativeOllamaGeneration } from 'src/ts/storage/deviceSettings'
import type { MCPClient, MCPTool, RPCToolCallContent } from './mcplib'

type ServerInfo = MCPClient['serverInfo']

type Opened = { state: 'opened', instance: number } | { state: 'declined' }

type CallReply =
    | { state: 'returned', value?: unknown, serverInfo?: ServerInfo }
    | { state: 'threw', error: string, serverInfo?: ServerInfo }
    | { state: 'failed', message: string }
    | { state: 'gone' }

type PageRequest =
    | { kind: 'openUrl', id: number, url: string }
    | { kind: 'prompt', id: number, message: string }
    | { kind: 'loadRefresh', id: number, entry: string }
    | { kind: 'storeRefresh', id: number, entry: string, record: Record<string, string> }
    | { kind: 'unhandled', id: number, error: string }

type PageBatch = { state: 'requests', requests: PageRequest[] } | { state: 'idle' } | { state: 'closed' }

const PAGE_WAIT_MS = 25_000
const errors: Record<string, new (message?: string) => Error> = {
    Error, TypeError, RangeError, SyntaxError, ReferenceError, EvalError, URIError,
}

/** Whether remote MCP entries run on the native client. */
export function nativeMcpRoute(): boolean {
    return isTauri && getNativeOllamaGeneration()
}

/** What the TypeScript client threw, rebuilt from `String(error)`. */
export function thrown(text: string): unknown {
    const match = /^([A-Za-z]*Error)(?:: ([\s\S]*))?$/.exec(text)
    if (!match) return text
    const [, name, message = ''] = match
    const Constructor = errors[name]
    return Constructor ? new Constructor(message) : new DOMException(message, name)
}

let consumer: string | undefined
let serving: Promise<void> | undefined

async function answer(id: number, value: string | null) {
    await invoke('native_mcp_page_answer', { consumer, id, answer: value })
}

async function servePageRequest(request: PageRequest): Promise<void> {
    switch (request.kind) {
        case 'openUrl': {
            const { openURL } = await import('src/ts/globalApi.svelte')
            openURL(request.url)
            return
        }
        case 'prompt': {
            const { alertInput } = await import('src/ts/alert')
            let text = ''
            try { text = await alertInput(request.message) } catch { /* The client reads a failed prompt as no input. */ }
            return answer(request.id, JSON.stringify(text ?? ''))
        }
        case 'loadRefresh': {
            const { DBState } = await import('src/ts/stores.svelte')
            const record = DBState.db.authRefreshes.find(refresh => refresh.url === request.entry)
            return answer(request.id, record === undefined ? null : JSON.stringify(record))
        }
        case 'storeRefresh': {
            const { DBState } = await import('src/ts/stores.svelte')
            DBState.db.authRefreshes.push({ url: request.entry, ...request.record } as (typeof DBState.db.authRefreshes)[number])
            return
        }
        case 'unhandled':
            void Promise.reject(thrown(request.error))
            return
    }
}

async function pumpPage(): Promise<void> {
    consumer ??= crypto.randomUUID()
    while (true) {
        const batch = await invoke<PageBatch>('native_mcp_page_next', { consumer, waitMs: PAGE_WAIT_MS })
        if (batch.state === 'closed') return
        if (batch.state !== 'requests') continue
        for (const request of batch.requests) {
            servePageRequest(request).catch(error => console.error('MCP: page request failed', error))
        }
    }
}

/** Serves the browser, the code prompt and the refresh records the native MCP clients ask this page for. */
export function serveNativeMcpPage(): void {
    serving ??= pumpPage()
        .catch(error => console.error('MCP: page requests stopped', error))
        .finally(() => { serving = undefined })
}

/** One remote entry's native client, with the methods `MCPClient` offers the rest of the app. */
export class NativeMCPClient {
    serverInfo: ServerInfo
    private destroys = 0

    constructor(private readonly entry: string, private readonly url: string, private instance: number) {}

    private async run(call: (instance: number) => Promise<CallReply>): Promise<unknown> {
        const destroys = this.destroys
        let reply = await call(this.instance)
        if (reply.state === 'gone') {
            // A call that destroy() cut off never settles, as in TypeScript, where destroy() aborts the stream it waits on.
            if (this.destroys !== destroys) return await new Promise<never>(() => {})
            // A stopped client is replaced by a new one for the same entry.
            const opened = await invoke<Opened>('native_mcp_open', { entry: this.entry, url: this.url })
            if (opened.state !== 'opened') throw new Error('MCP client stopped')
            this.instance = opened.instance
            reply = await call(this.instance)
        }
        if ('serverInfo' in reply && reply.serverInfo !== undefined) this.serverInfo = reply.serverInfo
        switch (reply.state) {
            case 'returned': return reply.value
            case 'threw': throw thrown(reply.error)
            case 'failed': throw new Error(reply.message)
            default: throw new Error('MCP client stopped')
        }
    }

    async checkHandshake(): Promise<ServerInfo> {
        return await this.run(instance => invoke<CallReply>('native_mcp_connect', { instance })) as ServerInfo
    }

    async getToolList(_dispatch?: unknown): Promise<MCPTool[]> {
        return await this.run(instance => invoke<CallReply>('native_mcp_list_tools', { instance })) as MCPTool[]
    }

    async callTool(toolName: string, args: any, _dispatch?: unknown): Promise<RPCToolCallContent[]> {
        const call = JSON.stringify({ name: toolName, arguments: args })
        return await this.run(instance => invoke<CallReply>('native_mcp_call_tool', { instance, call })) as RPCToolCallContent[]
    }

    destroy(): void {
        this.destroys += 1
        invoke('native_mcp_close', { instance: this.instance }).catch(error => console.error('MCP: close failed', error))
    }
}

/** The client of a remote entry: a native one where remote entries run natively and the native client takes the URL, else `makeClient()`. */
export async function openRemoteMCP<T>(entry: string, url: string, makeClient: () => T): Promise<NativeMCPClient | T> {
    if (!nativeMcpRoute()) return makeClient()
    const opened = await invoke<Opened>('native_mcp_open', { entry, url })
    if (opened.state !== 'opened') return makeClient()
    serveNativeMcpPage()
    return new NativeMCPClient(entry, url, opened.instance)
}

/** Puts `clients` in the native registry's order of the selected entries. */
export async function orderNativeMCPs(clients: Record<string, unknown>, selected: string[], callOnly: string[]): Promise<void> {
    const order = await invoke<string[]>('native_mcp_order', { selected, callOnly })
    const ordered = [...order.filter(key => Object.hasOwn(clients, key)), ...Object.keys(clients).filter(key => !order.includes(key))]
    const values = ordered.map(key => clients[key])
    for (const key of ordered) delete clients[key]
    ordered.forEach((key, index) => { clients[key] = values[index] })
}
