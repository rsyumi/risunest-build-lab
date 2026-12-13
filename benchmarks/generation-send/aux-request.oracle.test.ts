import 'fake-indexeddb/auto'
import { readFileSync, writeFileSync } from 'node:fs'
import { afterAll, expect, it, vi } from 'vitest'
import { getCurrentCharacter, normalizeDatabaseDefaults, setDatabaseLite, type Database } from '../../src/ts/storage/database.svelte'
import { deriveEffectivePersonaMirrors } from '../../src/ts/storage/effectiveIdentityState'
import { selectedCharID } from '../../src/ts/stores.svelte'
import { requestChatData, requestChatDataMain } from '../../src/ts/process/request/request'
import { getModelInfo } from '../../src/ts/model/modellist'
import { customV3ProviderMetaStore } from '../../src/ts/plugins/apiV3/v3.svelte'
import { pluginV2 } from '../../src/ts/plugins/plugins.svelte'
import { testNetwork } from '../../tests/support/testNetwork'

// Vitest evaluates Svelte roots before circular imports of the database have settled.
const startup = vi.hoisted(() => ({ ready: false, roots: [] as (() => void)[], dispose: [] as (() => void)[] }))
vi.mock('svelte/internal/client', async original => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (fn: () => void) => {
        if (startup.ready) return actual.effect_root(fn)
        let dispose: (() => void) | undefined
        startup.roots.push(() => { dispose = actual.effect_root(fn); startup.dispose.push(dispose) })
        return () => dispose?.()
    } }
})

type Args = Parameters<typeof requestChatData>
type Reply = { status: number; body: unknown }
type Case = {
    id: string
    mode: Args[1]
    settings: Partial<Database>
    options: Pick<Args[0], 'bias' | 'maxTokens' | 'temperature' | 'noMultiGen' | 'useStreaming' | 'staticModel' | 'blockPlugins'>
        & { expectedModel?: string }
    direct?: boolean
    messages: Args[0]['formated']
    replies: Reply[]
    cancel?: 'before' | 'during'
    unsupported?: string
}
type RequestRecord = { method: string; path: string; body: unknown }

const fixturePath = 'tests/fixtures/native-generation/aux-request.json'
const write = process.env.RUST_CORE_ORACLE_WRITE === '1'
const expected = write ? undefined : JSON.parse(readFileSync(fixturePath, 'utf8'))
const captures: unknown[] = []
const defaults = {
    aiModel: 'gpt4o', subModel: 'gpt41-mini', openAIKey: 'synthetic-openai', claudeAPIKey: 'synthetic-claude',
    usePlainFetch: true, useStreaming: true, genTime: 1, requestRetrys: 0, antiServerOverloads: false,
    maxResponse: 321, temperature: 80, top_p: 0.9, top_k: 30, frequencyPenalty: 20, PresensePenalty: 30,
    thinkingType: 'off', thinkingTokens: 1024, fallbackWhenBlankResponse: false,
    seperateModelsForAxModels: false,
    seperateModels: { memory: 'gpt4om', emotion: 'gpt41-nano', translate: 'gpt4om', otherAx: 'gpt41-nano' },
} satisfies Partial<Database>

const answer = (content: string): Reply => ({ status: 200, body: { choices: [{ message: { role: 'assistant', content } }] } })
const failure = { status: 400, body: { error: { message: 'First model failed' } } }
const overload = { status: 529, body: { type: 'error', error: { type: 'overloaded_error', message: 'Overloaded' } } }
const recovered = { status: 200, body: { type: 'message', role: 'assistant', content: [{ type: 'text', text: 'Recovered' }], stop_reason: 'end_turn' } }
const fallback = (...memory: string[]) => ({ model: [], memory, emotion: [], translate: [], otherAx: [] })
const params = (temperature: number) => ({ temperature, top_p: 0.75, presence_penalty: 5, frequency_penalty: 10 })
const separate = {
    seperateModelsForAxModels: true, seperateParametersEnabled: true,
    seperateParameters: { memory: params(15), emotion: params(25), translate: params(35), otherAx: params(45), overrides: {} },
} satisfies Partial<Database>

function row(id: string, mode: Case['mode'], settings: Case['settings'], options: Partial<Case['options']> = {},
    replies: Reply[] = [answer('Accepted')]): Case {
    return { id, mode, settings, options: { bias: {}, ...options }, messages: [{ role: 'user', content: 'The tide rose.' }], replies }
}

const provider = 'synthetic-provider'
const pluginModel = 'pluginmodel:::' + provider
const cases: Case[] = [
    ...(['model', 'submodel', 'memory', 'emotion', 'translate', 'otherAx'] as const).flatMap(mode => [
        row(mode + '-shared', mode, {}),
        mode === 'translate'
            ? row('translate-separate', mode, { ...separate, genTime: 2 }, { useStreaming: false, noMultiGen: true, maxTokens: 512 })
            : row(mode + '-separate', mode, separate),
    ]),
    { ...row('suggestion', 'submodel', {}), messages: [
        { role: 'system', content: 'Suggest a reply.' },
        { role: 'user', content: 'Synthetic User:Hello,Synthetic Character:\uE9B8hello\uE9B9.' },
    ] },
    { ...row('image-prompt', 'submodel', { genTime: 2 }, { temperature: 0.2, maxTokens: 300, noMultiGen: true, useStreaming: false }),
        messages: [{ role: 'system', content: 'Describe the scene.' }, { role: 'user', content: 'Chat:\nThe tide rose.' }] },
    row('emotion-bias', 'emotion', {}, { maxTokens: 30, bias: { 23: -8, 401: 4 } }),
    row('missing-model-parameters', 'translate', { ...separate, seperateParametersByModel: true }, {}, []),
    row('fallback-replaces-separate', 'memory', { ...separate, fallbackModels: fallback('gpt4o') }),
    row('fallback-after-retries', 'memory', { requestRetrys: 1, fallbackModels: fallback('gpt4o', 'gpt41-nano') },
        {}, [failure, failure, failure, answer('Second model')]),
    row('last-failure', 'memory', { fallbackModels: fallback('gpt4o', 'gpt41-nano') },
        {}, [failure, { status: 400, body: { error: { message: 'Last model failed' } } }]),
    row('blank-switch', 'memory', { fallbackWhenBlankResponse: true, fallbackModels: fallback('gpt4o', 'gpt41-nano') },
        {}, [answer(' \n'), answer('Second model')]),
    row('blank-accepted', 'memory', { fallbackModels: fallback('gpt4o', 'gpt41-nano') }, {}, [answer('')]),
    row('blank-exhausted', 'memory', { fallbackWhenBlankResponse: true, fallbackModels: fallback('gpt4o') }, {}, [answer('')]),
    row('banned-script', 'submodel', { banCharacterset: ['Hangul'] }, {}, [answer('안녕'), answer('Hello')]),
    row('overload-recovery', 'submodel', { subModel: 'claude-sonnet-4-6', antiServerOverloads: true, requestRetrys: 1 },
        {}, [overload, overload, recovered]),
    row('overload-failure', 'submodel', { subModel: 'claude-sonnet-4-6' }, {}, [overload]),
    row('anthropic-failure', 'submodel', { subModel: 'claude-sonnet-4-6' }, {}, [failure]),
    row('anthropic-empty', 'submodel', { subModel: 'claude-sonnet-4-6' }, {}, [{ status: 200, body: { content: [] } }]),
    row('overload-fallback', 'memory', { fallbackModels: fallback('claude-sonnet-4-6', 'gpt4o') },
        {}, [overload, answer('Second model')]),
    { ...row('plugin-early-return', 'emotion', { fallbackModels: { ...fallback(), emotion: ['custom', 'gpt4o'] } }, {}, []),
        unsupported: 'model' },
    { ...row('cancel-before', 'submodel', {}, {}, []), cancel: 'before' },
    { ...row('cancel-during', 'memory', { fallbackModels: fallback('gpt4o', 'gpt41-nano') }), cancel: 'during' },
    { ...row('direct-static', 'memory', { ...separate, fallbackModels: fallback('gpt4o'), banCharacterset: ['Hangul'] },
        { blockPlugins: true, staticModel: 'gpt41-nano' }, [answer('안녕')]), direct: true,
        messages: [{ role: 'user', content: 'Literal \uE9B8hello\uE9B9.' }] },
    { ...row('direct-separate', 'memory', { ...separate, fallbackModels: fallback('gpt4o') },
        { blockPlugins: false, staticModel: '', expectedModel: defaults.seperateModels.memory }), direct: true },
    { ...row('direct-failure', 'model', { requestRetrys: 2 }, { blockPlugins: true, expectedModel: defaults.aiModel }, [failure]), direct: true },
    { ...row('direct-blocked-configured', 'submodel', { subModel: pluginModel }, { blockPlugins: true, expectedModel: pluginModel }, []), direct: true },
    { ...row('direct-blocked-static', 'model', {}, { blockPlugins: true, staticModel: pluginModel }, []), direct: true },
    { ...row('direct-allowed', 'model', {}, { blockPlugins: false, staticModel: pluginModel }, []), direct: true, unsupported: 'model' },
]

for (const entry of cases) it('auxiliary request ' + entry.id, async () => {
    const database = normalizeDatabaseDefaults({
        selectedPersona: 0, personas: [{ id: 'selected', name: 'Synthetic User', personaPrompt: '', note: '', icon: '' }],
        characters: [{ type: 'character', chaId: 'synthetic-character', name: 'Synthetic Character', chatPage: 0,
            chats: [{ id: 'synthetic-chat', name: 'Synthetic chat', message: [] }], customscript: [], triggerscript: [], globalLore: [], bias: [] }],
        botPresets: [], plugins: [], modules: [], enabledModules: [], ...structuredClone(defaults), ...structuredClone(entry.settings),
    } as unknown as Database)
    deriveEffectivePersonaMirrors(database)
    setDatabaseLite(database)
    selectedCharID.set(0)
    startup.ready = true
    for (const activate of startup.roots.splice(0)) activate()

    const requests: RequestRecord[] = []
    const caller = new AbortController()
    if (entry.cancel === 'before') caller.abort()
    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const url = new URL(typeof input === 'string' ? input : input instanceof URL ? input.href : input.url)
        if (!['https://api.openai.com/v1/chat/completions', 'https://api.anthropic.com/v1/messages'].includes(url.href)) {
            testNetwork.check(input)
            throw Error('Unexpected provider endpoint')
        }
        const body = typeof init?.body === 'string' ? init.body : new TextDecoder().decode(init?.body as Uint8Array)
        requests.push({ method: init?.method ?? 'GET', path: url.pathname, body: JSON.parse(body) })
        const reply = entry.replies[requests.length - 1]
        if (!reply) throw Error('Unexpected extra request')
        if (entry.cancel === 'during') {
            caller.abort()
            if (init?.signal?.aborted) throw new DOMException('This operation was aborted', 'AbortError')
        }
        return Response.json(reply.body, { status: reply.status })
    })
    try {
        if (entry.direct) {
            customV3ProviderMetaStore.push({ ...getModelInfo('custom'), id: pluginModel, internalID: pluginModel })
            pluginV2.providers.set(provider, async () => ({ success: true, content: 'Plugin reply' }))
        }
        const currentChar = entry.id === 'suggestion' || entry.id === 'image-prompt' ? getCurrentCharacter() : undefined
        const request = entry.direct ? requestChatDataMain : requestChatData
        const { expectedModel: _expectedModel, ...options } = structuredClone(entry.options)
        const outcome = await request({ currentChar, formated: structuredClone(entry.messages), ...options },
            entry.mode, caller.signal).then(result => ({ result }), (error: Error) => ({ thrown: error.message }))
        expect(requests).toHaveLength(entry.replies.length)
        const captured = { ...entry, requests, ...outcome }
        if (write) captures.push(captured)
        else expect(captured).toEqual(expected.cases.find((item: Case) => item.id === entry.id))
    } finally {
        if (entry.direct) {
            customV3ProviderMetaStore.pop()
            pluginV2.providers.delete(provider)
        }
        vi.restoreAllMocks()
    }
})

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    if (write) {
        expect(captures).toHaveLength(cases.length)
        writeFileSync(fixturePath, JSON.stringify({ defaults, cases: captures }, null, 2) + '\n')
    } else {
        expect(expected.defaults).toEqual(defaults)
        expect(expected.cases.map((item: Case) => item.id)).toEqual(cases.map(entry => entry.id))
    }
})
