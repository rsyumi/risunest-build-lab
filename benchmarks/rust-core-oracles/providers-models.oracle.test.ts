import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'
import { fetchTarget } from './providerFetch'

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
type PluginFetch = typeof import('@tauri-apps/plugin-http')['fetch']
const plugin = vi.hoisted(() => ({ fetch: null as unknown }))
vi.mock('@tauri-apps/plugin-http', async (original) => ({
    ...(await original<typeof import('@tauri-apps/plugin-http')>()),
    fetch: ((input, init) => (plugin.fetch as PluginFetch)(input, init)) satisfies PluginFetch,
}))

import { normalizeDatabaseDefaults, setDatabaseLite, type Database } from '../../src/ts/storage/database.svelte'
import { selectedCharID } from '../../src/ts/stores.svelte'
import { requestChatDataMain } from '../../src/ts/process/request/request'
import { captureSelectedModels } from '../../src/ts/process/nativeHostCapture'
import { getModelInfo, LLMModels, registerModelDynamic, type LLMModel } from '../../src/ts/model/modellist'
import { getGenerationModelString } from '../../src/ts/process/models/modelString'

type Json = null | boolean | number | string | Json[] | { [key: string]: Json }
type RecordCase = OracleCase & { starting?: boolean; live?: boolean; model?: string; db?: Record<string, Json> }
type RequestCase = OracleCase & { model: string; mainModel?: string; stream?: boolean; db?: Record<string, Json> }
type CustomCase = RequestCase & { customModels?: Json[]; sends?: boolean }
type Fixture = { baseDb: Record<string, Json>; messages?: Json[]; registry: { google: Json[]; anthropic: Json[]; openai: Json[] } }

const lane = 'providers/models'
const sources = ['src/ts/model/modellist.ts', 'src/ts/model/types.ts', 'src/ts/process/nativeHostCapture.ts']
const startingCount = LLMModels.length
const originalFetch = globalThis.fetch

function configure(fixture: Fixture, model: string, db: Record<string, Json> = {}, extra: Record<string, unknown> = {}) {
    setDatabaseLite(normalizeDatabaseDefaults({
        ...structuredClone(fixture.baseDb), subModel: model, aiModel: model, dynamicModelRegistry: true, ...structuredClone(db),
        characters: [], botPresets: [], plugins: [], modules: [], enabledModules: [], ...extra,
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

async function request(fixture: Fixture, entry: RequestCase, previewBody: boolean) {
    platform.tauri = true
    try {
        return await requestChatDataMain({
            formated: structuredClone(fixture.messages) as never, bias: {}, biasString: [], staticModel: entry.model, previewBody,
            useStreaming: entry.stream ?? false, forceStreaming: entry.stream ?? false,
        } as never, 'model')
    } finally {
        platform.tauri = false
    }
}

// The one request a send makes. The answer holds no text, so the send itself fails.
async function sent(fixture: Fixture, entry: RequestCase) {
    const requests: unknown[] = []
    plugin.fetch = (async (input, init) => {
        const { url } = await fetchTarget(input)
        requests.push({ url, method: init!.method, headers: Object.entries(init!.headers as Record<string, string>), body: init!.dataText })
        return answer({})
    }) satisfies PluginFetch
    await request(fixture, entry, false).catch(() => {})
    expect(requests, entry.id).toHaveLength(1)
    return requests[0]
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
    globalThis.fetch = originalFetch
    vi.useRealTimers()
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
    const results: unknown[] = []
    for (const entry of set.cases) {
        configure(fixture, entry.mainModel ?? entry.model, entry.db, { subModel: entry.model })
        const response = await request(fixture, entry, true)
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

it('records the request of a custom model in each format its editor offers', async () => {
    const { set, fixture } = load<CustomCase>('customs')
    // The text formats write the name of the selected character.
    const characters = [{ name: 'Aria', chats: [{ message: [] }], chatPage: 0 }]
    // A Bedrock request is signed with the time.
    vi.useFakeTimers({ toFake: ['Date'], now: new Date('2026-01-02T03:04:05Z') })
    const results: unknown[] = []
    for (const entry of set.cases) {
        configure(fixture, entry.model, entry.db, { customModels: entry.customModels ?? [], characters })
        const response = await request(fixture, entry, true)
        expect(response.type, entry.id).toBe('success')
        results.push({ label: getGenerationModelString(entry.model), preview: response.result, ...(entry.sends && { sent: await sent(fixture, entry) }) })
    }
    settleOracle(set, results, {
        generator: import.meta.url,
        tsSources: [...sources, 'src/ts/process/request/request.ts', 'src/ts/process/request/shared.ts', 'src/ts/process/request/additionalParams.ts',
            'src/ts/process/request/openAI/requests.ts', 'src/ts/process/request/anthropic.ts', 'src/ts/process/request/google.ts',
            'src/ts/process/stringlize.ts', 'src/ts/process/models/nai.ts', 'src/ts/process/templates/chatTemplate.ts',
            'src/ts/process/models/modelString.ts', 'src/ts/globalApi.svelte.ts'],
    })
})
