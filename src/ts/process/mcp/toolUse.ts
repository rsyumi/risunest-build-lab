import type { Database } from '../../storage/database.svelte'

/** The kinds of requests with a switch for the MCP tools of the modules, each with its key and its value in a library without one. */
export const mcpToolSwitches = {
    chat: ['risunestMcpChat', true],
    script: ['risunestMcpScript', true],
    memory: ['risunestMcpMemory', false],
    translation: ['risunestMcpTranslation', false],
    suggestion: ['risunestMcpSuggestion', false],
    emotion: ['risunestMcpEmotion', false],
} as const satisfies Record<string, readonly [keyof Database, boolean]>

export type McpToolUse = keyof typeof mcpToolSwitches

export function mcpToolsEnabled(db: Pick<Database, typeof mcpToolSwitches[McpToolUse][0]>, use: McpToolUse): boolean {
    const [key, fallback] = mcpToolSwitches[use]
    return db[key] ?? fallback
}
