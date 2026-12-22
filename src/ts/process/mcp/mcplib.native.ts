import type { MCPTool, RPCToolCallContent } from './mcplib'

// The app core has the clients of MCP servers. The page keeps only the base class of its own tools.

export abstract class MCPToolHandler {
    abstract getTools(): MCPTool[]
    abstract handle(toolName: string, args: any): Promise<RPCToolCallContent[] | null>
}
