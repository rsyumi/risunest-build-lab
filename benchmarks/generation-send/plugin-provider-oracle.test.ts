import { afterEach, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { language } from '../../src/lang'
import { alertStore, selectedCharID } from '../../src/ts/stores.svelte'
import { characterFormatUpdate } from '../../src/ts/characters'
import { getModelInfo, LLMFormat } from '../../src/ts/model/modellist'
import { executePluginV3, getV3PluginInstance, loadV3Plugins, type RisuaiAPIV3 } from '../../src/ts/plugins/apiV3/v3.svelte'
import { capturePluginParticipation, type PluginV2ProviderArgument, type RisuPlugin } from '../../src/ts/plugins/plugins.svelte'
import { localforageInstance } from '../../src/ts/plugins/localforage.testSupport'
import { startNativePluginHost } from '../../src/ts/process/nativePluginHost'
import { requestChatData } from '../../src/ts/process/request/request'
import { applyConversationPresetBinding, deriveEffectivePresetMirrors, getDatabase, normalizeDatabaseDefaults,
    setDatabase } from '../../src/ts/storage/database.svelte'
import type { NativeHostAnswerPart, NativeHostCall, NativeHostExchange } from '../../src/ts/storage/nativeGeneration'
import { createLocalPluginPermissionStore, installPluginPermissionStore } from '../../src/ts/storage/nativePluginPermissions'
import { getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { deferred } from '../../src/ts/storage/saveCoordinator.testSupport'

const boundary = vi.hoisted(() => ({ native: false, invoke: vi.fn() }))
vi.mock('../../src/ts/platform', async () => (await import('../../src/ts/platform.testSupport')).platformModule(() => ({
    runtime: boundary.native ? 'tauri' : 'web', os: 'windows',
})))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), invoke: boundary.invoke,
}))
vi.hoisted(() => vi.useFakeTimers({ toFake: ['queueMicrotask'] }))
vi.runAllTicks()
vi.useRealTimers()

const fixture = JSON.parse(readFileSync('tests/fixtures/native-generation/ollama-text.json', 'utf8'))
const plugin: RisuPlugin = {
    name: 'synthetic-provider-oracle', version: '3.0', enabled: true, script: '',
    realArg: {}, arguments: {}, customLink: [], argMeta: {},
}
const name = 'synthetic'
const model = 'pluginmodel:::' + name
const prompt = [{ role: 'user' as const, content: 'Hello' }]
const settings = { temperature: 37, frequencyPenalty: 12, PresensePenalty: -24,
    top_k: 6, top_p: 0.8, min_p: 0.15, repetition_penalty: 1.1 }
const argument = { prompt_chat: prompt, mode: 'model', max_tokens: 64, bias: [],
    temperature: 0.37, frequency_penalty: 0.12, presence_penalty: -0.24,
    top_k: 6, top_p: 0.8, min_p: 0.15, repetition_penalty: 1.1 }

async function prepare({ custom = false, denied = false, bound = false, retries = 0 } = {}) {
    const preset = { ...fixture.preset, ...settings, aiModel: custom ? 'custom' : model,
        currentPluginProvider: custom ? name : 'other' }
    const db = normalizeDatabaseDefaults({
        ...fixture.root, requestRetrys: retries,
        botPresets: bound ? [fixture.preset, { ...preset, id: 'bound', temperature: 73 }] : [preset],
        characters: [{ ...fixture.character, chats: [{ ...fixture.conversation, message: fixture.messages,
            ...(bound && { promptPresetId: 'bound' }) }] }],
    })
    characterFormatUpdate(db.characters[0])
    deriveEffectivePresetMirrors(db)
    const store = getPersistentDataStore()
    await store.open()
    await store.replaceFromDatabase(db)
    setDatabase(await store.materializeDatabase())
    selectedCharID.set(0)
    const current = getDatabase()
    deriveEffectivePresetMirrors(current)
    await applyConversationPresetBinding(current, current.characters[0].chats[0])
    expect(current.aiModel).toBe(preset.aiModel)

    const permissions = createLocalPluginPermissionStore(() => localforageInstance(new Map()) as unknown as LocalForage)
    const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(plugin.script))
    const hash = Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, '0')).join('')
    for (const permission of denied ? ['replacer'] : ['provider', 'replacer']) {
        await permissions.grant(hash, permission)
        await permissions.recordGrant(plugin.name, permission, Date.now())
    }
    installPluginPermissionStore(permissions)
    await executePluginV3(plugin)
    return Reflect.get(getV3PluginInstance(plugin.name)!.host, 'apiFactory') as RisuaiAPIV3
}

afterEach(async () => {
    boundary.native = false
    await loadV3Plugins([])
    installPluginPermissionStore(null)
})

const request = () => requestChatData({ formated: structuredClone(prompt), bias: {}, tools: [] }, 'model')
const provider = (input = argument): NativeHostCall => ({ kind: 'provider', name, argument: structuredClone(input) })

// Only the Tauri exchange is synthetic. Both routes invoke the registered v3 wrapper.
async function pump(call: NativeHostCall, stopOnDelta = false) {
    const units: unknown[] = []
    const observation = deferred<NativeHostExchange>()
    boundary.invoke.mockImplementation(async (command: string, { serve, answer }: { serve: boolean, answer?: NativeHostAnswerPart }) => {
        expect(command).toBe('native_generation_host_exchange')
        if (!serve) return observation.promise
        if (!answer) return { state: 'call', id: '1', call }
        const unit = JSON.parse(answer.text)
        expect(unit.ok).toBe(true)
        units.push(unit.value)
        if (stopOnDelta && unit.value.kind === 'delta') {
            observation.resolve({ state: 'cancelled', id: '1' })
        }
        return { state: answer.chunk ? 'more' : 'closed' }
    })
    boundary.native = true
    const host = startNativePluginHost({ epoch: '1', sequence: '1' })
    try {
        await host.finished
        return units
    } finally {
        observation.resolve({ state: 'closed' })
        boundary.native = false
    }
}

it.each(['success', 'fail', 'falsy', 'throw', 'missing', 'denied', 'failed stream', 'string stream'] as const)(
    'matches the TypeScript provider result for %s', async outcome => {
        const api = await prepare({ custom: outcome === 'missing', denied: outcome === 'denied' })
        const seen: PluginV2ProviderArgument[] = []
        if (outcome !== 'missing') await api.addProvider(name, async arg => {
            seen.push(arg)
            if (outcome === 'throw') throw new Error('synthetic exception')
            if (outcome === 'string stream') return { success: false, content: new ReadableStream<string>({
                start(controller) { controller.enqueue('typed failure'); controller.close() },
            }) }
            if (outcome === 'falsy') return null!
            if (outcome === 'failed stream') return { success: false, content: new ReadableStream({
                start(controller) { controller.enqueue(new TextEncoder().encode('failed body')); controller.close() },
            }) as unknown as ReadableStream<string> }
            return { success: outcome === 'success', content: 'synthetic response' }
        })
        const unsubscribe = alertStore.subscribe(alert => {
            if (alert.type === 'ask') alertStore.set({ type: 'none', msg: 'no' })
        })
        try {
            const result = await request()
            const expected = {
                success: 'synthetic response', fail: 'synthetic response', falsy: language.errors.unknownModel,
                throw: 'Plugin Error from other: {}', missing: language.pluginProviderNotFound,
                // happy-dom accepts string bodies. Both routes read the same Response implementation.
                'string stream': 'typed failure',
                denied: language.pluginProviderPermissionDenied, 'failed stream': 'failed body',
            }[outcome]
            expect(result).toMatchObject({ type: outcome === 'success' ? 'success' : 'fail',
                model: outcome === 'missing' ? 'custom' : model, result: expected })
            if (outcome === 'missing') {
                // A provider registered after reservation must not acquire the pending prompt.
                await api.addProvider(name, async arg => { seen.push(arg); return { success: true, content: 'too late' } })
            }
            const call: NativeHostCall = outcome === 'missing' ? { kind: 'provider', name, argument: null } : provider()
            expect(await pump(call)).toEqual([{ kind: result.type, value: result.result }])
            const delivered = { ...argument, mode: 'v3' }
            expect(seen).toEqual(outcome === 'denied' || outcome === 'missing' ? [] : [delivered, delivered])
        } finally { unsubscribe() }
    })

it('reapplies the replacer cumulatively on retry with the bound chat preset', async () => {
    const api = await prepare({ retries: 1, bound: true })
    const seen: PluginV2ProviderArgument[] = []
    await api.addRisuReplacer('beforeRequest', messages => messages.map(m => ({ ...m, content: m.content + '!' })))
    await api.addProvider(name, async arg => {
        seen.push(arg)
        return { success: arg.prompt_chat[0].content === 'Hello!!', content: 'retry response' }
    })
    expect(await request()).toMatchObject({ type: 'success', result: 'retry response' })
    const attempts = seen.splice(0)
    let messages = prompt
    for (const kind of ['fail', 'success']) {
        const [next] = await pump({ kind: 'replacerBeforeRequest', mode: 'model', messages })
        messages = next as typeof prompt
        expect(await pump(provider({ ...argument, temperature: 0.73, prompt_chat: messages })))
            .toEqual([{ kind, value: 'retry response' }])
    }
    expect(seen).toEqual(attempts)
})

it('uses the registered model id for separate parameters', async () => {
    const api = await prepare()
    const db = getDatabase()
    db.seperateParametersEnabled = db.seperateParametersByModel = true
    db.seperateParameters.overrides = { [model]: {
        temperature: 51, frequency_penalty: -7, presence_penalty: 49, top_k: 8, top_p: 0.9, min_p: 0, repetition_penalty: 1,
    } }
    const override = { ...argument, temperature: 0.51, frequency_penalty: -0.07, presence_penalty: 0.49,
        top_k: 8, top_p: 0.9, min_p: 0, repetition_penalty: 1 }
    await api.addProvider(name, async arg => ({ success: true, content: JSON.stringify(arg) }))
    const result = await request()
    expect(result.type).toBe('success')
    expect(JSON.parse(String(result.result))).toEqual({ ...override, mode: 'v3' })
    const [reply] = await pump(provider(override))
    expect(reply).toMatchObject({ kind: 'success' })
    expect(JSON.parse((reply as { value: string }).value)).toEqual({ ...override, mode: 'v3' })
})

it('retries a missing per-model parameter set without dispatching a provider', async () => {
    const api = await prepare({ retries: 1 })
    const db = getDatabase()
    db.seperateParametersEnabled = db.seperateParametersByModel = true
    db.seperateParameters.overrides = {}
    const seen: string[] = []
    await api.addRisuReplacer('beforeRequest', messages => { seen.push('before'); return messages })
    await api.addProvider(name, async () => { seen.push('provider'); return { success: true, content: 'unexpected' } })
    expect(await request()).toEqual({ type: 'fail', model, result: 'Plugin Error from other: {}' })
    expect(seen).toEqual(['before', 'before'])
})

it.each([undefined, 'llama', 'cl100k_base', 'o200k_base', 'custom'])('captures custom tokenizer %s for a provider request', async tokenizer => {
    const api = await prepare({ custom: true })
    await api.addProvider(name, async arg => ({ success: true, content: arg.prompt_chat[0].content }), { tokenizer })
    expect(capturePluginParticipation().provider).toEqual({ name, registered: true, tokenizer, tokenizerFunction: false })
    expect(await request()).toMatchObject({ model: 'custom', type: 'success', result: 'Hello' })
    expect(await pump(provider())).toEqual([{ kind: 'success', value: 'Hello' }])
})

it('leaves an unregistered plugin model to the compatible TypeScript route', async () => {
    await prepare()
    expect(capturePluginParticipation().provider).toMatchObject({ name, registered: false })
    expect(getModelInfo(model).format).toBe(LLMFormat.OpenAICompatible)
})

it.each(['end', 'error', 'stop'])('matches cumulative TypeScript stream output until %s', async outcome => {
    const api = await prepare()
    const cancelled: boolean[] = []
    await api.addProvider(name, async () => {
        let first = true
        return { success: true, content: new ReadableStream<string>({
            pull(controller) {
                if (first) { first = false; controller.enqueue('First'); return }
                if (outcome === 'stop') return
                if (outcome === 'error') throw new Error('Synthetic stream failure')
                controller.enqueue(' second')
                controller.close()
            },
            cancel() { cancelled.push(true) },
        }, { highWaterMark: 0 }) }
    })
    const result = await request()
    if (result.type !== 'streaming') throw new Error('Expected a streaming provider')
    const reader = result.result.getReader()
    const first = await reader.read()
    expect(first.value).toEqual({ 0: 'First' })
    const expected: unknown[] = [{ kind: 'open' }, { kind: 'delta', value: first.value!['0'] }]
    if (outcome === 'stop') await reader.cancel()
    else if (outcome === 'error') {
        await expect(reader.read()).rejects.toThrow('Synthetic stream failure')
        expected.push({ kind: 'error', value: 'Synthetic stream failure' })
    } else {
        const second = await reader.read()
        expect(second.value).toEqual({ 0: 'First second' })
        expect((await reader.read()).done).toBe(true)
        expected.push({ kind: 'delta', value: second.value!['0'].slice(first.value!['0'].length) }, { kind: 'end' })
    }
    expect(await pump(provider(), outcome === 'stop')).toEqual(expected)
    expect(cancelled).toEqual(outcome === 'stop' ? [true, true] : [])
})
