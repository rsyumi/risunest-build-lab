import 'fake-indexeddb/auto'
import { IDBFactory, IDBKeyRange } from 'fake-indexeddb'
import { afterAll, afterEach, beforeEach, expect, it, onTestFinished, vi } from 'vitest'

const runtime = vi.hoisted(() => ({ tauri: false }))
const app = vi.hoisted(() => ({} as { request: typeof import('./request.native') }))
vi.mock('../../platform', async () => (await import('../../platform.testSupport')).platformModule(() => (
    runtime.tauri ? { runtime: 'tauri', os: 'windows' } : { runtime: 'web', os: 'windows' }
)))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), ...(await import('../../globalApi.testSupport')).tauriCoreModule(),
}))
// The app build answers every import of `request.ts` with its native sibling.
vi.mock('./request', () => ({
    selectRequestModel: (...args) => app.request.selectRequestModel(...args),
    requestChatData: (...args) => app.request.requestChatData(...args),
    requestPluginModel: (...args) => app.request.requestPluginModel(...args),
} satisfies Partial<typeof import('./request')>))
vi.mock('localforage', async () => (await import('../../plugins/localforage.testSupport')).localforageModule(new Map()))
// There is no mounted app to run the startup effects.
vi.mock('svelte/internal/client', async original => ({
    ...await original<typeof import('svelte/internal/client')>(), effect_root: () => () => {},
}))

import { invoke } from '@tauri-apps/api/core'
import { tick } from 'svelte'
import { language } from 'src/lang'
import { type ConversationViewportKey, PersistentConversationViewportSource } from '../../conversationViewportSource'
import { LLMFormat, LLMTokenizer } from '../../model/types'
import { getCurrentCharacter, getDatabase, setDatabaseLite, type character, type Database } from '../../storage/database.svelte'
import { loadDeviceSettings } from '../../storage/deviceSettings'
import { pluginV2 } from '../../plugins/plugins.svelte'
import type { NativeHostAnswerPart, NativeHostExchange } from '../../storage/nativeGeneration'
import type { BlobStore } from '../../storage/blobStore'
import { IndexedDbPersistentDataStore } from '../../storage/indexedDbPersistentDataStore'
import { configureActiveBlobStore } from '../../storage/platformBlobStore'
import { deferred } from '../../storage/saveCoordinator.testSupport'
import type { SelectedConversationTarget } from '../../storage/activeWorkingSet.svelte'
import { getPersistentDataRuntime } from '../../storage/persistentDataRuntime.svelte'
import { createStorageMutationGate } from '../../storage/storageMutationGate'
import { fixtureDatabase } from '../../storage/tests/persistentDataFixtures'
import { WindowedConversationOverlay } from '../../storage/windowedConversationOverlay'
import { selectedCharID } from '../../stores.svelte'
import { executePluginV3, loadV3Plugins } from '../../plugins/apiV3/v3.svelte'
import { configurePluginStartup, pluginStartupState } from '../../plugins/pluginStartupGate'
import { clearLLMCache, getLLMCache, importLLMCacheFromJSON, runTranslator, setLLMCache, translate, translateHTML, type TranslateHTMLContext } from '../../translator/translator'
import { AIAccessClient } from '../mcp/aiaccess'
import { RisuAccessClient } from '../mcp/risuaccess'
import { mcpToolSwitches, type McpToolUse } from '../mcp/toolUse'
import { createHypaV3Preset, summarize } from '../memory/hypav3'
import { summarize as summarizeInApp } from '../memory/hypav3.native'
import { requestScriptChatData } from '../outputScriptConversation'
import { stableDiff } from '../stableDiff'
import { buildImageTranslationRequest } from './imageTranslation'
import { requestChatData, requestPluginModel, type requestDataResponse } from './request'
import * as nativeRequest from './request.native'
import { readSingleReply } from './singleReply'

const canvasPng = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII='
const input = () => ({ nativeAux: true, formated: [{ role: 'user' as const, content: 'sky' }], bias: {} })
const success = { type: 'success', result: 'native reply', model: 'synthetic' }
const aborted = { type: 'fail', result: 'Aborted' }

type AuxExchange = { requestId: string; serve: boolean; answer: NativeHostAnswerPart | null }

// The ids of the requests the page said it serves, and of those it listened to.
const announced = new Set<string>()
const listened = new Set<string>()

function bridge(reply: (request: Record<string, any>, progress?: { onmessage(text: string): void }) => unknown, onCancel?: (id: string) => void,
    exchange?: (args: AuxExchange) => NativeHostExchange | Promise<NativeHostExchange>, onBans?: (args: unknown) => boolean) {
    vi.mocked(invoke).mockImplementation((async (command: string, args?: Record<string, any>) => {
        switch (command) {
            case 'pds_begin_plugin_claim_session': return null
            case 'native_asset_bytes_probe': return false
            case 'native_generation_host_init': return
            case 'pds_read_revision': return 42
            case 'native_generation_aux_request':
                if (args!.request.pageServes) announced.add(args!.request.requestId)
                return reply(args!.request, args!.progress)
            case 'native_generation_aux_cancel': return onCancel?.(args!.requestId)
            case 'native_generation_aux_bans':
                if (!onBans) throw new Error('Unexpected character set rules')
                return onBans(args)
            case 'native_generation_aux_host_exchange':
                if (!exchange) throw new Error('Unexpected auxiliary host exchange')
                if (args!.serve) listened.add(args!.requestId)
                return exchange(args as AuxExchange)
            case 'native_mcp_order': return []
            case 'text_cbs': return { revision: 42, texts: args!.request.texts.map(({ text }: { text: string }) => ({ text, writes: [], reads: [], untracked: false })) }
            default: throw new Error('Unexpected command ' + command)
        }
    }) as typeof invoke)
}

app.request = nativeRequest
vi.stubGlobal('__TAURI_INTERNALS__', { transformCallback: () => 1 })
afterAll(() => { vi.unstubAllGlobals() })

beforeEach(() => {
    vi.mocked(invoke).mockClear()
    listened.clear()
    announced.clear()
    runtime.tauri = true
    const markers = new Map<string, string>()
    loadDeviceSettings({
        getItem: key => markers.get(key) ?? null, setItem: (key, value) => { markers.set(key, value) },
        removeItem: key => { markers.delete(key) }, flush: async () => {},
    })
    setDatabaseLite({
        aiModel: 'echo_model', subModel: 'echo_model', echoMessage: 'local reply', requestRetrys: 0,
        botPresets: [{ id: 'preset' }], botPresetsId: 0,
        characters: [{ chaId: 'character', chatPage: 0, chats: [{ id: 'chat' }], triggerscript: [] }],
    } as unknown as Database)
    selectedCharID.set(0)
    bridge(() => success)
})

afterEach(async () => {
    expect(listened).toEqual(announced)
    await loadV3Plugins([])
    selectedCharID.set(-1)
    runtime.tauri = false
    vi.restoreAllMocks()
})

it.each([
    ['synthetic', language.risuNest.nativeGeneration.unsupported.replace('{0}', language.risuNest.nativeGeneration.anyPart)],
    ['limit:json-bytes', language.errors.requestTooLarge.replace('{0}', '90')],
    ['limit:request-bytes', language.errors.requestTooLarge.replace('{0}', '90')],
    ['limit:page-request', language.errors.requestTooLarge.replace('{0}', '45')],
    ['limit:stream-output-units', language.risuNest.nativeGeneration.replyLimit],
    ['limit:history', language.risuNest.nativeGeneration.longChat],
    ['limit:tools-page', language.risuNest.nativeGeneration.unsupported.replace('{0}', 'MCP')],
    ['limit:work', language.risuNest.nativeGeneration.unsupported.replace('{0}', language.risuNest.nativeGeneration.anyPart)],
])('fails a request that the native engine declines with %s', async (unsupported, result) => {
    const refused = { type: 'fail', result }
    bridge(() => ({ unsupported }))
    await expect(requestChatData(input(), 'submodel')).resolves.toEqual(refused)
    await expect(requestPluginModel({ formated: input().formated, bias: {}, blockPlugins: true }, 'model')).resolves.toEqual(refused)
})

it('sends text that is no valid Unicode with its replacement character', async () => {
    const sent: Record<string, any>[] = []
    bridge(request => {
        sent.push(request)
        return success
    })
    await expect(requestChatData({ ...input(), formated: [{ role: 'user', content: 'sky \uD800', name: '\uDC00' }] }, 'submodel')).resolves.toEqual(success)
    const arg = buildImageTranslationRequest('manual', '{{slot}}', '\uD800', canvasPng)
    await expect(requestChatData({ ...arg, schema: arg.schema + '\uD800' }, 'translate')).resolves.toEqual(success)
    expect(sent.map(request => request.messages[0])).toMatchObject([{ content: 'sky \uFFFD', name: '\uFFFD' }, { content: '\uFFFD' }])
    expect(sent[1].options.schema).toBe(arg.schema + '\uFFFD')
})

it('asks for the character of the caller after another one was opened', async () => {
    const sent: Record<string, any>[] = []
    bridge(request => {
        sent.push(request)
        return success
    })
    await expect(requestChatData({ ...input(), currentChar: { chaId: 'left' } as character }, 'submodel')).resolves.toEqual(success)
    selectedCharID.set(-1)
    await expect(requestChatData({ ...input(), currentChar: { chaId: 'left' } as character }, 'submodel')).resolves.toEqual(success)
    expect(sent).toMatchObject(Array(2).fill({ characterId: 'left', options: { hasCurrentChar: true } }))
})

it.each<[string, () => requestDataResponse, string[], unknown]>([
    ['streamed', () => ({ type: 'streaming', result: new ReadableStream({ start(controller) {
        for (const text of ['[00:00]', '[00:00] sky']) controller.enqueue({ 0: text, 1: 'another choice' })
        controller.close()
    } }) }), ['[00:00]', '[00:00] sky'], { type: 'success', result: '[00:00] sky' }],
    ['buffered', () => ({ type: 'success', result: '[00:00] sky' }), [], { type: 'success', result: '[00:00] sky' }],
    ['several choices', () => ({ type: 'multiline', result: [['char', '[00:00] sky'], ['char', 'other']] }), [], { type: 'success', result: '[00:00] sky' }],
    ['failed', () => ({ type: 'fail', result: 'server' }), [], { type: 'fail', result: 'server' }],
])('takes one text from a %s reply', async (_shape, reply, progress, result) => {
    const shown: string[] = []
    await expect(readSingleReply(reply(), text => { shown.push(text) })).resolves.toEqual(result)
    expect(shown).toEqual(progress)
})

it('summarizes through the native request', async () => {
    const db = getDatabase()
    db.hypaV3Presets = [createHypaV3Preset('Synthetic', { summarizationModel: 'subModel', reSummarizationPrompt: 'Merge' })]
    db.hypaV3PresetId = 0
    let sent: Record<string, any> | undefined
    bridge(request => {
        sent = request
        return { type: 'success', result: '<Thoughts>hidden</Thoughts> short' }
    })
    await expect(summarize([{ role: 'user', content: 'long' }], true, undefined, true)).resolves.toBe('short')
    expect(sent).toMatchObject({ mode: 'memory', options: { useStreaming: false, noMultiGen: true, hasCurrentChar: false },
        messages: [{ role: 'user', content: 'user: long' }, { role: 'system', content: 'Merge' }] })
})

const streamed = () => ({ ...input(), nativeAux: 'stream' as const, useStreaming: true, noMultiGen: true })

async function openStream(onCancel?: (id: string) => void) {
    const finished = deferred<unknown>()
    let sent: Record<string, any>
    bridge((request, progress) => {
        sent = request
        progress.onmessage('Low')
        return finished.promise
    }, onCancel)
    const response = await requestChatData(streamed(), 'model')
    if (response.type !== 'streaming') throw new Error('Expected a stream')
    return { finished, reader: response.result.getReader(), sent }
}

it('streams the text so far and ends with the whole reply', async () => {
    const { finished, reader, sent } = await openStream()
    expect(sent.options).toMatchObject({ acceptStream: true, useStreaming: true })
    await expect(reader.read()).resolves.toEqual({ done: false, value: { '0': 'Low' } })
    finished.resolve({ type: 'streaming', result: 'Low tide' })
    await expect(reader.read()).resolves.toEqual({ done: false, value: { '0': 'Low tide' } })
    await expect(reader.read()).resolves.toMatchObject({ done: true })
})

it('fails a stream that the provider breaks and cancels one the caller leaves', async () => {
    const broken = await openStream()
    await broken.reader.read()
    broken.finished.resolve({ type: 'fail', result: 'connection lost' })
    await expect(broken.reader.read()).rejects.toThrow('connection lost')

    const cancelled: string[] = []
    const left = await openStream(id => { cancelled.push(id) })
    await left.reader.cancel()
    expect(cancelled).toEqual([left.sent.requestId])
    left.finished.resolve(aborted)
})

it.each([success, { type: 'fail', result: 'server' }])('returns a buffered $type reply to a caller that takes a stream', async reply => {
    bridge(() => reply)
    await expect(requestChatData(streamed(), 'model')).resolves.toEqual(reply)
    // A stream without any text still ends as a stream.
    bridge(() => ({ type: 'streaming', result: '' }))
    const empty = await requestChatData(streamed(), 'model')
    await expect(readSingleReply(empty, () => {})).resolves.toEqual({ type: 'success', result: '' })
})

it('hands a caller that takes no stream the stream of a batch', async () => {
    bridge(() => ({ type: 'streaming', result: 'Low tide', model: 'claude' }))
    const reply = await requestChatData(input(), 'model')
    expect(reply).toMatchObject({ type: 'streaming', result: expect.any(ReadableStream), model: 'claude' })
    await expect(readSingleReply(reply, () => {})).resolves.toMatchObject({ type: 'success', result: 'Low tide' })
})

it('sends a script call with its images', async () => {
    const image = { type: 'image' as const, base64: canvasPng, width: 1, height: 1 }
    const requests: Record<string, any>[] = []
    bridge(request => {
        requests.push(request)
        return success
    })
    const call = (base64: string) => ({ formated: [{ role: 'user' as const, content: 'sky', multimodals: [{ ...image, base64 }] }], bias: {} })
    await expect(requestScriptChatData(call(canvasPng), 'model')).resolves.toEqual(success)
    expect(requests).toMatchObject([{ messages: [{ multimodals: [image] }] }])
    expect(requests[0].options).not.toHaveProperty('acceptStream')
    await requestScriptChatData(call(canvasPng), 'model', undefined, async () => ({ type: 'success', result: '' }))
    expect(requests[1].options).toMatchObject({ acceptStream: true })
    await expect(requestScriptChatData(call('https://synthetic.invalid/image.png'), 'model')).resolves.toEqual(success)
    expect(requests[2]).toMatchObject({ messages: [{ multimodals: [{ base64: 'https://synthetic.invalid/image.png' }] }] })
})

it('reads the settings again when a save lands before the request', async () => {
    let revision = 42
    const seen: [string, number][] = []
    bridge(request => {
        seen.push([request.requestId, request.expectedRevision])
        if (request.expectedRevision === revision && revision === 43) return success
        revision = 43
        return { stale: true }
    })
    const inner = vi.mocked(invoke).getMockImplementation()
    vi.mocked(invoke).mockImplementation((async (command: string, args?: any) =>
        command === 'pds_read_revision' ? revision : inner(command, args)) as typeof invoke)
    await expect(requestChatData(input(), 'submodel')).resolves.toEqual(success)
    expect(seen.map(([, expected]) => expected)).toEqual([42, 43])
    expect(seen[0][0]).not.toBe(seen[1][0])

    // The user reads why the request ends when saves keep landing, or when the open chat is no longer stored.
    const changed = { type: 'fail', result: language.risuSaveRevisionConflict }
    bridge(() => {
        revision++
        return { stale: true }
    })
    const ended = vi.mocked(invoke).getMockImplementation()
    vi.mocked(invoke).mockImplementation((async (command: string, args?: any) =>
        command === 'pds_read_revision' ? revision : ended(command, args)) as typeof invoke)
    await expect(requestChatData(input(), 'submodel')).resolves.toEqual(changed)
    bridge(() => ({ stale: true }))
    await expect(requestChatData(input(), 'submodel')).resolves.toEqual(changed)
})

it('runs a plugin before the AI Access request only while its caller allows it', async () => {
    const order: string[] = []
    const replace = (text: string) => {
        order.push('plugin')
        return text + '!'
    }
    pluginV2.replacerafterRequest.add(replace)
    const answered = deferred<string>()
    bridge(async () => ({ ...success, result: await answered.promise }), undefined, ({ serve, answer }) => {
        if (!serve) return new Promise(() => {})
        if (!answer) return { state: 'call', id: '1', call: { kind: 'replacerAfterRequest', text: 'sky', mode: 'otherAx' } }
        answered.resolve(JSON.parse(answer.text).value)
        return { state: 'closed' }
    })
    try {
        const dispatch = { signal: new AbortController().signal, beforePlugin: async () => { order.push('allowed') } }
        const [content] = await new AIAccessClient().callTool('runLLM', { model: 'lite', messages: input().formated }, dispatch)
        expect(content).toMatchObject({ type: 'text', text: JSON.stringify({ success: true, message: 'sky!' }) })
        expect(order).toEqual(['allowed', 'plugin'])
    } finally {
        pluginV2.replacerafterRequest.delete(replace)
    }
})

it('runs only the Risu Access tools for a request that offers them', async () => {
    getCurrentCharacter().name = 'Lighthouse'
    const tools = await new RisuAccessClient().getToolList()
    const request = async (calls: { entry?: string; action: string; [key: string]: unknown }[]) => {
        const answers: any[] = []
        const served = deferred<void>()
        let sent: Record<string, any>
        bridge(async request => {
            sent = request
            await served.promise
            return success
        }, () => { served.resolve() }, ({ serve, answer }) => {
            if (!serve) return new Promise(() => {})
            if (answer) answers.push(JSON.parse(answer.text))
            const call = calls[answers.length]
            if (call) return { state: 'call', id: String(answers.length + 1), call: { kind: 'mcp', entry: 'internal:risuai', ...call } as never }
            served.resolve()
            return { state: 'closed' }
        })
        const result = await requestChatData({ ...input(), tools, risuAccess: true }, 'otherAx')
        return { result, options: sent.options, answers }
    }
    const lookup = { action: 'call', name: 'risu-list-characters', arguments: { count: 1, offset: 0 } }
    const { result, options, answers } = await request([{ action: 'initialize' }, { action: 'list' }, lookup])
    expect(result).toEqual(success)
    expect(options).toMatchObject({ risuAccess: true })
    expect(answers).toMatchObject([{ value: true }, { value: tools }, { value: [{ type: 'text', text: expect.stringContaining('Lighthouse') }] }])
    // The page never opens another client for such a request.
    await expect(request([{ entry: 'internal:fs', action: 'initialize' }])).resolves.toMatchObject({
        result: { type: 'fail', result: language.risuNest.nativeGeneration.interrupted.replace('{0}', 'Unexpected native MCP call') }, answers: [],
    })
})

it.each<[McpToolUse | undefined, boolean, () => Promise<unknown>]>([
    ['script', true, () => requestScriptChatData({ formated: input().formated, bias: {} }, 'model')],
    ['memory', false, () => {
        getDatabase().hypaV3Presets = [createHypaV3Preset('Synthetic', { summarizationModel: 'subModel' })]
        getDatabase().hypaV3PresetId = 0
        return summarizeInApp([{ role: 'user', content: 'long' }], true)
    }],
    ['translation', false, () => {
        Object.assign(getDatabase(), { translatorType: 'llm', translatorPresets: [{ name: 'plain', prompt: 'Translate to {{slot}}', maxResponse: 251 }], translatorPresetId: 0 })
        return translateHTML('<p>tool tide</p>', false, '', 0, true)
    }],
    ['translation', false, () => requestChatData(buildImageTranslationRequest('manual', '{{slot}}', 'fr', canvasPng), 'translate')],
    ['emotion', false, () => stableDiff({ chaId: 'character', newGenData: { instructions: 'Draw', prompt: '{{slot}}', negative: '' } } as character, 'sky')],
    // The model call of the AI Access tool has no switch.
    [undefined, true, () => new AIAccessClient().callTool('runLLM', { model: 'lite', messages: input().formated })],
])('offers the module tools to a request with the %s switch only while it is on (default %s)', async (use, fallback, ask) => {
    const sent: { mcpTools?: boolean }[] = []
    const run = async (patch: Partial<Database>) => {
        Object.assign(getDatabase(), { enabledModules: ['dice'], modules: [{ id: 'dice', name: 'Dice', description: '', mcp: { url: 'internal:dice' } }], ...patch })
        bridge(request => {
            sent.push(request.options)
            return success
        }, undefined, ({ serve }) => serve ? { state: 'closed' } : new Promise(() => {}))
        await ask()
        return sent.splice(0).map(options => options.mcpTools ?? false)
    }
    // No other switch matters.
    const others = Object.fromEntries(Object.entries(mcpToolSwitches).filter(([name]) => name !== use).map(([, [key]]) => [key, !fallback]))
    expect(await run(others)).toEqual([fallback])
    if (!use) return
    const [key] = mcpToolSwitches[use]
    expect(await run({ [key]: true })).toEqual([true])
    expect(await run({ [key]: false })).toEqual([false])
    expect(await run({ [key]: true, enabledModules: [] })).toEqual([false])
})

it('stores the image a model answers with before the reply names it', async () => {
    const stored: [string, number[]][] = []
    let failure: Error | undefined
    configureActiveBlobStore(createStorageMutationGate(), {
        putNewInlayImage: async (key: string, data: Uint8Array) => {
            if (failure) throw failure
            stored.push([key, [...data]])
            return {}
        },
    } as unknown as BlobStore)
    const drawn = { ...success, result: 'Low tide.\n\n{{inlayeddata::drawn}}' }
    bridge(() => ({ ...drawn, images: [{ key: 'drawn', data: canvasPng.split(',')[1] }] }))
    await expect(requestChatData(input(), 'submodel')).resolves.toStrictEqual(drawn)
    expect(stored).toEqual([['drawn', [...Buffer.from(canvasPng.split(',')[1], 'base64')]]])
    // A plugin has the base model, and another plugin asks the model that draws.
    getDatabase().aiModel = 'pluginmodel:::base'
    pluginV2.providers.set('base', async () => ({ success: true, content: 'unexpected' }))
    onTestFinished(() => { pluginV2.providers.delete('base') })
    let served: unknown
    bridge(request => {
        served = [request.host.plugins.provider.name, request.pageServes]
        return { ...drawn, images: [{ key: 'drawn', data: canvasPng.split(',')[1] }] }
    })
    await expect(requestPluginModel({ formated: input().formated, bias: {}, staticModel: 'echo_model' }, 'model')).resolves.toStrictEqual(drawn)
    expect(served).toEqual(['base', false])
    expect(stored).toHaveLength(2)
    failure = new Error('synthetic full disk')
    await expect(requestChatData(input(), 'submodel')).rejects.toThrow('synthetic full disk')
})

it.each(['with the reply', 'through the plugin port'])('files a picture that arrives %s under the chat that was open when the request began', async way => {
    const place = (characterId: string, conversationId: string) => ({ characterId, conversationId }) as SelectedConversationTarget
    const open = vi.spyOn(getPersistentDataRuntime(), 'captureSelectedConversationTarget').mockReturnValue(place('character', 'chat'))
    const stored: unknown[] = []
    configureActiveBlobStore(createStorageMutationGate(), {
        putNewInlayImage: async (key: string, _data: Uint8Array, { metadata }: { metadata: unknown }) => {
            stored.push([key, metadata])
            return {}
        },
    } as unknown as BlobStore)
    const picture = { key: 'drawn', data: canvasPng.split(',')[1] }
    const port = way === 'through the plugin port'
    const ended = deferred<unknown>()
    const leave = () => { open.mockReturnValue(place('other', 'elsewhere')) }
    const replacer = (messages: unknown) => messages
    if (port) pluginV2.replacerbeforeRequest.add(replacer as never)
    onTestFinished(() => { pluginV2.replacerbeforeRequest.delete(replacer as never) })
    bridge(() => {
        if (port) return ended.promise
        leave()
        return { ...success, images: [picture] }
    }, undefined, ({ serve, answer }) => {
        if (answer) {
            ended.resolve(success)
            return { state: 'closed' }
        }
        if (!serve) return new Promise(() => {})
        leave()
        return { state: 'call', id: '1', call: { kind: 'storeInlay', ...picture } }
    })
    await expect(requestChatData(input(), 'submodel')).resolves.toStrictEqual(success)
    expect(stored).toEqual([['drawn', { createdAt: expect.any(Number), charId: 'character', chatId: 'chat' }]])
})

it('lets a plugin model stream to runLLMModel through the native request', async () => {
    const id = 'pluginmodel:::synthetic'
    pluginV2.providers.set('synthetic', async () => ({ success: true, content: new ReadableStream<string>({ start(controller) {
        for (const text of ['Low ', 'tide']) controller.enqueue(text)
        controller.close()
    } }) }))
    const units: unknown[] = []
    const ended = deferred<void>()
    let sent: Record<string, any>
    let offered = false
    bridge(async (request, progress) => {
        sent = request
        await ended.promise
        progress.onmessage('Low ')
        return { type: 'streaming', result: 'Low tide', model: id }
    }, () => { ended.resolve() }, ({ serve, answer }) => {
        if (!serve) return new Promise(() => {})
        if (answer) {
            const { value } = JSON.parse(answer.text)
            units.push(value)
            if (value.kind !== 'end') return { state: 'more' }
            ended.resolve()
            return { state: 'closed' }
        }
        if (offered) {
            ended.resolve()
            return { state: 'closed' }
        }
        offered = true
        return { state: 'call', id: '1', call: { kind: 'provider', name: 'synthetic',
            argument: { prompt_chat: input().formated, mode: 'model', bias: [], max_tokens: 1 } as never } }
    })
    try {
        const reply = await requestPluginModel({ formated: input().formated, bias: {}, staticModel: id }, 'model')
        expect(reply).toMatchObject({ type: 'streaming', model: id })
        expect(sent.host.plugins.requestProvider).toMatchObject({ name: 'synthetic', registered: true })
        await expect(readSingleReply(reply, () => {})).resolves.toEqual({ type: 'success', result: 'Low tide' })
        expect(units).toEqual([{ kind: 'open' }, { kind: 'delta', value: 'Low ' }, { kind: 'delta', value: 'tide' }, { kind: 'end' }])
    } finally {
        pluginV2.providers.delete('synthetic')
    }
})

async function startGuest() {
    await executePluginV3({
        name: 'model-guest', script: '', version: '3.0', arguments: {}, realArg: {}, customLink: [], argMeta: {},
    })
    const source = document.querySelector<HTMLIFrameElement>('iframe[data-risu-plugin-frame]')!.contentWindow!
    const send = (data: unknown) => window.dispatchEvent(new MessageEvent('message', { source, data }))
    const run = (options: Record<string, unknown>) => new Promise<{ result?: unknown, error?: string }>(resolve => {
        const reqId = crypto.randomUUID()
        vi.spyOn(source, 'postMessage').mockImplementation(reply => {
            if (reply.reqId === reqId) resolve(reply)
        })
        send({ type: 'CALL_ROOT', reqId, method: 'runLLMModel', args: [options] })
    })
    return { run, settle: () => send({ type: 'SCRIPT_SETTLED' }) }
}

async function modelGuest() {
    const { run, settle } = await startGuest()
    settle()
    return run
}

it('waits for a starting plugin, except for a request of a plugin', async () => {
    const { run, settle } = await startGuest()
    const requests: Record<string, any>[] = []
    bridge(request => {
        requests.push(request)
        return success
    })
    const translated = requestChatData(input(), 'submodel')
    await expect(run({ mode: 'model', messages: input().formated, staticModel: 'echo_model' })).resolves.toMatchObject({ result: { result: 'native reply' } })
    expect(requests.map(request => !!request.options.direct)).toEqual([true])
    settle()
    await expect(translated).resolves.toEqual(success)
    expect(requests.map(request => [!!request.options.direct, request.host.plugins.settled])).toEqual([[true, true], [false, true]])
})

it('sends a direct V3 request with the effective model, original prompt and provider policy', async () => {
    const run = await modelGuest()
    const db = getDatabase()
    db.subModel = 'pluginmodel:::other'
    db.seperateModelsForAxModels = true
    db.seperateModels = { memory: '', emotion: '', translate: '', otherAx: 'echo_model' }
    db.fallbackModels = { model: [], memory: [], emotion: [], translate: [], otherAx: ['pluginmodel:::other'] }
    db.banCharacterset = ['Latin']
    const messages = [{ role: 'user', content: '\uE9B8hello\uE9B9', attr: ['plain'] }]
    const requests: unknown[] = []
    bridge(async value => {
        requests.push(JSON.parse(JSON.stringify(value)))
        db.banCharacterset = []
        await tick()
        return success
    })
    const replace = (text: string) => text + '!'
    pluginV2.replacerafterRequest.add(replace)
    try {
        db.genTime = 5
        const selected = await run({ mode: 'otherAx', messages, staticModel: '' })
        db.genTime = 1
        const explicit = await run({ mode: 'memory', messages, staticModel: 'echo_model', allowPlugins: true })
        const unlisted = await run({ mode: 'model', messages, staticModel: 'gpt-0-removed' })
        const unnamed = await run({ messages })
        expect(vi.mocked(invoke).mock.calls.map(([command]) => command)).not.toContain('native_generation_aux_host_exchange')
        expect(selected.result).toStrictEqual(success)
        expect(explicit.result).toStrictEqual(success)
        expect(unlisted.result).toStrictEqual(success)
        expect(unnamed.result).toStrictEqual(success)
    } finally {
        pluginV2.replacerafterRequest.delete(replace)
    }
    const direct = { direct: true, acceptStream: true, hasCurrentChar: false, bias: {}, banCharacterset: [] }
    expect(requests).toEqual([
        {
            mode: 'otherAx', messages, expectedRevision: 42, requestId: expect.any(String),
            effectivePresetId: 'preset', characterId: 'character', conversationId: 'chat',
            host: expect.objectContaining({ httpErrorPrefix: language.errors.httpError }), pageServes: false,
            options: { ...direct, genTime: 5, expectedModel: 'echo_model', blockPlugins: true },
        },
        expect.objectContaining({ mode: 'memory', options: { ...direct, genTime: 1, staticModel: 'echo_model', blockPlugins: false } }),
        expect.objectContaining({
            host: expect.objectContaining({ models: expect.arrayContaining([{ id: 'gpt-0-removed' }]) }),
            options: { ...direct, genTime: 1, staticModel: 'gpt-0-removed', blockPlugins: true },
        }),
        expect.objectContaining({ mode: 'submodel', options: { ...direct, genTime: 1, expectedModel: 'pluginmodel:::other', blockPlugins: true } }),
    ])
})

it('hands every message of a V3 call to the native request as the plugin wrote it', async () => {
    const run = await modelGuest()
    const messages = [
        { role: 'user', content: [{ type: 'text', text: 'Look.' }, { type: 'image_url', image_url: { url: 'https://synthetic.invalid/image.png' } }] },
        { role: 'assistant', content: null, tool_calls: [{ id: 'call_1', type: 'function', function: { name: 'lookup', arguments: '{}' } }] },
        { role: 'tool', content: 'Sunny.', tool_call_id: 'call_1' },
        { role: 'developer', content: 'Aside.', extra: { nested: 1 } },
    ]
    let sent: unknown
    bridge(request => {
        sent = JSON.parse(JSON.stringify(request.messages))
        return success
    })
    expect((await run({ mode: 'model', messages })).result).toStrictEqual(success)
    expect(sent).toEqual(messages)
})

it('refuses a V3 call while plugins that need consent wait', async () => {
    const run = await modelGuest()
    const messages = input().formated
    configurePluginStartup(() => true, async () => {})
    pluginStartupState.set({ phase: 'waiting', since: Date.now() })
    try {
        expect((await run({ mode: 'model', messages })).result).toEqual({ type: 'fail', result: language.risuNest.pluginStartup.requestRefused })
    } finally {
        pluginStartupState.set({ phase: 'released', since: 0 })
        configurePluginStartup(() => false, async () => {})
    }
    expect(vi.mocked(invoke).mock.calls.map(([command]) => command)).not.toContain('native_generation_aux_request')
})

it.each([
    { pairs: [['char', 'first'], ['char', 'first'], ['char', '']], reasons: ['stop', undefined, 'length'] },
    { pairs: [], reasons: undefined },
])('delivers the exact V3 multi-generation choices $pairs', async ({ pairs, reasons }) => {
    const run = await modelGuest()
    getDatabase().genTime = 3
    let options: unknown
    bridge(request => {
        options = request.options
        return JSON.parse(JSON.stringify({ type: 'multiline', result: pairs, finishReasons: reasons }))
    })
    const reply = await run({ mode: 'model', messages: input().formated, staticModel: 'gpt4o' })
    expect(options).toMatchObject({ direct: true, staticModel: 'gpt4o', genTime: 3 })
    expect(reply.result).toStrictEqual({ type: 'multiline', result: pairs, ...(reasons && { finishReasons: reasons }) })
})

it('sends only active n overrides in order when V3 settings change before a save', async () => {
    const run = await modelGuest()
    const db = getDatabase()
    db.genTime = 2
    db.additionalParams = [['n', '3'], ['header::n', 'private'], ['temperature', '1'], ['n', ''], ['n', '{{none}}'], ['n', '5']]
    db.applyAdditionalParamsToAll = true
    const options = { mode: 'model', messages: input().formated, staticModel: 'gpt4o' }
    const requests: unknown[] = []
    bridge(request => {
        requests.push(JSON.parse(JSON.stringify(request.options)))
        return success
    })
    expect((await run(options)).result).toEqual(success)
    db.applyAdditionalParamsToAll = false
    expect((await run(options)).result).toEqual(success)
    expect(requests[0]).toMatchObject({ genTime: 2, nOverrides: ['3', '{{none}}', '5'] })
    expect(requests[1]).toMatchObject({ genTime: 2 })
    expect(requests[1]).not.toHaveProperty('nOverrides')

    db.aiModel = 'reverse_proxy'
    const selected = { mode: 'model', messages: options.messages }
    expect((await run(selected)).result).toEqual(success)
    expect(requests[2]).toMatchObject({ expectedModel: 'reverse_proxy', nOverrides: ['3', '{{none}}', '5'] })
    db.additionalParams = [['n', '1']]
    expect((await run(selected)).result).toEqual(success)
    expect(requests[3]).toMatchObject({ nOverrides: ['1'] })

    db.applyAdditionalParamsToAll = true
    expect((await run({ ...options, staticModel: 'openrouter' })).result).toEqual(success)
    expect(requests[4]).toMatchObject({ nOverrides: ['1'] })
    const id = 'xcustom:::chat'
    db.customModels = [{
        id, internalId: 'chat', name: 'Chat', url: '', key: '', flags: [],
        format: LLMFormat.OpenAICompatible, tokenizer: LLMTokenizer.Unknown,
        params: 'n=4\nheader::n=private\nn=\nn={{none}}\nn=json::2',
    }]
    expect((await run({ ...options, staticModel: id })).result).toEqual(success)
    expect(requests[5]).toMatchObject({ nOverrides: ['4', '{{none}}', 'json::2'] })
})

it('never repeats a V3 call that failed', async () => {
    const run = await modelGuest()
    const options = { mode: 'model', messages: input().formated }
    const failed = { type: 'fail', result: 'server', failByServerError: true }
    bridge(() => failed)
    expect((await run(options)).result).toStrictEqual(failed)
    bridge(() => ({ ...failed, unsupported: 'model' }))
    expect((await run(options)).error).toContain('Invalid auxiliary model response')
    getDatabase().genTime = 2
    const dispatches: string[] = []
    bridge(request => {
        dispatches.push(request.requestId)
        return Promise.reject(new Error('lost reply'))
    })
    expect((await run({ ...options, staticModel: 'gpt4o' })).error).toContain('lost reply')
    expect(dispatches).toHaveLength(1)
})

it('cancels the V3 native request when its sandbox unloads', async () => {
    const run = await modelGuest()
    let sent: string
    let cancelled: string
    let finish: () => void
    bridge(request => new Promise(resolve => {
        sent = request.requestId
        finish = () => resolve(success)
    }), id => { cancelled = id })
    void run({ mode: 'model', messages: input().formated })
    await vi.waitFor(() => expect(sent).toEqual(expect.any(String)))
    try {
        await loadV3Plugins([])
        expect(cancelled).toBe(sent)
    } finally {
        finish()
    }
})

it.each(['auto', 'manual'] as const)('sends the %s playground PNG and literal translation schema', async mode => {
    const arg = buildImageTranslationRequest(mode, 'Translate to {{slot}}', '한국어', canvasPng)
    let request
    bridge(value => {
        request = value
        return success
    })
    await expect(requestChatData(arg, 'translate')).resolves.toMatchObject(success)
    expect(request).toMatchObject({
        mode: 'translate',
        messages: [{ role: 'user', content: 'Translate to 한국어', multimodals: [{ type: 'image', base64: canvasPng }] }],
        options: { schema: arg.schema },
    })
    const schema = JSON.parse(arg.schema)
    const text = ['content', 'translation', 'bg_hex_color', 'text_hex_color']
    expect(schema.type).toBe(mode === 'auto' ? 'ARRAY' : 'object')
    if (mode === 'auto') expect(schema.items.required).toEqual(['y_min', 'x_min', 'y_max', 'x_max', ...text])
    else expect(schema.required).toEqual(text)
})

it('uses the selected revision and host', async () => {
    let request
    bridge(value => {
        request = JSON.parse(JSON.stringify(value))
        return { type: 'success', result: '<Thoughts>hidden</Thoughts> clouds' }
    })
    await expect(requestChatData({
        nativeAux: true, currentChar: getCurrentCharacter(), temperature: 0.2, maxTokens: 300, bias: {}, useStreaming: false, noMultiGen: true,
        formated: [{ role: 'system', content: 'draw' }, { role: 'user', content: 'Chat:\nsky' }],
    }, 'submodel')).resolves.toMatchObject({ type: 'success', result: '<Thoughts>hidden</Thoughts> clouds' })
    const months = Array.from({ length: 12 }, (_, index) => new Date(2000, index, 15))
    expect(request.host.monthNames).toEqual({
        short: months.map(date => date.toLocaleDateString(undefined, { month: 'short' })),
        long: months.map(date => date.toLocaleDateString(undefined, { month: 'long' })),
    })
    expect(request).toEqual({
        pageServes: false, requestId: expect.any(String), expectedRevision: 42, mode: 'submodel',
        characterId: 'character', conversationId: 'chat', effectivePresetId: 'preset',
        messages: [{ role: 'system', content: 'draw' }, { role: 'user', content: 'Chat:\nsky' }],
        options: { temperature: 0.2, maxTokens: 300, bias: {}, useStreaming: false, noMultiGen: true, hasCurrentChar: true, banCharacterset: [] },
        host: expect.objectContaining({ httpErrorPrefix: language.errors.httpError, plugins: expect.objectContaining({ replacerBeforeRequest: 0 }),
            bannedText: { text: language.bannedCharacterset('{0}'), names: expect.objectContaining({ Hang: 'Hangul' }) } }),
    })
})

it('translates a captured HTML row once and replaces the original cache entry on regeneration', async () => {
    const row = '<p>rain</p><risu-style>6162</risu-style>'
    const masked = '<p>rain</p><style-data style-index="0"></style-data>'
    const character = { translatorNote: 'keep names' }
    const database = {
        characters: [character], translatorType: 'llm', translator: 'ko', translatorInputLanguage: 'en',
        translatorPresetId: 0, translatorPresets: [{
            name: 'captured', maxResponse: 741,
            prompt: '<|im_start|>system\n{{slot::from}} to {{slot}}: {{slot::tnote}}<|im_end|><|im_start|>user\n{{slot::content}}<|im_end|>',
        }],
    }
    const context = {
        scriptContext: { parserContext: { database, selectedCharID: 0, character } },
    } as unknown as TranslateHTMLContext
    const requests: Record<string, any>[] = []
    bridge(request => {
        requests.push(request)
        return { type: 'success', result: masked.replace('rain', requests.length === 1 ? '비' : '빗줄기') }
    })
    const render = (regenerate = false) => translateHTML(row, false, '', 0, regenerate, context)
    const first = '<p>비</p><risu-style>6162</risu-style>'
    await expect(Promise.all([render(), render()])).resolves.toEqual([first, first])
    await expect(getLLMCache(row)).resolves.toBe(first)
    await expect(render()).resolves.toBe(first)
    expect(requests).toMatchObject([{
        mode: 'translate', expectedRevision: 42, effectivePresetId: 'preset',
        messages: [{ role: 'system', content: 'en to ko: keep names' }, { role: 'user', content: masked }],
        options: { maxTokens: 741, useStreaming: false, noMultiGen: true, hasCurrentChar: false },
    }])
    const regenerated = '<p>빗줄기</p><risu-style>6162</risu-style>'
    await expect(render(true)).resolves.toBe(regenerated)
    await expect(getLLMCache(row)).resolves.toBe(regenerated)
    await expect(getLLMCache(masked)).resolves.toBeNull()
})

function delayedTranslation(row: string) {
    const db = getDatabase()
    db.translatorType = 'llm'
    db.translatorPresets = [{ name: 'plain', prompt: 'Translate to {{slot}}', maxResponse: 251 }]
    db.translatorPresetId = 0
    const requests: { id: string, reply: (result: string, images?: { key: string, data: string }[]) => void }[] = []
    const cancelled: string[] = []
    bridge(request => new Promise(resolve => {
        requests.push({ id: request.requestId, reply: (result, images) => resolve({ ...success, result, ...(images && { images }) }) })
    }), id => cancelled.push(id))
    const render = (regenerate = false, signal?: AbortSignal) => translateHTML(row, false, '', 0, regenerate, undefined, signal)
    return { render, requests, cancelled }
}

it.each(['first', 'last'])('uses the latest regeneration for every render when the original replies %s', async order => {
    const row = '<p>evening ' + order + '</p>'
    const { render, requests } = delayedTranslation(row)
    const original = render()
    await vi.waitFor(() => expect(requests).toHaveLength(1))
    const regenerated = render(true)
    if (order === 'first') requests[0].reply('obsolete')
    await vi.waitFor(() => expect(requests).toHaveLength(2))
    const rerender = render()
    requests[1].reply('new translation')
    await expect(regenerated).resolves.toBe('new translation')
    if (order === 'last') requests[0].reply('obsolete')
    expect(requests).toHaveLength(2)
    await expect(Promise.all([original, rerender])).resolves.toEqual(['new translation', 'new translation'])
    await expect(getLLMCache(row)).resolves.toBe('new translation')
})

it('shows the original of a waiting row during a reply and joins its request after it', async () => {
    const { doingChat } = await import('../generationState')
    const row = '<p>harbour</p>'
    const { render, requests, cancelled } = delayedTranslation(row)
    const controller = new AbortController()
    const left = render(false, controller.signal)
    await vi.waitFor(() => expect(requests).toHaveLength(1))
    doingChat.set(true)
    controller.abort(new Error('row refreshed'))
    await expect(left).rejects.toBe(controller.signal.reason)
    try {
        expect(await Promise.race([render(), new Promise(resolve => setTimeout(() => resolve('STAYS EMPTY'), 300))])).toBe(row)
    } finally { doingChat.set(false) }
    const after = render()
    requests[0].reply('dusk')
    await expect(after).resolves.toBe('dusk')
    expect(requests).toHaveLength(1)
    expect(cancelled).toEqual([])
})

it('keeps an explicit regeneration for the next render after its row unmounts', async () => {
    const row = '<p>morning</p>'
    await setLLMCache(row, 'previous')
    const { render, requests, cancelled } = delayedTranslation(row)
    const controller = new AbortController()
    const original = render(true, controller.signal)
    await vi.waitFor(() => expect(requests).toHaveLength(1))
    controller.abort(new Error('row removed'))
    await expect(original).rejects.toBe(controller.signal.reason)
    const rerender = render()
    requests[0].reply('updated')
    await expect(rerender).resolves.toBe('updated')
    expect(cancelled).toEqual([])
    expect(requests).toHaveLength(1)
    await expect(getLLMCache(row)).resolves.toBe('updated')
})

/** The rows of a stored chat, drawn anew under every key that its viewport gives them. */
async function openTranslatedChat(texts: string[]) {
    const store = new IndexedDbPersistentDataStore('translated-rows', new IDBFactory(), IDBKeyRange)
    await store.open()
    const database = structuredClone(fixtureDatabase)
    const [{ chaId: characterId, chats: [chat] }] = database.characters
    chat.message = texts.map((data, index) => ({ role: 'char', data, chatId: 'row-' + index }))
    const { revision } = await store.replaceFromDatabase(database)
    const place = { characterId, conversationId: chat.id }
    const overlay = new WindowedConversationOverlay(characterId, chat.id, revision, texts.length)
    const source = new PersistentConversationViewportSource({
        ...place, revision, totalMessages: texts.length, rowBudget: 64, reader: store, overlay,
    })
    const rows = new Map<ConversationViewportKey, AbortController>()
    const shown: string[] = []
    let drawn = 0
    const draw = () => {
        const { keyAt } = source.snapshot()
        const keys = texts.map((_, index) => keyAt(index))
        for (const [key, controller] of rows) {
            if (keys.includes(key)) continue
            rows.delete(key)
            controller.abort(new Error('row replaced'))
        }
        keys.forEach((key, index) => {
            if (rows.has(key)) return
            drawn++
            const controller = new AbortController()
            rows.set(key, controller)
            translateHTML(texts[index], false, '', index, false, undefined, controller.signal)
                .then(text => { shown[index] = text }, () => {})
        })
    }
    source.subscribe(draw)
    draw()
    /** Commits something else of the library, as the store of a picture does. */
    const commit = async () => {
        const committed = await store.commit({ expectedRevision: overlay.revision, rootMutations: [{ type: 'set', key: 'username', value: 'Picture' }] })
        const reader = await store.acquireRevision(committed.revision)
        try {
            const { epoch } = overlay
            expect(await overlay.rebase(reader, texts.length)).toBe(true)
            source.installProjection(reader.revision, overlay.storedCount, overlay.epoch !== epoch)
        } finally { await reader.release() }
    }
    return { commit, shown, drawn: () => drawn }
}

it.each(['with the reply', 'through the plugin port'])('asks once for each row while the pictures that arrive %s draw every row again', async way => {
    const texts = ['harbour', 'lighthouse', 'pier', 'dunes', 'marsh'].map(text => `<p>${text} ${way}</p>`)
    const [known, ...asked] = texts
    await setLLMCache(known, 'known')
    const { cancelled } = delayedTranslation(known)
    const requests: { id: string, text: string, reply: (value: unknown) => void }[] = []
    const answer = (index: number) => ({ ...success, result: `translated ${index}\n\n{{inlayeddata::drawn-${index}}}` })
    const picture = (index: number) => ({ key: 'drawn-' + index, data: canvasPng.split(',')[1] })
    const port = way === 'through the plugin port'
    const replacer = (messages: unknown) => messages
    if (port) pluginV2.replacerbeforeRequest.add(replacer as never)
    onTestFinished(() => { pluginV2.replacerbeforeRequest.delete(replacer as never) })
    const answering = new Set<string>()
    bridge(request => new Promise(resolve => {
        requests.push({ id: request.requestId, text: request.messages.at(-1).content, reply: resolve })
    }), id => {
        cancelled.push(id)
        requests.find(request => request.id === id).reply(aborted)
    }, async ({ requestId, serve, answer: stored }) => {
        const index = requests.findIndex(({ id }) => id === requestId)
        if (stored) {
            requests[index].reply(answer(index))
            return { state: 'closed' }
        }
        if (!serve) return new Promise(() => {})
        await vi.waitFor(() => expect(answering).toContain(requestId))
        return { state: 'call', id: '1', call: { kind: 'storeInlay', ...picture(index) } }
    })
    let chat: Awaited<ReturnType<typeof openTranslatedChat>>
    configureActiveBlobStore(createStorageMutationGate(), {
        putNewInlayImage: async () => {
            await chat.commit()
            return {}
        },
    } as unknown as BlobStore)
    chat = await openTranslatedChat(texts)
    await vi.waitFor(() => expect(requests).toHaveLength(asked.length))
    // The provider answers one row after the other.
    for (let index = 0; index < requests.length && index < 20; index++) {
        const { id, reply } = requests[index]
        const { length } = cancelled
        const drawn = chat.drawn()
        if (port) answering.add(id)
        else reply({ ...answer(index), images: [picture(index)] })
        if (!cancelled.includes(id)) await vi.waitFor(() => expect([chat.drawn() > drawn, cancelled.length > length]).toContain(true))
        await new Promise(resolve => setTimeout(resolve, 20))
    }
    expect({ requests: requests.length, cancelled: cancelled.length }).toEqual({ requests: asked.length, cancelled: 0 })
    expect(requests.map(({ text }) => text)).toEqual(asked)
    // Each of the pictures drew all rows again.
    expect(chat.drawn()).toBe(texts.length * (1 + asked.length))
    await vi.waitFor(() => expect(chat.shown).toEqual(['known', ...asked.map((_, index) => answer(index).result)]))
})

it.each(['edit', 'import', 'clear'])('respects a cache %s during regeneration despite a late reply', async action => {
    const key = '<p>' + action + '</p><img data-risu-inlay-id="a">'
    const row = key.replace('<img ', '<img data-risu-inlay-slot="2" ')
    await setLLMCache(key, 'previous')
    const { render, requests } = delayedTranslation(row)
    const pending = render(true)
    await vi.waitFor(() => expect(requests).toHaveLength(1))
    if (action === 'edit') await setLLMCache(key, 'manual')
    if (action === 'import') await importLLMCacheFromJSON({ [key]: 'manual' })
    if (action === 'clear') await clearLLMCache()
    requests[0].reply('late')
    // Clearing the cache does not end a translation under way.
    const kept = action === 'clear' ? 'late' : 'manual'
    await expect(pending).resolves.toBe(kept)
    await expect(getLLMCache(row)).resolves.toBe(kept)
    expect(requests).toHaveLength(1)
})

it('translates a composer text again after a clear and uses an imported correction in the same session', async () => {
    const draft = '맑은 하늘'
    const { requests } = delayedTranslation(draft)
    getDatabase().translator = 'ko'
    const compose = () => translate(draft, true, undefined, 'throw')
    const waiting = compose()
    await vi.waitFor(() => expect(requests).toHaveLength(1))
    await clearLLMCache()
    requests[0].reply('bright skies')
    await expect(waiting).resolves.toBe('bright skies')
    await clearLLMCache()

    bridge(() => ({ ...success, result: 'clear skies' }))
    await expect(compose()).resolves.toBe('clear skies')
    await expect(translate('clear skies', false)).resolves.toBe(draft)
    await importLLMCacheFromJSON({ [draft]: 'clear sky' })
    await expect(compose()).resolves.toBe('clear sky')
})

it('finishes the translation of a row that has gone and keeps it for the next one', async () => {
    const row = '<p>sunset</p>'
    const { render, requests, cancelled } = delayedTranslation(row)
    const leave = async () => {
        const controller = new AbortController()
        const left = render(false, controller.signal)
        await vi.waitFor(() => expect(requests).toHaveLength(1))
        controller.abort(new Error('row removed'))
        await expect(left).rejects.toBe(controller.signal.reason)
    }
    await leave()
    // The next row joins the request, and it can go as well.
    await leave()
    expect(cancelled).toEqual([])
    requests[0].reply('dusk')
    await vi.waitFor(async () => expect(await getLLMCache(row)).toBe('dusk'))
    await expect(render()).resolves.toBe('dusk')
    expect(requests).toHaveLength(1)
})

it('reports a native translation failure without replay and retries with the explicit note on the next request', async () => {
    const db = getDatabase()
    db.translatorType = 'llm'
    db.translatorPresets = [{ name: 'plain', prompt: '{{slot::from}} to {{slot}}: {{slot::tnote}}', maxResponse: 251 }]
    db.translatorPresetId = 0
    db.characters[0].translatorNote = 'card note'
    const draft = 'clouds over the hills'
    const translate = () => runTranslator(draft, true, 'en', 'ja', { translatorNote: 'previous context' }, undefined, 'throw')
    bridge(() => ({ type: 'fail', result: 'unavailable' }))
    await expect(translate()).rejects.toThrow('ERR::unavailable')
    await expect(getLLMCache(draft)).resolves.toBeNull()
    let sent
    bridge(request => {
        sent = request.messages
        return { type: 'success', result: '丘の上の雲' }
    })
    await expect(translate()).resolves.toBe('丘の上の雲')
    expect(sent).toEqual([{ role: 'system', content: 'en to ja: previous context' }, { role: 'user', content: draft }])
})

it.each([
    success,
    { type: 'success', result: '' },
    { type: 'fail', result: 'server', failByServerError: true },
    { type: 'fail', result: 'invalid', noRetry: true, model: 'fallback' },
])('preserves the buffered $type response "$result"', async response => {
    bridge(() => response)
    await expect(requestChatData(input(), 'submodel')).resolves.toStrictEqual(response)
})

it('rethrows missing separate parameters and never replays a rejected command', async () => {
    const message = 'No seperate parameters found for model synthetic in model mode submodel'
    bridge(() => ({ type: 'fail', result: message, thrown: true }))
    await expect(requestChatData(input(), 'submodel')).rejects.toThrow(message)
    let sent: string
    let cancelled: string
    bridge(request => {
        sent = request.requestId
        throw new Error('lost reply')
    }, id => { cancelled = id })
    await expect(requestChatData(input(), 'submodel')).rejects.toThrow('lost reply')
    expect(cancelled).toEqual(expect.any(String))
    expect(cancelled).toBe(sent)
})

it('keeps overlapping auxiliary callbacks separate and discards the cancelled replacement', async () => {
    const stopped = new AbortController()
    const release = deferred<void>()
    const cancelled = deferred<typeof success>()
    let cancelledId: string
    const active = deferred<typeof success>()
    const requests = new Map<string, string>()
    const answers: unknown[] = []
    const entered: string[] = []
    const replace = async (text: string, mode: string) => {
        entered.push(mode)
        await release.promise
        return `${mode}: ${text}`
    }
    bridge(({ requestId, mode }) => {
        requests.set(mode, requestId)
        return mode === 'translate' ? cancelled.promise : active.promise
    }, id => { cancelledId = id }, ({ requestId, serve, answer }) => {
        if (!serve) return new Promise(() => {})
        if (!answer) return { state: 'call', id: '1', call: { kind: 'replacerAfterRequest', text: 'sky',
            mode: requestId === requests.get('translate') ? 'translate' : 'submodel' } }
        answers.push({ requestId, reply: JSON.parse(answer.text) })
        return { state: 'closed' }
    })
    pluginV2.replacerafterRequest.add(replace)
    const first = requestChatData(input(), 'translate', stopped.signal)
    const second = requestChatData(input(), 'submodel')
    try {
        await vi.waitFor(() => expect([...entered].sort()).toEqual(['submodel', 'translate']))
        stopped.abort()
        expect(cancelledId).toBe(requests.get('translate'))
        release.resolve()
        await vi.waitFor(() => expect(answers).toEqual([
            { requestId: requests.get('submodel'), reply: { ok: true, value: 'submodel: sky' } },
        ]))
        active.resolve(success)
        cancelled.resolve(success)
        await expect(first).resolves.toEqual(aborted)
        await expect(second).resolves.toEqual(success)
    } finally {
        pluginV2.replacerafterRequest.delete(replace)
        release.resolve()
        cancelled.resolve(success)
        active.resolve(success)
        await Promise.allSettled([first, second])
    }
})

it.each<{ name: string, stream?: true, stop?: true, lostCancels?: number }>([
    { name: 'a request' }, { name: 'a stream', stream: true }, { name: 'a request that Stop ended too', stop: true },
    { name: 'a request with its first cancels', lostCancels: 3 },
])('cancels $name whose exchange is lost without replaying a completed plugin callback', async ({ stream, stop, lostCancels = 0 }) => {
    const pending = deferred<typeof success>()
    const controller = new AbortController()
    const failure = language.risuNest.nativeGeneration.interrupted.replace('{0}', 'Lost exchange')
    const replaced: string[] = []
    const replace = (text: string) => {
        replaced.push(text)
        return text + '!'
    }
    let sent: string
    let cancelled: string
    let requests = 0
    bridge((request, progress) => {
        requests++
        sent = request.requestId
        progress?.onmessage('Low')
        return pending.promise
    }, id => {
        if (lostCancels-- > 0) throw new Error('Lost cancel')
        cancelled = id
        if (stop) controller.abort()
        pending.resolve(success)
    }, ({ serve, answer }) => {
        if (!serve) return new Promise(() => {})
        if (answer) throw new Error('Lost exchange')
        return { state: 'call', id: '1', call: { kind: 'replacerAfterRequest', text: 'sky', mode: 'submodel' } }
    })
    pluginV2.replacerafterRequest.add(replace)
    const result = requestChatData(stream ? streamed() : input(), 'submodel', controller.signal)
    try {
        await vi.waitFor(() => expect(cancelled).toEqual(expect.any(String)), { timeout: 5_000 })
        expect(cancelled).toBe(sent)
        const reply = await result
        if (reply.type === 'streaming') {
            const reader = reply.result.getReader()
            await expect((async () => { while (!(await reader.read()).done); })()).rejects.toThrow(failure)
        } else expect(reply).toEqual(stop ? aborted : { type: 'fail', result: failure })
        expect(reply.type === 'streaming').toBe(!!stream)
        expect(replaced).toEqual(['sky'])
        expect(requests).toBe(1)
    } finally {
        pluginV2.replacerafterRequest.delete(replace)
        pending.resolve(success)
        await result
    }
})

it('returns Aborted without dispatch for an already cancelled request', async () => {
    await expect(requestChatData(input(), 'submodel', AbortSignal.abort())).resolves.toEqual(aborted)
    expect(vi.mocked(invoke).mock.calls.map(([command]) => command)).not.toContain('native_generation_aux_request')
})

it.each(['remove', 'add'])('hands character set rules that change to the running request (%s)', async action => {
    const db = getDatabase()
    db.banCharacterset = ['Hangul']
    const live = action === 'remove' ? [] : ['Hangul', 'Latin']
    let captured: string[]
    let sent: string
    const cancelled: string[] = []
    const updated: unknown[] = []
    const held = deferred<void>()
    bridge(async request => {
        sent = request.requestId
        captured = [...request.options.banCharacterset]
        if (action === 'remove') db.banCharacterset = []
        else db.banCharacterset.push('Latin')
        await held.promise
        return success
    }, id => cancelled.push(id), undefined, update => {
        updated.push(update)
        // The first update overtakes its request.
        if (updated.length === 1) return false
        held.resolve()
        return true
    })
    await expect(requestChatData(input(), 'submodel')).resolves.toEqual(success)
    expect(captured).toEqual(['Hangul'])
    expect(updated).toEqual(Array(2).fill({ requestId: sent, banCharacterset: live }))
    expect(cancelled).toEqual([])
})

it.each(['abort', 'pagehide'])('cancels the matching native request on %s and ignores its late answer', async reason => {
    const controller = new AbortController()
    let sent: string
    let cancelled: string
    bridge(request => {
        sent = request.requestId
        if (reason === 'abort') controller.abort()
        else window.dispatchEvent(new Event('pagehide'))
        return success
    }, id => { cancelled = id })
    await expect(requestChatData(input(), 'submodel', controller.signal)).resolves.toEqual(aborted)
    expect(sent).toEqual(expect.any(String))
    expect(cancelled).toBe(sent)
})
