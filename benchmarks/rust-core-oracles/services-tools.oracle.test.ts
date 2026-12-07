import { afterEach, describe, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

// No UI is mounted, so application startup effects stay suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
})

import { DiceClient } from '../../src/ts/process/mcp/dice'
import { callTool } from '../../src/ts/process/mcp/mcp'
import { normalizeDatabaseDefaults, setDatabaseLite, type Database } from '../../src/ts/storage/database.svelte'
import { selectedCharID } from '../../src/ts/stores.svelte'

type Json = null | boolean | number | string | Json[] | { [key: string]: Json }
type Case = OracleCase & {
    op: 'connect' | 'serverInfo' | 'listTools' | 'close' | 'callTool' | 'route'
    name?: string
    args?: Json
    tape?: number[]
    engine?: boolean
}
// What the method resolved with, as `JSON.stringify` writes it, or what it threw as `String(error)`; `draws` counts
// the `Math.random` calls.
type Result = ({ returned: string } | { undefined: true } | { thrown: string }) & { draws: number }

const lane = 'services/tools'
const sources = ['src/ts/process/mcp/dice.ts', 'src/ts/process/mcp/internalmcp.ts', 'src/ts/process/mcp/mcp.ts']
const moduleId = 'synthetic-dice-module'

afterEach(() => {
    vi.restoreAllMocks()
})

// The selected character uses one module whose MCP entry is `internal:dice`.
function selectDice() {
    setDatabaseLite(normalizeDatabaseDefaults({
        characters: [{ chaId: 'synthetic-character', name: 'Synthetic', chatPage: 0, chats: [{ message: [], note: '', name: 'Chat 1', localLore: [] }] }],
        botPresets: [], plugins: [],
        modules: [{ name: 'Synthetic dice', description: 'Synthetic dice for the oracle.', id: moduleId, lorebook: [], mcp: { url: 'internal:dice' } }],
        enabledModules: [moduleId],
    } as unknown as Database))
    selectedCharID.set(0)
}

async function observe(entry: Case): Promise<Result> {
    const tape = [...(entry.tape ?? [])]
    let draws = 0
    let overrun = false
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(Math, 'random').mockImplementation(() => {
        if (draws >= tape.length) {
            overrun = true
            throw new Error('Harness: the tape ran out')
        }
        return tape[draws++]
    })
    const encode = (value: unknown): Result => value === undefined ? { undefined: true, draws } : { returned: JSON.stringify(value), draws }
    let result: Result
    try {
        const client = new DiceClient()
        switch (entry.op) {
            case 'connect': result = encode(await client.checkHandshake()); break
            case 'serverInfo': result = encode(client.serverInfo); break
            case 'listTools': result = encode(await client.getToolList()); break
            case 'close': result = encode(client.destroy()); break
            case 'callTool': result = encode(await client.callTool(entry.name!, 'args' in entry ? structuredClone(entry.args) : undefined)); break
            case 'route':
                selectDice()
                result = encode(await callTool(entry.name!, structuredClone(entry.args)))
                break
        }
    } catch (error) {
        result = { thrown: String(error), draws }
    } finally {
        vi.restoreAllMocks()
    }
    if (overrun) throw new Error(`${entry.id}: the run drew past its tape`)
    if (draws !== tape.length) throw new Error(`${entry.id}: the run drew ${draws} of ${tape.length} tape values`)
    if (entry.engine && !('thrown' in result!)) throw new Error(`${entry.id}: an engine case did not throw`)
    return result!
}

describe('the internal:dice client', () => {
    it('matches the committed cases', async () => {
        const set = readOracleCases<Case>(lane, 'dice')
        const results: Result[] = []
        for (const entry of set.cases) results.push(await observe(entry))
        settleOracle(set, results, { generator: import.meta.url, tsSources: sources })
    })
})
