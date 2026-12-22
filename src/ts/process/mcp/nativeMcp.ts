import { invoke } from '@tauri-apps/api/core'
import { isTauri, isTauriDesktop } from 'src/ts/platform'
import { getNativeOllamaGeneration } from 'src/ts/storage/deviceSettings'
import type { TextGenerationConfig } from '@huggingface/transformers'
import type { MCPClient, MCPTool, RPCToolCallContent } from './mcplib'

type ServerInfo = MCPClient['serverInfo']

type Opened = { state: 'opened', instance: number } | { state: 'declined' }
    | { state: 'denied' } | { state: 'failed', message: string }

type CallReply =
    | { state: 'returned', value?: unknown, serverInfo?: ServerInfo }
    | { state: 'threw', error: string, serverInfo?: ServerInfo }
    | { state: 'failed', message: string }
    | { state: 'notStarted' }
    | { state: 'gone' }

type PageRequest =
    | { kind: 'approveStdio', id: number, entry: string }
    | { kind: 'openUrl', id: number, url: string }
    | { kind: 'prompt', id: number, message: string }
    | { kind: 'loadGoogleSearch', id: number }
    | { kind: 'storeGoogleSearch', id: number, loadId: number, key: string, engine: string }
    | { kind: 'loadRefresh', id: number, entry: string }
    | { kind: 'storeRefresh', id: number, entry: string, record: Record<string, string> }
    | { kind: 'unhandled', id: number, error: string }
    | { kind: 'tokenizeLocal', id: number, model: string, text: string }
    | { kind: 'generateLocal', id: number, model: string, prompt: string, config: TextGenerationConfig }

type PageBatch = { state: 'requests', requests: PageRequest[], through: number } | { state: 'idle' } | { state: 'closed' }

const PAGE_WAIT_MS = 25_000
const PAGE_RETRY_MS = 150
const errors: Record<string, new (message?: string) => Error> = {
    Error, TypeError, RangeError, SyntaxError, ReferenceError, EvalError, URIError,
}

/** Whether supported MCP entries run on the native client. */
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
let after = 0
let serving: Promise<void> | undefined

// A native Send can ask to take over while the page's spawn is still pending.
export const pageStdio = new Map<string, { ready: Promise<void>, handoff: AbortController, stop: () => Promise<void> }>()

export async function releasePageStdio(entry: string) {
    const local = pageStdio.get(entry)
    local?.handoff.abort()
    await local?.stop()
}

// Send can start a client without ever putting it in the page's client map.
const approvedStdio = new Set<string>()

export async function releaseNativeStdio(): Promise<void> {
    for (const entry of approvedStdio) {
        if (nativeMcpRoute()) return
        try {
            await invoke('native_mcp_close', { entry })
        } catch {
            throw new Error('Failed to stop stdio MCP')
        }
        approvedStdio.delete(entry)
    }
}

type PageSession = {
    closed: boolean
    googleSearch?: { id: number, db: WeakRef<object>, key: unknown, engine: unknown }
}

// Preserve truthiness for the handshake without serializing arbitrary malformed objects.
function googleSetting(value: unknown) {
    if (value == null) return null
    if (typeof value === 'object') return {}
    return value && String(value)
}

// Only these two commands are replayable. The queue acknowledges a cursor and accepts one answer per id.
async function pageIpc<T>(page: PageSession, command: 'native_mcp_page_next' | 'native_mcp_page_answer', args: Record<string, unknown>) {
    while (!page.closed) {
        try { return await invoke<T>(command, { consumer, ...args }) } catch {
            await new Promise(resolve => setTimeout(resolve, PAGE_RETRY_MS))
        }
    }
}

/** What a Hugging Face model that runs in this page returned or threw. */
async function runLocalModel(run: (models: typeof import('../transformers')) => Promise<unknown>): Promise<string> {
    try {
        return JSON.stringify({ value: await run(await import('../transformers')) })
    } catch (error) {
        console.error('Local model failed', error)
        return JSON.stringify({ error: error instanceof Error ? error.message : String(error) })
    }
}

async function servePageRequest(page: PageSession, request: PageRequest): Promise<void> {
    const answer = (value: string | null) => pageIpc<void>(page, 'native_mcp_page_answer', { id: request.id, answer: value })
    switch (request.kind) {
        case 'approveStdio': {
            if (!isTauriDesktop || !nativeMcpRoute() || !request.entry.startsWith('stdio:')) return answer(null)
            try {
                const { approveLocalMCP } = await import('./stdioApproval')
                if (page.closed) return
                const config = JSON.parse(request.entry.slice('stdio:'.length))
                if (config.url || !config.command || !config.args) return answer(null)
                const approved = await approveLocalMCP(config)
                if (approved) {
                    const stale = () => page.closed || !nativeMcpRoute()
                    if (stale()) return answer(null)
                    await releasePageStdio(request.entry)
                    if (stale()) return answer(null)
                    approvedStdio.add(request.entry)
                }
                return answer(JSON.stringify(approved))
            } catch {
                return answer(null)
            }
        }
        case 'openUrl': {
            const { openURL } = await import('src/ts/globalApi.svelte')
            if (!page.closed) openURL(request.url)
            return
        }
        case 'prompt': {
            const { alertInput } = await import('src/ts/alert')
            if (page.closed) return
            let text = ''
            try { text = await alertInput(request.message) } catch { /* The client reads a failed prompt as no input. */ }
            return answer(JSON.stringify(text ?? ''))
        }
        case 'loadGoogleSearch': {
            const { DBState } = await import('src/ts/stores.svelte')
            if (page.closed) return
            const db = DBState.db
            const key = db.risunestGoogleSearchApiKey
            const engine = db.risunestGoogleSearchEngineId
            page.googleSearch = { id: request.id, db: new WeakRef(db), key, engine }
            return answer(JSON.stringify([googleSetting(key), googleSetting(engine)]))
        }
        case 'storeGoogleSearch': {
            const { DBState } = await import('src/ts/stores.svelte')
            if (page.closed) return
            const db = DBState.db
            const loaded = page.googleSearch
            if (!loaded || loaded.id !== request.loadId) return answer(null)
            page.googleSearch = undefined
            if (loaded.db.deref() !== db || loaded.key !== db.risunestGoogleSearchApiKey
                || loaded.engine !== db.risunestGoogleSearchEngineId) return answer(null)
            // Keep malformed originals intact. The native client can use the entered pair in memory.
            if ([loaded.key, loaded.engine].some(value => value != null && typeof value !== 'string')) return answer('false')
            db.risunestGoogleSearchApiKey = request.key
            db.risunestGoogleSearchEngineId = request.engine
            return answer('true')
        }
        case 'loadRefresh': {
            const { DBState } = await import('src/ts/stores.svelte')
            if (page.closed) return
            const record = DBState.db.authRefreshes.find(refresh => refresh.url === request.entry)
            return answer(record === undefined ? null : JSON.stringify(record))
        }
        case 'storeRefresh': {
            const { DBState } = await import('src/ts/stores.svelte')
            if (page.closed) return
            DBState.db.authRefreshes.push({ url: request.entry, ...request.record } as (typeof DBState.db.authRefreshes)[number])
            return
        }
        case 'unhandled':
            void Promise.reject(thrown(request.error))
            return
        case 'tokenizeLocal':
            return answer(await runLocalModel(models => models.tokenizeTransformers(request.text, request.model)))
        case 'generateLocal':
            return answer(await runLocalModel(async models =>
                (await models.runTransformers(request.prompt, request.model, request.config)).generated_text ?? ''))
    }
}

async function pumpPage(): Promise<void> {
    consumer ??= crypto.randomUUID()
    const page = { closed: false }
    try {
        while (true) {
            const batch = await pageIpc<PageBatch>(page, 'native_mcp_page_next', { after, waitMs: PAGE_WAIT_MS })
            if (!batch || batch.state === 'closed') return
            if (batch.state !== 'requests') continue
            for (const request of batch.requests) {
                servePageRequest(page, request).catch(error => console.error('MCP: page request failed', error))
            }
            after = batch.through
        }
    } finally {
        page.closed = true
    }
}

/**
 * Serves the browser, input prompts, Google Search settings and refresh records the native MCP clients ask this page for, and the
 * Hugging Face models that run in it.
 */
export function serveNativeMcpPage(): void {
    serving ??= pumpPage()
        .catch(error => console.error('MCP: page requests stopped', error))
        .finally(() => { serving = undefined })
}

async function openStdio(entry: string) {
    if (!isTauriDesktop || !nativeMcpRoute()) throw new Error('MCP client stopped')
    serveNativeMcpPage()
    try {
        return await invoke<Opened>('native_mcp_open', { entry, url: '', consumer })
    } catch {
        throw new Error('Failed to initialize stdio MCP: MCP client stopped')
    }
}

/** One entry's native client, with the methods `MCPClient` offers the rest of the app. */
export class NativeMCPClient {
    serverInfo: ServerInfo
    private destroys = 0

    constructor(private readonly entry: string, private readonly url: string, private instance: number) {}

    private async run(call: (instance: number) => Promise<CallReply>, tool = false): Promise<unknown> {
        const destroys = this.destroys
        let reply = await call(this.instance)
        if (reply.state === 'gone' || reply.state === 'notStarted') {
            // A call that destroy() cut off never settles, as in TypeScript, where destroy() aborts the stream it waits on.
            if (this.destroys !== destroys) return await new Promise<never>(() => {})
            // A submitted tool may already have run even if its client stopped before answering.
            if ((tool || !this.url) && reply.state === 'gone') throw new Error('MCP client stopped')
            const opened = this.url
                ? await invoke<Opened>('native_mcp_open', { entry: this.entry, url: this.url })
                : await openStdio(this.entry)
            if (opened.state === 'failed') throw new Error(opened.message)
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
        return await this.run(instance => invoke<CallReply>('native_mcp_call_tool', { instance, call }), true) as RPCToolCallContent[]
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

/** Only an explicit refusal skips an entry. Never fall back to a second launch on the page. */
export async function openNativeStdioMCP(entry: string): Promise<NativeMCPClient | undefined> {
    const opened = await openStdio(entry)
    if (opened.state === 'denied') return
    if (opened.state === 'failed') throw new Error(opened.message)
    if (opened.state !== 'opened') throw new Error('Failed to initialize stdio MCP: MCP client stopped')
    const client = new NativeMCPClient(entry, '', opened.instance)
    await client.checkHandshake()
    return client
}

/** Register the selection before opening any client. Send may change it while the page waits. */
export function orderNativeMCPs(selected: string[], callOnly: string[]): Promise<string[]> {
    return invoke<string[]>('native_mcp_order', { selected, callOnly })
}

export function applyNativeMCPOrder(clients: Record<string, unknown>, order: string[]): void {
    const ordered = [...order.filter(key => Object.hasOwn(clients, key)), ...Object.keys(clients).filter(key => !order.includes(key))]
    const values = ordered.map(key => clients[key])
    for (const key of ordered) delete clients[key]
    ordered.forEach((key, index) => { clients[key] = values[index] })
}
