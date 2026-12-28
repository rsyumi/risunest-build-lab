import { invoke } from '@tauri-apps/api/core'
import { NativeMCPClient, serveNativeMcpPage, type Opened } from './nativeMcp'
import type { MCPClient } from './mcplib'
import type * as Page from './remoteClient'

// The app core holds every connection.
export const isPageClient = (_client: unknown): _client is MCPClient => false

export const openRemoteMCP: typeof Page.openRemoteMCP = async (entry, url) => {
    const opened = await invoke<Opened>('native_mcp_open', { entry, url })
    if (opened.state === 'failed') throw new Error(opened.message)
    if (opened.state !== 'opened') throw new Error('MCP client stopped')
    serveNativeMcpPage()
    return new NativeMCPClient(entry, url, opened.instance)
}
