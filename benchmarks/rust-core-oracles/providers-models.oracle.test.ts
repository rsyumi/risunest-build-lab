import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

// This oracle has no mounted UI. Application startup effects remain suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
})

// `isTauri` reads the WebView's Tauri globals. The native app keeps a custom model to its own key.
const platform = vi.hoisted(() => ({ tauri: false }))
vi.mock('../../src/ts/platform', async (original) => {
    const actual = await original<typeof import('../../src/ts/platform')>()
    return { ...actual, get isTauri() { return platform.tauri } }
})

import { normalizeDatabaseDefaults, setDatabaseLite, type Database } from '../../src/ts/storage/database.svelte'
import { updateNativeOllamaGeneration } from '../../src/ts/storage/deviceSettings'
import { selectedCharID } from '../../src/ts/stores.svelte'
import { requestChatDataMain } from '../../src/ts/process/request/request'
import { captureSelectedModels } from '../../src/ts/process/nativeHostCapture'
import { getModelInfo, LLMModels, registerModelDynamic, type LLMModel } from '../../src/ts/model/modellist'
import { getGenerationModelString } from '../../src/ts/process/models/modelString'

type Json = null | boolean | number | string | Json[] | { [key: string]: Json }
type RecordCase = OracleCase & { starting?: boolean; live?: boolean; model?: string; db?: Record<string, Json> }
type RequestCase = OracleCase & { model: string; mainModel?: string; stream?: boolean; db?: Record<string, Json> }
type Fixture = { baseDb: Record<string, Json>; messages?: Json[]; registry: { google: Json[]; anthropic: Json[]; openai: Json[] } }

const lane = 'providers/models'
const sources = ['src/ts/model/modellist.ts', 'src/ts/model/types.ts', 'src/ts/process/nativeHostCapture.ts']
const startingCount = LLMModels.length
const originalFetch = globalThis.fetch

function configure(fixture: Fixture, model: string, db: Record<string, Json> = {}, extra: Record<string, unknown> = {}) {
    setDatabaseLite(normalizeDatabaseDefaults({
        ...structuredClone(fixture.baseDb), subModel: model, aiModel: model, dynamicModelRegistry: true, ...structuredClone(db), ...extra,
        characters: [], botPresets: [], plugins: [], modules: [], enabledModules: [],
    } as unknown as Database))
    selectedCharID.set(0)
}

const answer = (body: unknown) => new Response(JSON.stringify(body), { headers: { 'Content-Type': 'application/json' } })

async function register(fixture: Fixture) {
    configure(fixture, 'gpt4o')
    vi.stubGlobal('fetch', async (input: unknown) => {
        const { hostname } = new URL(String(input))
        if (hostname === 'generativelanguage.googleapis.com') return answer({ models: fixture.registry.google })
        if (hostname === 'api.anthropic.com') return answer({ data: fixture.registry.anthropic })
        if (hostname === 'api.openai.com') return answer({ data: fixture.registry.openai })
        throw new TypeError(`Unplanned request: ${hostname}`)
    })
    await registerModelDynamic()
}

const load = <C extends OracleCase>(name: string) => {
    const set = readOracleCases<C>(lane, name)
    return { set, fixture: JSON.parse(readFileSync(set.casesPath, 'utf8')) as Fixture }
}

// One text per model: the record CBS reads, the sampling parameters, and what a request takes from the entry itself.
function line({ id, name, shortName, internalID, provider, format, flags, tokenizer, parameters, endpoint, keyIdentifier }: LLMModel) {
    return JSON.stringify({ record: { id, name, shortName, internalID, provider, format, flags, tokenizer }, parameters,
        ...(endpoint && { endpoint }), ...(keyIdentifier && { keyIdentifier }) })
}

beforeEach(() => {
    for (const level of ['log', 'warn', 'error', 'debug'] as const) vi.spyOn(console, level).mockImplementation(() => {})
})

afterEach(() => {
    LLMModels.length = startingCount
    platform.tauri = false
    globalThis.fetch = originalFetch
    vi.restoreAllMocks()
})

it('records what getModelInfo answers for every kind of id', async () => {
    const { set, fixture } = load<RecordCase>('records')
    const results: unknown[] = []
    for (const entry of set.cases) {
        LLMModels.length = startingCount
        if (entry.live) await register(fixture)
        const ids = entry.starting ? LLMModels.map(model => model.id)
            : entry.live ? LLMModels.slice(startingCount).map(model => model.id) : [entry.model!]
        configure(fixture, 'gpt4o', entry.db, { fallbackModels: { model: ids, memory: [], emotion: [], translate: [], otherAx: [] } })
        results.push({ models: ids.map(id => line(getModelInfo(id))), host: JSON.stringify(captureSelectedModels()) })
    }
    settleOracle(set, results, { generator: import.meta.url, tsSources: sources })
})

it('records the request each kind of model sends', async () => {
    const { set, fixture } = load<RequestCase>('requests')
    await register(fixture)
    updateNativeOllamaGeneration(true)
    const results: unknown[] = []
    for (const entry of set.cases) {
        configure(fixture, entry.mainModel ?? entry.model, entry.db, { subModel: entry.model })
        platform.tauri = true
        const response = await requestChatDataMain({
            formated: structuredClone(fixture.messages) as never, bias: {}, staticModel: entry.model, previewBody: true,
            useStreaming: entry.stream ?? false, forceStreaming: entry.stream ?? false,
        } as never, 'model')
        platform.tauri = false
        expect(response.type, entry.id).toBe('success')
        results.push({ host: JSON.stringify(captureSelectedModels()), label: getGenerationModelString(entry.model), preview: response.result })
    }
    settleOracle(set, results, {
        generator: import.meta.url,
        tsSources: [...sources, 'src/ts/process/request/request.ts', 'src/ts/process/request/shared.ts', 'src/ts/process/request/openAI/requests.ts',
            'src/ts/process/request/openAI/responses.ts', 'src/ts/process/request/anthropic.ts', 'src/ts/process/request/google.ts',
            'src/ts/process/models/modelString.ts'],
    })
})
