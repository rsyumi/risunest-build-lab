import { createInterface } from 'node:readline'

/** A local MCP server with one tool: one JSON message per line on the standard streams. */
const results = {
    initialize: () => ({ protocolVersion: '2025-03-26', capabilities: { tools: {} }, serverInfo: { name: 'app-run-local', version: '1.0.0' } }),
    ping: () => ({}),
    'tools/list': () => ({ tools: [{ name: 'tide', description: 'The tide of a synthetic harbour.',
        inputSchema: { type: 'object', properties: { harbour: { type: 'string' } }, required: ['harbour'] } }] }),
    'tools/call': params => ({ content: [{ type: 'text', text: `TIDE ${params.arguments.harbour}` }] }),
}
for await (const line of createInterface({ input: process.stdin })) {
    const { id, method, params } = JSON.parse(line)
    if (id === undefined || !method) continue
    const result = results[method]
    const reply = result ? { result: result(params) } : { error: { code: -32601, message: 'Unknown method' } }
    process.stdout.write(`${JSON.stringify({ jsonrpc: '2.0', id, ...reply })}\n`)
}
