import { afterEach, beforeEach, describe, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

// This oracle has no mounted UI. Application startup effects remain suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
})

// The model itself is the page's: what it is asked is recorded and its reply is the case's.
const page = vi.hoisted(() => ({ runs: [] as unknown[], counts: [] as unknown[], reply: undefined as string | undefined }))
vi.mock('../../src/ts/process/transformers', () => ({
    runTransformers: async (prompt: string, model: string, config: unknown) => {
        page.runs.push({ prompt, model, config })
        return { generated_text: page.reply }
    },
    tokenizeTransformers: async (text: string, model: string) => {
        page.counts.push({ text, model })
        return [1, 2, 3]
    },
}))

import { normalizeDatabaseDefaults, setDatabaseLite, type Database } from '../../src/ts/storage/database.svelte'
import { selectedCharID } from '../../src/ts/stores.svelte'
import { requestChatDataMain } from '../../src/ts/process/request/request'
import { encode } from '../../src/ts/tokenizer'

type Json = null | boolean | number | string | Json[] | { [key: string]: Json }
type Fixture = { schema: number; baseDb: Record<string, Json>; messages: Json[]; cases: Case[] }
type Case = OracleCase & {
    model: string
    mode?: 'model' | 'memory'
    maxTokens?: number
    temperature?: number
    db?: Record<string, Json>
    // `null` is a reply without text.
    reply?: string | null
}

beforeEach(() => {
    for (const level of ['log', 'warn', 'error', 'debug'] as const) vi.spyOn(console, level).mockImplementation(() => {})
})

afterEach(() => { vi.restoreAllMocks() })

function configure(fixture: Fixture, entry: Case) {
    const database = normalizeDatabaseDefaults({
        ...fixture.baseDb, aiModel: entry.model, ...entry.db,
        characters: [], botPresets: [], plugins: [], modules: [], enabledModules: [],
    } as unknown as Database)
    database.characters = [{ name: 'Aria', chats: [{ message: [] }], chatPage: 0 }] as unknown as Database['characters']
    setDatabaseLite(database)
    selectedCharID.set(0)
    page.runs.length = 0
    page.counts.length = 0
    page.reply = entry.reply === undefined ? 'The hall is dark.' : entry.reply ?? undefined
}

async function observe(fixture: Fixture, entry: Case) {
    configure(fixture, entry)
    const request = async (previewBody: boolean) => {
        const response = await requestChatDataMain({
            formated: structuredClone(fixture.messages) as never, bias: {}, staticModel: entry.model, previewBody,
            maxTokens: entry.maxTokens, temperature: entry.temperature,
        } as never, entry.mode ?? 'model')
        return { type: response.type, result: response.result as unknown }
    }
    const preview = await request(true)
    const outcome = await request(false)
    await encode('Hello there')
    return { preview, outcome, runs: page.runs.splice(0), counts: page.counts.splice(0) }
}

const lane = 'providers/web-llm'
const sources = ['src/ts/process/request/request.ts', 'src/ts/process/request/shared.ts', 'src/ts/process/stringlize.ts',
    'src/ts/model/modellist.ts', 'src/ts/tokenizer.ts']

describe('models that run in the page', () => {
    it('matches the committed requests', async () => {
        const set = readOracleCases<Case>(lane, 'requests')
        const fixture = JSON.parse(readFileSync(set.casesPath, 'utf8')) as Fixture
        const results: unknown[] = []
        for (const entry of set.cases) results.push(await observe(fixture, entry))
        settleOracle(set, results, { generator: import.meta.url, tsSources: sources })
    })
})
