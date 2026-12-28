import type { MCPTool, RPCToolCallContent } from './mcplib'

// The app core has the clients of MCP servers. The page keeps only the base class of its own tools.

/** The app core gives the text of this error for a server that asks for a login. */
export class MCPLoginRequiredError extends Error {
    constructor() { super('The MCP server requires a login') }
}

export abstract class MCPToolHandler {
    abstract getTools(): MCPTool[]
    abstract handle(toolName: string, args: any): Promise<RPCToolCallContent[] | null>
}
