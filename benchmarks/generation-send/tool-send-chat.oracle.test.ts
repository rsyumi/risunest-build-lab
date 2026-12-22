import { afterAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { get } from 'svelte/store'

const startup = vi.hoisted(() => ({ roots: [] as (() => void)[], ready: false, dispose: [] as (() => void)[] }))
vi.mock('svelte/internal/client', async original => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (fn: () => void) => {
        if (startup.ready) return actual.effect_root(fn)
        let dispose: (() => void) | undefined
        startup.roots.push(() => { dispose = actual.effect_root(fn); startup.dispose.push(dispose) })
        return () => dispose?.()
    } }
})
vi.mock('../../src/ts/process/luaRuntime', async original => (await import('./happyDomLuaRuntime')).luaRuntimeWithNodeLoader(original))

import { language } from '../../src/lang'
import { generationCancellation, reserveGeneration } from '../../src/ts/process/generationState'
import { sendChat } from '../../src/ts/process/index.svelte'
import { registerMCPModule, unregisterMCPModule } from '../../src/ts/process/mcp/pluginmcp'
import { encodeToolCall, type ToolCallTarget } from '../../src/ts/process/mcp/mcp'
import { getCurrentChat } from '../../src/ts/storage/database.svelte'
import { getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { registerGeneratingConversation } from '../../src/ts/storage/generatingConversationRegistry'
import { LLMFormat } from '../../src/ts/model/types'
import { runBodyIntercepters } from '../../src/ts/process/nativePluginHost'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { bodyIntercepterStore } from '../../src/ts/stores.svelte'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import {
    compactRoots, databaseFor, installCase, observeAlerts, readBase, startFixture, storedConversation, storedRecords,
    tsSources, withoutOrigins, type Fixture, type RecordValue,
} from './openaiOracleSupport'

function completion(content: string, call?: { id: string; name: string; args: RecordValue }) {
    const tool_calls = call ? [{ id: call.id, type: 'function', function: { name: call.name, arguments: JSON.stringify(call.args) } }] : undefined
    return { status: 200, body: { choices: [{ message: { role: 'assistant', content, ...(tool_calls && { tool_calls }) } }] } }
}

const replies = {
    roll: completion('Let me roll.', { id: 'call_1', name: 'rollDice', args: { notation: '2d6' } }),
    again: completion('One more roll.', { id: 'call_2', name: 'rollDice', args: { notation: '2d6' } }),
    rolled: completion('You rolled 5.'),
    lookup: completion('Looking up.', { id: 'call_remote', name: 'lookup', args: { query: 'cats' } }),
    nextLookup: completion('Checking again.', { id: 'call_again', name: 'lookup', args: { query: 'dogs' } }),
    found: completion('Found it.'),
    missing: completion('No matching tool.'),
    failure: { status: 500, body: { error: { message: 'Synthetic provider failure.' } } },
}

function streamed(reply: ReturnType<typeof completion>) {
    const { content, tool_calls } = reply.body.choices[0].message
    const event = (delta: RecordValue) => 'data: ' + JSON.stringify({ choices: [{ index: 0, delta }] }) + '\n\n'
    return (content ? event({ content }) : '') +
        (tool_calls ? event({ tool_calls: tool_calls.map((call, index) => ({ index, ...call })) }) : '') +
        'data: [DONE]\n\n'
}

type Case = {
    id: string; responses: (keyof typeof replies)[]; server?: 'lookup' | 'bad-name' | 'bad-list'
    retries?: number; genTime?: number; stop?: boolean; intercept?: boolean; stream?: boolean
}
const set = readOracleCases<Case>('native-generation/tool-send-chat', 'send')
const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
const direct = 'https://api.openai.com/v1/chat/completions'
const path = '/v1/chat/completions'
const key = 'synthetic-tool-send-chat-key'

async function capture(entry: Case, fixture: Fixture) {
    const { id, server } = entry
    const remote = server ? {
        tools: server === 'bad-list' ? {} : [{
            name: server === 'bad-name' ? 17 : 'lookup', description: 'Synthetic lookup.',
            inputSchema: { type: 'object', properties: { query: { type: 'string' } }, required: ['query'] },
        }],
        content: [{ type: 'text', text: 'First fact.' }, { type: 'text', text: 'Second fact.' }],
    } : null
    const url = remote ? fixture.origin + '/mcp' : 'internal:dice'
    const runtime = await installCase(databaseFor(base, {
        root: {
            openAIKey: key, usePlainFetch: true, useStreaming: entry.stream ?? false, requestRetrys: entry.retries ?? 0, genTime: entry.genTime ?? 1,
            rememberToolUsage: true, simplifiedToolUse: false, removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
            modules: [{ name: 'Synthetic tool', description: '', id: 'synthetic-tool', lorebook: [], mcp: { url } }],
            enabledModules: ['synthetic-tool'],
        },
        preset: { aiModel: 'gpt41-mini', forceReplaceUrl: 'https://synthetic-proxy.invalid/unused' },
    }), 'tool-send-' + id, () => {
        startup.ready = true
        for (const activate of startup.roots.splice(0)) activate()
    })
    const database = await storedRecords()
    const before = (await storedConversation()).message
    const controller = new AbortController()
    // As on the chat screen, release the reservation even when listing throws out of Send.
    const reservation = reserveGeneration(() => controller.abort())
    if (!reservation) throw new Error(id + ' could not reserve a send')
    const random = vi.spyOn(Math, 'random')
    const forward = globalThis.fetch
    const responses = entry.responses.map(name => entry.stream && name !== 'failure' ? streamed(replies[name]) : replies[name])
    let provider = 0
    let unexpected = false
    // Forward only to the owned fixture. The real MCP client chooses RPC IDs and sends the handshake and calls.
    const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const href = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        if (href === direct) {
            const name = entry.responses[provider++]
            if (entry.stop && provider === 2) {
                fixture.hold()
                const pending = forward(fixture.origin + path, init)
                await fixture.waitForRequests(2)
                const stop = get(generationCancellation)
                if (!stop) throw new Error('Stop was unavailable during the follow-up')
                stop()
                return pending
            }
            if (name) {
                const reply = responses[provider - 1]
                fixture.setReply(typeof reply === 'string'
                    ? { kind: 'text', status: 200, contentType: 'text/event-stream', body: reply }
                    : { kind: 'json', ...reply })
                const response = await forward(fixture.origin + path, init)
                if (name === 'roll' || name === 'again') random.mockReturnValueOnce(0.5).mockReturnValueOnce(0)
                return response
            }
        }
        if (remote && href === url) {
            const body = init?.body
            if (typeof body !== 'string' && !ArrayBuffer.isView(body)) throw new Error('Missing RPC body')
            const rpc = JSON.parse(typeof body === 'string' ? body : new TextDecoder().decode(body))
            const answers: RecordValue = {
                initialize: { protocolVersion: '2025-03-26', capabilities: { tools: {} }, serverInfo: { name: 'Synthetic', version: '1' } },
                'notifications/initialized': null, 'tools/list': { tools: remote.tools }, 'tools/call': { content: remote.content },
            }
            if (Object.hasOwn(answers, rpc.method)) {
                fixture.setReply({ kind: 'json', body: { jsonrpc: '2.0', id: rpc.id, result: answers[rpc.method] } })
                return forward(url, init)
            }
        }
        unexpected = true
        throw new Error('Unexpected tool fixture request')
    })
    const inputs: { label: string; body: RecordValue | string }[] = []
    const rounds: { label: string; body: RecordValue | string; answer: string }[] = []
    let recording = true
    const plugin = 'synthetic-tool-interceptor'
    if (entry.intercept) bodyIntercepterStore.push({ id: plugin, callback: async (body: RecordValue | string, label: string) => {
        if (recording) inputs.push({ label, body: JSON.parse(JSON.stringify(body)) })
        if (typeof body === 'string') return JSON.stringify({ ...JSON.parse(body), label })
        body.counter = Number(body.counter ?? 0) + 1
        if (body.counter === 2) throw new Error('Synthetic follow-up interceptor failure.')
        return { ...body, replacement: true }
    } })
    const alerts = observeAlerts()
    let returned: boolean | null
    let thrown: string | null = null
    try {
        resetScriptCache()
        returned = await sendChat({ historyLimit: false, signal: controller.signal }, reservation).catch(error => {
            if (server !== 'bad-list' || !(error instanceof TypeError)) throw error
            thrown = String(error)
            return null
        })
        reservation.release()
        await runtime.flushPendingDataLocally('tool-send-result-' + id)
        await alerts.drain()
        recording = false
        for (const input of inputs) {
            const answer = await runBodyIntercepters(input.label, structuredClone(input.body), undefined, !entry.stream)
            rounds.push({ ...input, answer })
        }
    } finally {
        reservation.release()
        fetch.mockRestore()
        random.mockRestore()
        alerts.unsubscribe()
        if (entry.intercept) bodyIntercepterStore.splice(bodyIntercepterStore.findIndex(item => item.id === plugin), 1)
        fixture.release()
    }
    expect(unexpected, id).toBe(false)
    const chat = fixture.requests.filter(request => request.path === path)
    const requests = chat.map(request => request.json)
    const events = fixture.requests.map(request => request.path === path ? 'chat' : request.json.method)
    const remoteMethods = events.filter(method => method !== 'chat')
    expect(chat, id).toHaveLength(responses.length + Number(!!entry.stop))
    for (const request of chat) expect(request.headers.authorization, id).toBe('Bearer ' + key)
    if (remote) expect(remoteMethods, id).toEqual(['initialize', 'notifications/initialized', 'tools/list',
        ...(server === 'lookup' ? entry.responses.filter(name => name === 'lookup' || name === 'nextLookup').map(() => 'tools/call') : [])])
    const saved = await storedConversation()
    expect(saved.message.slice(0, before.length), id).toEqual(before)
    const text = saved.message.length > before.length ? saved.message.at(-1)!.data : null
    const toolCalls = saved.toolCalls ?? {}
    const messages = alerts.shown.map(alert => alert.msg)
    const rowless = ['listing-error', 'multigen', 'cancelled', 'failed'].includes(id)
    expect(saved.message, id).toHaveLength(before.length + Number(!rowless))
    if (id === 'multigen') expect(messages.join(' '), id).toContain('MultiGen mode cannot be used with tool calls.')
    if (id === 'partial' || id === 'stream-failed') expect(messages, id).toContain('Failed to fetch model response after tool execution')
    if (id === 'malformed') expect(requests[1].messages.at(-1).content, id).toBe('No tool found with name: lookup')
    if (id === 'stream-failed') {
        expect(text, id).toBe('Looking up.')
        expect(requests[2], id).toEqual(requests[1])
    } else if (entry.stream) {
        expect(returned, id).toBe(true)
        expect(text, id).toContain(server ? 'Found it.' : 'You rolled 5.')
        expect(text, id).toContain(server ? '<tool_call>call_remote' : '<tool_call>call_1')
        if (entry.intercept) {
            expect(rounds.map(round => round.label), id + ': Streamed Chat interceptor labels').toEqual(['openai_streaming', 'openai_tool'])
            for (const [i, round] of rounds.entries()) {
                expect(typeof round.body, id).toBe('string')
                expect(JSON.parse(JSON.parse(round.answer).value), id).toEqual(requests[i])
            }
        }
    }
    if (id === 'interceptor') {
        expect(requests[0], id).toMatchObject({ counter: 1, replacement: true })
        expect(requests[1].counter, id).toBe(2)
        expect(requests[1], id).not.toHaveProperty('replacement')
        expect(requests[2], id).toMatchObject({ counter: 3, replacement: true })
        expect(rounds, id).toHaveLength(3)
        for (const [i, round] of rounds.entries()) {
            const { value } = JSON.parse(round.answer)
            expect(value.replacement ?? value.body, id).toEqual(requests[i])
        }
    }
    if (!server && id !== 'failed') {
        expect(toolCalls.call_1?.response[0], id).toMatchObject({ text: 'Rolled 2d6: 5 (Details: 2d6: [4, 1] = 5)' })
    }
    if (id === 'retry') expect(Object.keys(toolCalls), id).toEqual(['call_1', 'call_2'])
    if (id === 'remote' || id === 'stream-remote' || id === 'stream-failed') {
        const call = fixture.requests.find(request => request.json.method === 'tools/call')
        expect(call?.json.params, id).toEqual({ name: 'lookup', arguments: { query: 'cats' } })
        expect(toolCalls.call_remote?.response, id).toEqual(remote!.content)
        if (id === 'stream-remote') {
            expect(toolCalls.call_again?.response, id).toEqual(remote!.content)
            expect(text, id).toContain('<tool_call>call_again')
        }
    }
    return withoutOrigins(JSON.parse(JSON.stringify({ database, requests, replies: responses, remote, remoteMethods,
        events, rounds, returned, thrown, toolCalls, text, alerts: messages,
        ...(id === 'failed' && { httpError: language.errors.httpError }),
    })), fixture)
}

it.each([
    ['OpenAI', LLMFormat.OpenAICompatible, path],
    ['Gemini', LLMFormat.GoogleCloud, '/gemini'],
    ['Responses', LLMFormat.OpenAIResponseAPI, '/v1/responses'],
] as const)('stores a delayed %s stream call only in the original chat after Stop and navigation', async (family, format, endpoint) => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const { fixture, dispose } = await startFixture()
    const identifier = 'plugin:synthetic-delayed'
    const args = { query: 'cats' }
    const other = { call: { id: 'late', name: 'other', arg: '{}' }, response: [{ type: 'text' as const, text: 'Unrelated.' }] }
    const google = family === 'Gemini'
    const event = {
        Gemini: { candidates: [{ content: { role: 'model', parts: [{ functionCall: { id: 'late', name: 'lookup', args } }] }, finishReason: 'STOP' }] },
        Responses: { type: 'response.output_item.done', output_index: 0, item: { type: 'function_call', id: 'fc_1',
            call_id: 'late', name: 'lookup', arguments: JSON.stringify(args), status: 'completed' } },
        OpenAI: { choices: [{ index: 0, delta: { tool_calls: [{ index: 0, id: 'late', type: 'function',
            function: { name: 'lookup', arguments: JSON.stringify(args) } }] } }] },
    }[family]
    fixture.script([{ kind: 'text', status: 200, contentType: 'text/event-stream',
        body: 'data: ' + JSON.stringify(event) + '\n\n' + (google ? '' : 'data: [DONE]\n\n') }, { kind: 'error' }])
    const database = databaseFor(base, {
        root: { usePlainFetch: true, useStreaming: true, requestRetrys: 0, rememberToolUsage: true,
            streamingDisplayOptimizationMode: 'off', customTokenizer: 'o200k_base',
            modules: [{ name: 'Synthetic tool', description: '', id: 'synthetic-tool', lorebook: [], mcp: { url: identifier } }],
            enabledModules: ['synthetic-tool'] },
        preset: { aiModel: 'reverse_proxy', customAPIFormat: format,
            forceReplaceUrl: fixture.origin + endpoint, customProxyRequestModel: 'synthetic-model' },
    })
    database.characters[0].chats.push({ id: 'other', name: 'Other', message: [], note: '', localLore: [], toolCalls: { late: other } })
    let started = false
    let release!: () => void
    const tool = new Promise<void>(resolve => { release = resolve })
    const controller = new AbortController()
    const alerts = observeAlerts()
    try {
        const runtime = await installCase(database, 'delayed-' + family, () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        })
        await registerMCPModule({ identifier, name: 'Synthetic', version: '1', description: '' },
            async () => [{ name: 'lookup', description: 'Synthetic lookup', inputSchema: { type: 'object', properties: { query: { type: 'string' } } } }],
            async () => { started = true; await tool; return [{ type: 'text', text: 'Late result.' }] })
        const reservation = reserveGeneration(() => controller.abort())
        if (!reservation) throw new Error('Could not reserve delayed send')
        resetScriptCache()
        const pending = sendChat({ historyLimit: false, signal: controller.signal }, reservation)
        try {
            await vi.waitFor(() => expect(started).toBe(true), { timeout: 10_000 })
            get(generationCancellation)!()
            expect(await pending).toBe(false)
        } finally {
            controller.abort()
            reservation.release()
        }
        expect(await runtime.activateConversation('other')).toBe(true)
        expect(getCurrentChat().id).toBe('other')
        release()
        await vi.waitFor(async () => {
            const saved = await storedConversation()
            expect(saved.toolCalls?.late?.response, 'Delayed result on the original chat').toEqual([{ type: 'text', text: 'Late result.' }])
        }, { timeout: 10_000 })
        await runtime.flushPendingDataLocally('late-' + family)
        expect(getCurrentChat().toolCalls).toEqual({ late: other })
        const second = await getPersistentDataStore().readConversationMetadata('character', 'other')
        expect(second?.value.conversation.toolCalls).toEqual({ late: other })
    } finally {
        release()
        await unregisterMCPModule(identifier)
        await alerts.drain()
        alerts.unsubscribe()
        await dispose()
    }
}, 30000)

it('defers an old receipt behind a newer send and keeps its newer record on an ID collision', async () => {
    const runtime = await installCase(databaseFor(base, {}), 'late-collision', () => {
        startup.ready = true
        for (const activate of startup.roots.splice(0)) activate()
    })
    const target: ToolCallTarget = { characterId: 'character', conversationId: 'conversation', authorityEpoch: runtime.getStorageAuthorityEpoch(),
        ownsReservation: () => false, isCurrent: () => false }
    const release = registerGeneratingConversation({ characterId: target.characterId, conversationId: target.conversationId })
    const record = { call: { id: 'duplicate', name: 'lookup', arg: '{}' }, response: [{ type: 'text' as const, text: 'Newer.' }] }
    const distinct = { call: { ...record.call, id: 'distinct' }, response: [{ type: 'text' as const, text: 'Late.' }] }
    const pending = Promise.all([
        encodeToolCall({ ...record, response: distinct.response }, target),
        encodeToolCall(distinct, target),
    ])
    try {
        await runtime.flushPendingDataLocally('wait-for-newer-generation')
        expect((await storedConversation()).toolCalls ?? {}).toEqual({})
        await encodeToolCall(record)
        await runtime.flushPendingDataLocally('newer-generation-record')
    } finally { release() }
    await pending
    expect((await storedConversation()).toolCalls, 'Newer tool record on the same chat').toEqual({ duplicate: record, distinct })
})

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

it('captures Chat tool rounds and stored records from real Send', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const results: { database: { root?: RecordValue } }[] = []
    for (const entry of set.cases) {
        const { fixture, dispose } = await startFixture()
        try { results.push(await capture(entry, fixture)) }
        catch (cause) {
            if (cause instanceof Error && cause.name === 'AssertionError') throw cause
            throw new Error('Tool send failed in ' + entry.id, { cause })
        }
        finally { await dispose() }
    }
    expect(settleOracle(set, compactRoots(results), { generator: import.meta.url, tsSources: [
        ...tsSources, 'src/ts/process/mcp/mcp.ts', 'src/ts/process/mcp/mcplib.ts', 'src/ts/process/mcp/dice.ts',
        'src/ts/process/nativePluginHost.ts', 'src/ts/process/nativePluginHostCalls.ts', 'src/ts/process/nativePluginHostWire.ts', 'src/ts/storage/activeConversationSession.ts',
    ] })).toMatch(/written|matched/)
}, 120000)
