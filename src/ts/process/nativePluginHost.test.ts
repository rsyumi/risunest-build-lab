import { readFileSync } from 'node:fs'
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { get } from 'svelte/store'
import { alertStore, loadedStore, selectedCharID } from '../stores.svelte'
import { language } from 'src/lang'
import { executePluginV3, getV3PluginInstance, loadV3Plugins, type RisuaiAPIV3 } from '../plugins/apiV3/v3.svelte'
import type { RisuPlugin } from '../plugins/plugins.svelte'
import { pluginStartupGate } from '../plugins/pluginStartupGate'
import { localforageInstance } from '../plugins/localforage.testSupport'
import { createLocalPluginPermissionStore, getPluginPermissionStore, installPluginPermissionStore } from '../storage/nativePluginPermissions'
import { getDatabase } from '../storage/database.svelte'
import { captureNativeHost, capturePreparingProviders, pinNativeProviders } from './nativeHostCapture'
import { deferred } from '../storage/saveCoordinator.testSupport'
import type { NativeHostAnswerPart, NativeHostCall, NativeHostExchange } from '../storage/nativeGeneration'
import { requestsForGeneration } from '../network/generationRequests'
import { registerMCPModule, unregisterMCPModule } from './mcp/pluginmcp'
import {
    captureNativePreviewHooks, handoffNativePluginHost, startNativeEmotionHost, startNativeInferenceHost, startNativeInputHost,
    startNativeInteractionHost, startNativePluginHost,
} from './nativePluginHost'

const boundary = vi.hoisted(() => ({ native: false, invoke: vi.fn() }))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() => ({
    runtime: boundary.native ? 'tauri' : 'web', os: 'windows',
})))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), invoke: boundary.invoke,
}))

const webllm = vi.hoisted(() => ({ CreateMLCEngine: vi.fn() }))
vi.mock('@mlc-ai/web-llm', () => webllm)

// The synthetic host boots against the same fully initialized store graph as an app test.
vi.hoisted(() => vi.useFakeTimers({ toFake: ['queueMicrotask'] }))
vi.runAllTicks()
vi.useRealTimers()

const ticket = { epoch: '18446744073709551615', sequence: '9007199254740993' }
const plugin: RisuPlugin = {
    name: 'synthetic-native-plugin-host', version: '3.0', enabled: true, script: '',
    realArg: {}, arguments: {}, customLink: [], argMeta: {},
}

const request = {
    state: 'call', id: '9007199254740994',
    call: { kind: 'replacerBeforeRequest', mode: 'model', messages: [{ role: 'user', content: 'synthetic' }] },
} satisfies NativeHostExchange
const afterRequest = {
    state: 'call', id: '9007199254740995',
    call: { kind: 'replacerAfterRequest', mode: 'model', text: 'Synthetic provider text.' },
} satisfies NativeHostExchange
const closed = { state: 'closed' } satisfies NativeHostExchange

type ExchangeArgs = {
    ticket: typeof ticket; consumer: string; serve: boolean; holding: string | null; answer: NativeHostAnswerPart | null; waitMs: number
    preparation?: true
    emotion?: true
}

let api: RisuaiAPIV3
let host: ReturnType<typeof startNativeInputHost> | undefined
let observation = deferred<NativeHostExchange>()

beforeEach(async () => {
    boundary.native = false
    boundary.invoke.mockReset()
    observation = deferred<NativeHostExchange>()
    const permissions = createLocalPluginPermissionStore(() => localforageInstance(new Map()) as unknown as LocalForage)
    const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(plugin.script))
    const hash = Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, '0')).join('')
    for (const permission of ['replacer', 'provider'] as const) {
        await permissions.grant(hash, permission)
        await permissions.recordGrant(plugin.name, permission, Date.now())
    }
    installPluginPermissionStore(permissions)
    await executePluginV3(plugin)
    api = Reflect.get(getV3PluginInstance(plugin.name)!.host, 'apiFactory') as RisuaiAPIV3
    boundary.native = true
})

afterEach(async () => {
    host?.stop()
    try { await host?.finished }
    finally {
        host = undefined
        observation.resolve(closed)
        boundary.native = false
        loadedStore.set(false)
        pluginStartupGate.state.set({ phase: 'released', since: 0 })
        await loadV3Plugins([])
        installPluginPermissionStore(null)
    }
})

function serve(respond: (args: ExchangeArgs) => NativeHostExchange | Promise<NativeHostExchange>,
    options?: Parameters<typeof startNativePluginHost>[2], owner: 'send' | 'view' | 'input' | 'interaction' = 'send') {
    boundary.invoke.mockImplementation(async (command: string, args: ExchangeArgs) => {
        if (command !== (owner === 'send' || owner === 'view' ? 'native_generation_host_exchange' : 'native_script_input_host_exchange')) {
            throw new Error(`Unexpected native command: ${command}`)
        }
        return respond(args)
    })
    return host = owner === 'send' ? startNativePluginHost(ticket, undefined, options)
        : owner === 'view' ? startNativeEmotionHost(ticket, () => {}, options?.preparingProviders && {
            preparingProviders: options.preparingProviders, target: options.target ?? { characterId: 'character', conversationId: 'conversation' },
        })
        : owner === 'input' ? startNativeInputHost('synthetic')
        : startNativeInteractionHost('synthetic', { target: { characterId: 'character', conversationId: 'conversation' },
            avatarTarget: { characterId: 'character', assertCurrent() {} }, preparingProviders: new Map() })
}

describe('native preview calls', () => {
    /** Every call the native preview tests see a preview send, by the fields that decide whether the page serves it. */
    const sent: ({ kind: NativeHostCall['kind'] } & Record<string, unknown>)[] =
        JSON.parse(readFileSync('tests/fixtures/rust-core/native-generation/previews/page-call-list.json', 'utf8'))
    const fields: Record<NativeHostCall['kind'], object> = {
        mcp: { entry: 'plugin:synthetic', name: 'shared', arguments: {} },
        provider: { name: 'synthetic', argument: null },
        igpPrimary: { messageId: 'message', outputHash: '' },
        replacerBeforeRequest: { mode: 'submodel', messages: [] },
        replacerAfterRequest: { mode: 'submodel', text: '' },
        previewBody: { body: '' },
        localSummary: { text: '', finishOnStop: true },
        embed: { model: 'MiniLM', texts: [''] },
        script: { text: '' },
        bodyIntercepter: { label: 'openai_basic', body: {} },
        toolRoundIntercepter: { label: 'openai_basic', body: {} },
        inlayImage: { key: 'photo' },
        inlayCaption: { key: 'photo' },
        inlayPublished: {},
        luaAvatar: { avatar: 'character', characterId: 'character' },
        assetImage: { path: 'legacy.png' },
        storeInlay: { key: 'photo', data: '' },
        image: { prompt: '', negative: '', v2: true, character: { chaId: 'character' } },
        dialog: { msg: '' },
    }

    async function outcome(form: typeof sent[number]) {
        const active = serve(args => {
            if (args.answer?.opened) return closed
            return args.serve ? { state: 'call', id: '1', call: { ...fields[form.kind], ...form } as NativeHostCall } : observation.promise
        }, {
            target: { characterId: 'character', conversationId: 'conversation' },
            // The page checks a call before this and acts on it after this.
            async beforePlugin() { throw new Error('served') },
            preview: {
                ...captureNativePreviewHooks({ settled: true, editProcess: 1, editOutput: 0, replacerBeforeRequest: 1, replacerAfterRequest: 1,
                    chatOutput: 0, bodyIntercepters: 1, auxProviders: [{ name: 'synthetic', registered: false }] }, 'body'),
                localMiniLM: true, localSummary: true, target: { characterId: 'character', conversationId: 'conversation' },
                assertTarget() {}, assertCurrent() {}, afterHook() {}, async recordProcessEmotions() {}, checkBody: async () => false,
            },
        })
        try {
            await active.finished
            return form.deferred ? 'served' : 'ended' // Native closes an opened question here.
        } catch (error) {
            return (error as Error).message
        } finally {
            host = undefined
            if (form.deferred) alertStore.set({ type: 'none', msg: '' })
        }
    }

    it('serves every call that native sends', async () => {
        for (const form of sent) expect([form, await outcome(form)]).toEqual([form, 'served'])
    })

    it('refuses the calls that native never sends', async () => {
        const kinds = (Object.keys(fields) as NativeHostCall['kind'][]).filter(kind => !sent.some(call => call.kind === kind))
        for (const form of [
            ...kinds.flatMap(kind => [{ kind }, { kind, preparing: true }]),
            { kind: 'mcp', action: 'call' }, { kind: 'script', mode: 'editinput' }, { kind: 'script', mode: 'editoutput' },
            ...(['replacerBeforeRequest', 'replacerAfterRequest', 'bodyIntercepter', 'toolRoundIntercepter', 'provider', 'storeInlay',
                'luaAvatar', 'image'] as const).map(kind => ({ kind })),
        ] as typeof sent) {
            expect([form, await outcome(form)]).toEqual([form, 'Unexpected native preview call'])
        }
    })
})

describe('native MCP page entries', () => {
    const entry = 'plugin:synthetic-a'
    const other = 'plugin:synthetic-b'
    const tool = (description: string) => ({ name: 'shared', description, inputSchema: { type: 'object' } })
    const content = [{ type: 'text' as const, text: 'done' }]
    const initialize = { kind: 'mcp', entry, action: 'initialize' } as const
    const list = { kind: 'mcp', entry, action: 'list' } as const
    const call = { kind: 'mcp', entry, action: 'call', name: 'shared', arguments: { items: [1, false] } } as const
    const effects: unknown[] = []

    function register(identifier: string, method: Parameters<typeof registerMCPModule>[2] = async () => content,
        onList?: () => Promise<void>) {
        return registerMCPModule({ identifier, name: identifier, version: '1', description: '' }, async () => {
            effects.push(identifier)
            if (onList) await onList()
            return [tool(identifier)]
        }, async (name, args) => {
            effects.push({ identifier, name, args })
            return method(name, args)
        })
    }

    afterEach(async () => {
        await unregisterMCPModule(entry)
        await unregisterMCPModule(other)
        effects.length = 0
    })

    function exchange(calls: Extract<NativeHostCall, { kind: 'mcp' }>[],
        options?: Parameters<typeof startNativePluginHost>[2], afterAnswer?: (index: number) => void | Promise<void>, owner?: 'view') {
        const replies: unknown[] = []
        const active = serve(async args => {
            if (!args.serve) return observation.promise
            if (args.answer) {
                replies.push(JSON.parse(args.answer.text))
                await afterAnswer?.(replies.length)
                return { state: 'idle' }
            }
            const next = calls[replies.length]
            return next ? { state: 'call', id: String(replies.length + 1), call: next } : closed
        }, { target: { characterId: 'character', conversationId: 'conversation' }, ...options }, owner)
        return { ...active, replies }
    }

    it('delivers duplicate tool names only to the chosen entry', async () => {
        await register(entry)
        await register(other)
        const active = exchange([
            { ...initialize, entry: 'plugin:missing' }, { ...initialize, entry: 'internal:dice' },
            initialize, { ...initialize, entry: other }, list, { ...list, entry: other },
            list, { ...list, entry: other }, { ...call, entry: other },
        ])
        await active.finished
        expect(active.replies).toEqual([
            { ok: true, value: false }, { ok: false, message: 'Error: Unsupported page MCP entry' },
            { ok: true, value: true }, { ok: true, value: true },
            { ok: true, value: [tool(entry)] }, { ok: true, value: [tool(other)] },
            { ok: true, value: [tool(entry)] }, { ok: true, value: [tool(other)] }, { ok: true, value: content },
        ])
        expect(effects).toEqual([entry, other, entry, other, { identifier: other, name: call.name, args: call.arguments }])
    })

    it.each([
        ['a start trigger', { preparing: true }, undefined],
        ['an emotion or image view', { followUp: true }, 'view'],
    ] as const)('runs a tool for the model call of %s', async (_caller, mark, owner) => {
        await register(entry)
        const active = exchange([{ ...initialize, ...mark }, { ...list, ...mark }, { ...call, ...mark }],
            { preparingProviders: new Map() }, undefined, owner)
        await active.finished
        expect(active.replies).toEqual([{ ok: true, value: true }, { ok: true, value: [tool(entry)] }, { ok: true, value: content }])
    })

    it('rejects a replacement after listing', async () => {
        await register(entry)
        const active = exchange([initialize, list, call], undefined, async index => {
            if (index === 2) await register(entry)
        })
        await active.finished
        expect(active.replies[2]).toEqual({ ok: false, message: 'Error: Plugin MCP is no longer registered' })
        expect(effects).toEqual([entry])
    })

    it.each(['list', 'call'])('discards a replaced plugin reply during %s', async action => {
        const entered = deferred<void>()
        const release = deferred<void>()
        const hold = () => {
            entered.resolve()
            return release.promise
        }
        await register(entry, async () => {
            await hold()
            return content
        }, action === 'list' ? hold : undefined)
        const active = exchange(action === 'list' ? [initialize, list] : [initialize, list, call])
        await entered.promise
        await register(entry)
        release.resolve()
        await active.finished
        expect(active.replies.at(-1)).toEqual({ ok: false, message: 'Error: Plugin MCP is no longer registered' })
        expect(effects).toEqual(action === 'list' ? [entry] : [entry, { identifier: entry, name: call.name, args: call.arguments }])
    })

    it('reports tool errors to the owner', async () => {
        await register(entry, async () => { throw new Error('synthetic method failure') })
        const active = exchange([initialize, list, call])
        await active.finished
        expect(active.replies[2]).toEqual({ ok: false, message: 'Error: synthetic method failure' })
    })

    it('reports an oversized tool result as a limit', async () => {
        await register(entry, async () => [{ type: 'text', text: '한'.repeat(6 * 1024 * 1024) }])
        const active = exchange([initialize, list, call])
        await active.finished
        expect(active.replies[2]).toEqual({ ok: false, limit: true })
    })

    it.each([
        { name: 'reports the lost reply', shown: true },
        { name: 'reports nothing after Stop', stopped: true },
        { name: 'reports nothing on a closing page', closing: true },
    ])('rejects MCP on a restored ticket before the first tool poll and $name', async ({ shown, stopped, closing }) => {
        await register(entry)
        loadedStore.set(true)
        pluginStartupGate.state.set({ phase: 'released', since: 0 })
        const frame = document.querySelector<HTMLIFrameElement>('iframe[data-risu-plugin-frame]')!
        window.dispatchEvent(new MessageEvent('message', { source: frame.contentWindow, data: { type: 'SCRIPT_SETTLED' } }))
        let releases = 0
        const settled = new AbortController()
        boundary.invoke.mockImplementation(async (_command: string, args: ExchangeArgs & { releasePlugins?: true }) => {
            if (args.releasePlugins) {
                releases++
                settled.abort()
                return { state: stopped ? 'closed' : 'idle' }
            }
            if (!args.serve) return args.holding ? observation.promise : { state: 'idle' }
            if (closing) window.dispatchEvent(new Event('pagehide'))
            return args.answer ? closed : { state: 'call', id: '1', call: initialize }
        })
        const following = expect(handoffNativePluginHost(ticket, settled.signal))
        if (shown) await following.rejects.toThrow(language.risuNest.nativeGeneration.interrupted.replace('{0}', 'Unexpected native MCP call'))
        else await following.resolves.toBeUndefined()
        expect(releases).toBe(closing ? 0 : 1)
    })

    it.each(['input', 'embedding'])('rejects tool listing in restricted hosts (%s)', async kind => {
        await register(entry)
        boundary.invoke.mockImplementation(async (_command: string, args: ExchangeArgs) => {
            if (!args.serve) return observation.promise
            return args.answer ? closed : { state: 'call', id: '1', call: list }
        })
        const active = kind === 'input' ? startNativeInputHost('synthetic')
            : startNativeInferenceHost(ticket, { localEmbedding: true, localSummary: undefined, assertCurrent() {} })
        await expect(active.finished).rejects.toThrow('Unexpected native MCP call')
        expect(effects).toEqual([])
    })

    it('lists tools for a preview and never runs one', async () => {
        await register(entry)
        const active = exchange([initialize, list, call], { preview: {
            ...captureNativePreviewHooks(undefined, 'body'), localMiniLM: false, localSummary: false,
            target: { characterId: 'character', conversationId: 'conversation' },
            assertTarget() {}, assertCurrent() {}, afterHook() {},
            async recordProcessEmotions() {}, checkBody: async () => false,
        } })
        await expect(active.finished).rejects.toThrow('Unexpected native preview call')
        host = undefined
        expect(active.replies).toEqual([{ ok: true, value: true }, { ok: true, value: [tool(entry)] }])
        expect(effects).toEqual([entry])
    })

    it.each(['before', 'during'])('honors Stop %s the initial tool listing', async when => {
        const stop = new AbortController()
        await register(entry, undefined, async () => stop.abort())
        const active = exchange([initialize, list], { callStop: stop.signal }, index => {
            if (when === 'before' && index === 1) stop.abort()
        })
        await active.finished
        expect(active.replies).toEqual([{ ok: true, value: true }])
        expect(effects).toEqual(when === 'before' ? [] : [entry])
    })

    it.each(['Stop', 'close', 'Stop then close', 'Stop then pagehide'])('handles a pending tool on %s', async action => {
        const entered = deferred<void>()
        const result = deferred<typeof content>()
        await register(entry, async () => {
            entered.resolve()
            return result.promise
        })
        const stop = new AbortController()
        const lookup = [{ ...initialize, finishOnStop: true }, { ...list, finishOnStop: true }, call] as const
        const active = exchange([initialize, list, ...lookup, ...lookup], { callStop: stop.signal })
        await entered.promise
        if (action === 'close') active.stop()
        else stop.abort()
        if (action === 'Stop then close') {
            observation.resolve(closed)
            await expect(active.finished).resolves.toBeUndefined()
        }
        if (action === 'Stop then pagehide') {
            window.dispatchEvent(new Event('pagehide'))
            await expect(active.finished).rejects.toThrow('MCP page closed')
            host = undefined
        }
        result.resolve(content)
        if (action !== 'Stop then pagehide') await active.finished
        const listed = [{ ok: true, value: true }, { ok: true, value: [tool(entry)] }]
        const answer = { ok: true, value: content }
        expect(active.replies).toEqual([
            ...listed, ...listed, ...(action === 'Stop' ? [answer, ...listed, answer] : []),
        ])
        const invoked = { identifier: entry, name: call.name, args: call.arguments }
        expect(effects).toEqual(action === 'Stop' ? [entry, entry, invoked, entry, invoked] : [entry, entry, invoked])
    })
})

describe('HypaV3 summaries by a chat model of this page', () => {
    const summary = (text: string) => ({ kind: 'localSummary', model: 'synthetic-chat', messages: [
        { role: 'system', content: 'Summarize.' }, { role: 'user', content: text },
    ] }) satisfies NativeHostCall
    const completion = (content: string | null) => ({ choices: [{ message: { content } }] })

    function loadEngine() {
        const engine = { chat: { completions: { create: vi.fn() } }, interruptGenerate: vi.fn(), unload: vi.fn(async () => {}) }
        webllm.CreateMLCEngine.mockReset().mockResolvedValue(engine)
        return engine
    }

    // One preparation per ticket sequence. Each host receives its calls in turn and then closes.
    function prepare(sequence: string, calls: NativeHostCall[], signal?: AbortSignal) {
        const replies: unknown[] = []
        const watched = deferred<NativeHostExchange>()
        onTestFinished(() => watched.resolve(closed))
        hosts.set(sequence, async args => {
            if (!args.serve) return watched.promise
            if (args.answer) replies.push(JSON.parse(args.answer.text))
            const next = calls[replies.length]
            return next ? { state: 'call', id: String(replies.length + 1), call: next } : closed
        })
        boundary.invoke.mockImplementation(async (_command: string, args: ExchangeArgs) => hosts.get(args.ticket.sequence)!(args))
        const active = startNativeInferenceHost({ ...ticket, sequence },
            { localEmbedding: undefined, localSummary: true, assertCurrent() {} }, signal)
        return { ...active, replies }
    }
    const hosts = new Map<string, (args: ExchangeArgs) => Promise<NativeHostExchange>>()

    it('loads the model once, answers each summary or its error, and unloads the model afterwards', async () => {
        const engine = loadEngine()
        engine.chat.completions.create.mockResolvedValueOnce(completion('<think>x</think> First summary'))
            .mockRejectedValueOnce(new Error('Synthetic device loss')).mockResolvedValueOnce(completion(null))
        const active = prepare('1', [summary('one'), summary('two'), summary('three')])
        await active.finished
        expect(active.replies).toEqual([
            { ok: true, value: '<think>x</think> First summary' },
            { ok: false, message: 'Error: Synthetic device loss' },
            { ok: true, value: '' },
        ])
        expect(webllm.CreateMLCEngine).toHaveBeenCalledExactlyOnceWith('synthetic-chat', expect.anything(), { context_window_size: 16384 })
        expect(engine.chat.completions.create.mock.calls[0]).toEqual([{
            messages: summary('one').messages, max_tokens: 8192, temperature: 0, extra_body: { enable_thinking: false },
        }])
        await vi.waitFor(() => expect(engine.unload).toHaveBeenCalledOnce())
    })

    it('stops only the summary of the stopped Send and keeps the model for the other one', async () => {
        const engine = loadEngine()
        const first = deferred<ReturnType<typeof completion>>()
        const second = deferred<ReturnType<typeof completion>>()
        engine.chat.completions.create.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise)
        engine.interruptGenerate.mockImplementation(() => first.resolve(completion('Partial')))
        const stop = new AbortController()
        const stopped = prepare('1', [summary('one')], stop.signal)
        await vi.waitFor(() => expect(engine.chat.completions.create).toHaveBeenCalledOnce())
        const other = prepare('2', [summary('two')])
        await vi.waitFor(() => expect(boundary.invoke.mock.calls.some(([, args]) => args.ticket.sequence === '2' && !args.serve)).toBe(true))
        expect(engine.chat.completions.create).toHaveBeenCalledOnce()
        stop.abort()
        await stopped.finished
        await vi.waitFor(() => expect(engine.chat.completions.create).toHaveBeenCalledTimes(2))
        expect(engine.interruptGenerate).toHaveBeenCalledOnce()
        expect(engine.unload).not.toHaveBeenCalled()
        second.resolve(completion('Second summary'))
        await other.finished
        expect(stopped.replies).toEqual([])
        expect(other.replies).toEqual([{ ok: true, value: 'Second summary' }])
        await vi.waitFor(() => expect(engine.unload).toHaveBeenCalledOnce())
        expect(webllm.CreateMLCEngine).toHaveBeenCalledOnce()
    })
})

describe('native plugin host exchange', () => {
    it('rejects an output image if the page closed before the host started', async () => {
        const image = { state: 'call', id: '1', call: {
            kind: 'image', prompt: 'rain', negative: '', v2: true, character: { chaId: 'synthetic' },
        } } satisfies NativeHostExchange
        boundary.invoke.mockImplementation(async (_command: string, args: ExchangeArgs) =>
            !args.serve ? observation.promise : args.answer ? closed : image)
        const active = startNativePluginHost(ticket, undefined, {
            pageLost: true,
            beforeNextChoice: async () => () => false,
        })
        await expect(active.finished).rejects.toThrow('Lost native image owner')
    })

    it.each(['bodyIntercepter', 'toolRoundIntercepter'] as const)('fails the preparation if the page closes during a pending %s', async kind => {
        const entered = deferred<void>()
        await api.registerBodyIntercepter(() => {
            entered.resolve()
            return new Promise(() => {})
        })
        const active = serve(args => args.serve ? { state: 'call', id: '1', call: {
            kind, preparing: true, label: 'openai_basic', body: { count: 0 },
        } } : observation.promise)
        await entered.promise
        window.dispatchEvent(new Event('pagehide'))
        await expect(active.finished).rejects.toThrow('Native preparation page closed')
        host = undefined
    })

    it('rejects a plugin call delivered to the preparation host before running the registered replacer', async () => {
        const replacer = vi.fn((messages: typeof request.call.messages) => messages)
        await api.addRisuReplacer('beforeRequest', replacer)
        const answers: unknown[] = []
        boundary.invoke.mockImplementation(async (command: string, args: ExchangeArgs) => {
            expect(command).toBe('native_generation_host_exchange')
            expect(args.preparation).toBe(true)
            if (!args.serve) return observation.promise
            if (!args.answer) return request
            answers.push(args.answer)
            return closed
        })
        const preparation = startNativeInferenceHost(ticket, { localEmbedding: true, localSummary: true, assertCurrent() {} })
        try {
            await expect(preparation.finished).rejects.toThrow('Invalid native preparation embedding call')
            expect(replacer).not.toHaveBeenCalled()
            expect(answers).toEqual([])
        } finally { preparation.stop() }
    })

    it('runs registered v3 replacers in order and retries a lost final acknowledgement without running them twice', async () => {
        const firstEntered = deferred<void>()
        const first = deferred<void>()
        const seen: string[] = []
        await api.addRisuReplacer('beforeRequest', async (messages: typeof request.call.messages, mode: string) => {
            seen.push(`first ${mode}: ${messages[0].content}`)
            firstEntered.resolve()
            await first.promise
            return [{ ...messages[0], content: 'first replacement' }]
        })
        await api.addRisuReplacer('beforeRequest', (messages: typeof request.call.messages, mode: string) => {
            seen.push(`second ${mode}: ${messages[0].content}`)
            return [{ ...messages[0], content: 'second replacement' }]
        })
        const answers: NativeHostAnswerPart[] = []
        const active = serve(args => {
            if (!args.serve) return observation.promise
            if (!args.answer) return request
            expect(args.holding).toBe(request.id)
            answers.push(args.answer)
            if (answers.length === 1) throw new Error('Synthetic lost answer acknowledgement')
            return closed
        })
        await firstEntered.promise
        expect(startNativePluginHost({ ...ticket })).toBe(active)
        expect(seen).toEqual(['first model: synthetic'])
        first.resolve()
        await active.finished
        expect(seen).toEqual(['first model: synthetic', 'second model: first replacement'])
        expect(answers).toEqual([answers[0], answers[0]])
        expect(JSON.parse(answers[0].text)).toEqual({ ok: true, value: [{ role: 'user', content: 'second replacement' }] })
    })

    it.each(['empty', 'identity', 'throw', 'undefined', 'null', 'unencodable', 'oversize'] as const)('sends the expected %s reply through the native boundary', async result => {
        const messages = request.call.messages
        const oversized = () => [{ role: 'user', content: '한'.repeat(22 * 1024 * 1024) }]
        if (result === 'identity') await api.addRisuReplacer('beforeRequest', (value: unknown) => value)
        if (result === 'throw') await api.addRisuReplacer('beforeRequest', () => { throw new Error('Synthetic plugin failure') })
        if (result === 'undefined') await api.addRisuReplacer('beforeRequest', () => undefined)
        if (result === 'null') await api.addRisuReplacer('beforeRequest', () => null)
        if (result === 'unencodable') await api.addRisuReplacer('beforeRequest', () => 1n)
        if (result === 'oversize') await api.addRisuReplacer('beforeRequest', oversized)
        const answers: NativeHostAnswerPart[] = []
        await serve(args => {
            if (!args.serve) return observation.promise
            if (!args.answer) return request
            answers.push(args.answer)
            return closed
        }).finished
        expect(answers).toMatchObject([{ id: request.id, index: 0, last: true }])
        const outcomes = {
            empty: { ok: true },
            identity: { ok: true, value: messages },
            throw: { ok: false, message: 'Synthetic plugin failure' },
            undefined: { ok: true, value: null },
            null: { ok: true, value: null },
            unencodable: { ok: true, value: null },
            oversize: { ok: false, message: language.risuNest.plugins.generationTooLarge },
        }
        expect(JSON.parse(answers[0].text)).toEqual(outcomes[result])
    })

    it.each([
        { label: 'openai_basic', body: { model: 'synthetic', stream: false }, edit: true, outcome: { ok: true, value: { model: 'synthetic', stream: false, first: 'openai_basic' } } },
        { label: 'gemini_base', body: '{"contents":[]}', edit: true, outcome: { ok: true, value: '{"contents":[]} [first gemini_base]' } },
        { label: 'gemini_base', body: '{"contents":[]}', edit: false, outcome: { ok: true } },
        { label: 'meta_gemini', body: { usageMetadata: { totalTokenCount: 3 } }, edit: true, outcome: { ok: true } },
    ])('runs the registered v3 body interceptors for $label (edit=$edit)', async ({ label, body, edit, outcome }) => {
        const logged = vi.spyOn(console, 'error').mockImplementation(() => {})
        onTestFinished(() => logged.mockRestore())
        const seen: unknown[] = []
        if (edit) {
            await api.registerBodyIntercepter((value: unknown, type: string) => {
                seen.push(value)
                return typeof value === 'string' ? `${value} [first ${type}]` : { ...value as object, first: type }
            })
        }
        await api.registerBodyIntercepter(() => { throw new Error('Synthetic interceptor failure') })
        await api.registerBodyIntercepter((value: unknown) => {
            seen.push(value)
            return undefined
        })
        const call = { state: 'call', id: '9007199254740996', call: { kind: 'bodyIntercepter', label, body } } satisfies NativeHostExchange
        const answers: NativeHostAnswerPart[] = []
        await serve(args => {
            if (!args.serve) return observation.promise
            if (!args.answer) return call
            answers.push(args.answer)
            return closed
        }).finished
        expect(answers).toMatchObject([{ id: call.id, index: 0, last: true }])
        expect(JSON.parse(answers[0].text)).toEqual(outcome)
        // Every metadata observer receives the response's own value, with all three fields.
        const meta = { usageMetadata: { totalTokenCount: 3 }, modelStatus: undefined, promptFeedback: undefined }
        expect(seen).toStrictEqual(label === 'meta_gemini' ? [meta, meta] : edit ? [body, outcome.value] : [body])
    })

    it.each([false, true])('returns in-place edits for the next tool round separately from the outgoing replacement (mutated=%s)', async mutated => {
        const logged = vi.spyOn(console, 'error').mockImplementation(() => {})
        onTestFinished(() => logged.mockRestore())
        await api.registerBodyIntercepter((body: { count: number }) => {
            if (mutated) body.count++
            return { count: body.count, once: true }
        })
        await api.registerBodyIntercepter(() => { throw new Error('Synthetic interceptor failure') })
        const call = { state: 'call', id: '71', call: {
            kind: 'toolRoundIntercepter', label: 'openai_basic', body: { count: 0 },
        } } satisfies NativeHostExchange
        const answers: NativeHostAnswerPart[] = []
        await serve(args => {
            if (!args.serve) return observation.promise
            if (!args.answer) return call
            answers.push(args.answer)
            if (answers.length === 1) throw new Error('Synthetic lost acknowledgement')
            return closed
        }).finished
        expect(answers).toEqual([answers[0], answers[0]])
        expect(JSON.parse(answers[0].text)).toEqual({ ok: true, value: {
            ...(mutated && { body: { count: 1 } }), replacement: { count: mutated ? 1 : 0, once: true },
        } })
    })

    it.each([undefined, null])('lets a later v3 replacer recover an intermediate %s', async intermediate => {
        const recovered = [{ role: 'user', content: 'Recovered synthetic prompt.' }]
        await api.addRisuReplacer('beforeRequest', () => intermediate)
        await api.addRisuReplacer('beforeRequest', (input: unknown) => {
            expect(input).toBe(intermediate)
            return recovered
        })
        const answers: NativeHostAnswerPart[] = []
        await serve(args => {
            if (!args.serve) return observation.promise
            if (!args.answer) return request
            answers.push(args.answer)
            return closed
        }).finished
        expect(answers).toHaveLength(1)
        expect(JSON.parse(answers[0].text)).toEqual({ ok: true, value: recovered })
    })

    it('passes an intermediate non-string to the next afterRequest callback before validating the final result', async () => {
        const seen: unknown[] = []
        await api.addRisuReplacer('afterRequest', (text: string, mode: string) => {
            seen.push([text, mode])
            return 42
        })
        await api.addRisuReplacer('afterRequest', (text: unknown, mode: string) => {
            seen.push([text, mode])
            return 'Synthetic recovered text.'
        })
        const answers: NativeHostAnswerPart[] = []
        await serve(args => {
            if (!args.serve) return observation.promise
            if (!args.answer) return afterRequest
            answers.push(args.answer)
            return closed
        }).finished
        expect(seen).toEqual([['Synthetic provider text.', 'model'], [42, 'model']])
        expect(answers).toHaveLength(1)
        expect(JSON.parse(answers[0].text)).toEqual({ ok: true, value: 'Synthetic recovered text.' })
    })

    it('sends an invalid afterRequest result when the final value only serializes as a string', async () => {
        await api.addRisuReplacer('afterRequest', () => new Date('2026-01-01T00:00:00Z'))
        const answers: NativeHostAnswerPart[] = []
        await serve(args => {
            if (!args.serve) return observation.promise
            if (!args.answer) return afterRequest
            answers.push(args.answer)
            return closed
        }).finished
        expect(answers).toHaveLength(1)
        expect(JSON.parse(answers[0].text)).toEqual({ ok: true, value: null })
    })

    it.each([42, false, null, undefined])('sends the bounded fallback text for final afterRequest primitive %s', async result => {
        await api.addRisuReplacer('afterRequest', () => result)
        const answers: NativeHostAnswerPart[] = []
        await serve(args => {
            if (!args.serve) return observation.promise
            if (!args.answer) return afterRequest
            answers.push(args.answer)
            return closed
        }).finished
        expect(answers).toHaveLength(1)
        expect(JSON.parse(answers[0].text)).toEqual({ ok: false, fallbackText: String(result) })
    })

    it('allows a larger UTF-8 answer for request edits while keeping the response limit', async () => {
        const content = '한'.repeat(6 * 1024 * 1024)
        await api.addRisuReplacer('beforeRequest', () => [{ role: 'user', content }])
        await api.addRisuReplacer('afterRequest', () => content)
        await api.registerBodyIntercepter(() => ({ content }))
        const toolRound = { state: 'call', id: '9007199254740995', call: {
            kind: 'toolRoundIntercepter', label: 'openai_basic', body: {},
        } } satisfies NativeHostExchange
        const parts: string[] = []
        const answers: string[] = []
        await serve(({ serve, answer }) => {
            if (!serve) return observation.promise
            if (!answer) return request
            parts.push(answer.text)
            if (!answer.last) return { state: 'more' }
            answers.push(parts.join(''))
            parts.length = 0
            if (answers.length === 1) return toolRound
            return answers.length === 2 ? { ...afterRequest, id: '9007199254740996' } : closed
        }).finished
        const edited = JSON.parse(answers[0])
        expect(edited.ok).toBe(true)
        expect(edited.value).toEqual([{ role: 'user', content }])
        const round = JSON.parse(answers[1])
        expect(round.ok).toBe(true)
        expect(round.value).toEqual({ replacement: { content } })
        expect(JSON.parse(answers[2])).toEqual({ ok: false, message: language.risuNest.plugins.generationTooLarge })
    })

    it('cuts bounded reply parts before a surrogate pair and waits for an acknowledgement', async () => {
        const pairEdge = 262_144 - '{"ok":true,"value":[{"role":"user","content":"'.length - 1
        const messages = [{ role: 'user', content: 'x'.repeat(pairEdge) + '😀tail' }]
        await api.addRisuReplacer('beforeRequest', () => messages)
        const firstPart = deferred<NativeHostAnswerPart>()
        const acknowledgement = deferred<NativeHostExchange>()
        const parts: NativeHostAnswerPart[] = []
        const active = serve(args => {
            if (!args.serve) return observation.promise
            if (!args.answer) return request
            parts.push(args.answer)
            if (args.answer.index === 0) {
                firstPart.resolve(args.answer)
                return acknowledgement.promise
            }
            return closed
        })
        expect((await firstPart.promise).text.length).toBe(262_143)
        expect(parts).toHaveLength(1)
        acknowledgement.resolve({ state: 'more' })
        await active.finished
        expect(parts).toMatchObject([{ index: 0, last: false }, { index: 1, last: true }])
        expect(parts[1].text.startsWith('😀')).toBe(true)
        expect(JSON.parse(parts.map(part => part.text).join(''))).toEqual({ ok: true, value: messages })
    })

    it.each(['native', 'local'] as const)('abandons a held callback after %s cancellation and sends no late answer', async source => {
        const entered = deferred<void>()
        const returned = deferred<typeof request.call.messages>()
        const observed = deferred<ExchangeArgs>()
        const seen: string[] = []
        await api.addRisuReplacer('beforeRequest', () => {
            seen.push('first')
            entered.resolve()
            return returned.promise
        })
        await api.addRisuReplacer('beforeRequest', () => { seen.push('second'); return request.call.messages })
        const active = serve(args => {
            if (!args.serve) { observed.resolve(args); return observation.promise }
            return request
        })
        await entered.promise
        expect(await observed.promise).toMatchObject({ holding: request.id, answer: null })
        if (source === 'native') observation.resolve({ state: 'cancelled', id: request.id })
        else active.stop()
        await active.finished
        returned.resolve(request.call.messages)
        await Promise.resolve()
        expect(seen).toEqual(['first'])
        expect(boundary.invoke.mock.calls.map(([, args]) => args.answer)).toEqual([null, null])
    })

    it('serves a restored live slot after startup and plugin readiness', async () => {
        const handoff = deferred<void>()
        const controller = new AbortController()
        const answers: NativeHostAnswerPart[] = []
        await api.addRisuReplacer('beforeRequest', () => [{ role: 'user', content: 'restored replacement' }])
        pluginStartupGate.state.set({ phase: 'waiting', since: Date.now() })
        let attempts = 0
        boundary.invoke.mockImplementation(async (_command: string, args: ExchangeArgs) => {
            if (!args.serve && !args.holding) {
                if (++attempts === 1) throw new Error('Synthetic lost handoff reply')
                handoff.resolve()
                return { state: 'idle' }
            }
            if (!args.serve) return observation.promise
            if (!args.answer) return request
            answers.push(args.answer)
            return closed
        })
        vi.useFakeTimers({ toFake: ['setTimeout'] })
        const following = handoffNativePluginHost(ticket, controller.signal)
        const expectOnlyHandoff = async () => {
            await vi.advanceTimersByTimeAsync(60)
            expect(boundary.invoke.mock.calls.map(([, args]) => args.serve)).toEqual([false, false])
        }
        try {
            await vi.advanceTimersByTimeAsync(60)
            await handoff.promise
            await expectOnlyHandoff()
            loadedStore.set(true)
            await expectOnlyHandoff()
            pluginStartupGate.state.set({ phase: 'released', since: 0 })
            await expectOnlyHandoff()
            const frame = document.querySelector<HTMLIFrameElement>('iframe[data-risu-plugin-frame]')!
            window.dispatchEvent(new MessageEvent('message', { source: frame.contentWindow, data: { type: 'SCRIPT_SETTLED' } }))
            await vi.advanceTimersByTimeAsync(60)
            await following
            expect(JSON.parse(answers[0].text)).toEqual({ ok: true, value: [{ role: 'user', content: 'restored replacement' }] })
        } finally {
            controller.abort()
            await following
            vi.useRealTimers()
        }
    })

    it('abandons a restored slot whose ticket settles while plugins are still starting', async () => {
        boundary.invoke.mockResolvedValue({ state: 'idle' })
        const controller = new AbortController()
        const following = handoffNativePluginHost(ticket, controller.signal)
        await Promise.resolve()
        controller.abort()
        await following
        expect(boundary.invoke.mock.calls.map(([, args]) => args.serve)).toEqual([false])
    })

    // Script handlers are not removed when a plugin unloads, so each test removes its own.
    async function withScriptHandlers(handlers: ((text: unknown) => unknown)[], run: () => Promise<void>,
        mode: 'editprocess' | 'editoutput' | 'editinput' = 'editprocess') {
        for (const handler of handlers) await api.addRisuScriptHandler(mode, handler as never)
        try { await run() }
        finally { for (const handler of handlers) await api.removeRisuScriptHandler(mode, handler as never) }
    }

    const providerId = '21'
    // V3 rewrites argument.mode in place. Each native exchange delivers a fresh argument.
    function providerRequest(preparing?: true, collectStream?: true, name = 'synthetic', id = providerId): NativeHostExchange {
        return { state: 'call', id, call: { kind: 'provider', name, preparing, collectStream, argument: {
            prompt_chat: [], mode: 'model', max_tokens: 20, bias: [], temperature: 1, frequency_penalty: 0,
            presence_penalty: 0, min_p: 0, top_k: 0, top_p: 1, repetition_penalty: 1,
        } } }
    }
    const preview = { state: 'call', id: '22', call: { kind: 'script', mode: 'editoutput', text: 'First' } } satisfies NativeHostExchange

    it.each([false, true])('pins restored providers at readiness and reports a stream only for the original wrapper (replaced=%s)', async replaced => {
        const recipients: string[] = []
        function register(name: string) {
            api.addProvider('synthetic', async () => {
                recipients.push(name)
                return { success: true, content: new ReadableStream<string>({ start(controller) { controller.close() } }) }
            })
        }
        register('original')
        loadedStore.set(true)
        pluginStartupGate.state.set({ phase: 'released', since: 0 })
        const frame = document.querySelector<HTMLIFrameElement>('iframe[data-risu-plugin-frame]')!
        window.dispatchEvent(new MessageEvent('message', { source: frame.contentWindow, data: { type: 'SCRIPT_SETTLED' } }))
        const answers: unknown[] = []
        let streaming: boolean | undefined
        boundary.invoke.mockImplementation(async (_command: string, args: ExchangeArgs) => {
            if (!args.serve) return args.holding ? observation.promise : { state: 'idle' }
            if (!args.answer) {
                if (replaced) register('replacement')
                return providerRequest()
            }
            answers.push(JSON.parse(args.answer.text).value)
            return args.answer.chunk ? { state: 'more' } : closed
        })
        await handoffNativePluginHost(ticket, new AbortController().signal, () => reply => { streaming = reply })
        expect(recipients).toEqual(replaced ? [] : ['original'])
        expect(streaming).toBe(!replaced)
        expect(answers).toEqual(replaced ? [{ kind: 'fail', value: language.pluginProviderNotFound }] : [{ kind: 'open' }, { kind: 'end' }])
    })

    it('names the plugin with its answer and remembers the requests that it reports for the reply', async () => {
        const read = deferred<void>()
        await api.addProvider('synthetic', async arg => {
            const report = (body: string, model?: string) => api.risunestReportProviderRequest({ scope: Reflect.get(arg, 'risunestRequestScope'), body, model })
            report('{"round":1}')
            return { success: true, content: new ReadableStream<string>({
                start(controller) { controller.enqueue('Text') },
                async pull(controller) {
                    await read.promise
                    report('{"round":2}', 'wire-model')
                    controller.close()
                },
            }) }
        }, { risunestRequestLog: true })
        const answers: { kind: string }[] = []
        const generationId = crypto.randomUUID()
        await serve(({ serve, answer }) => {
            if (!serve) return observation.promise
            if (!answer) {
                const request = providerRequest()
                return { ...request, call: { ...(request as { call: NativeHostCall }).call, generationId } } as NativeHostExchange
            }
            answers.push(JSON.parse(answer.text).value)
            if (answers.at(-1)!.kind === 'delta') read.resolve()
            return answer.chunk ? { state: 'more' } : closed
        }).finished
        const provider = { name: 'synthetic', plugin: plugin.name, reportsRequests: true }
        expect(answers).toEqual([{ kind: 'open', provider }, { kind: 'delta', value: 'Text' },
            { kind: 'end', provider: { ...provider, modelId: 'wire-model' } }])
        expect(requestsForGeneration(generationId).map(({ body, modelId }) => [body, modelId]))
            .toEqual([['{"round":1}', undefined], ['{"round":2}', 'wire-model']])
    })

    // The request of a view or of IGP, which follows the stored reply.
    function followUp(exchange: NativeHostExchange): NativeHostExchange {
        if (exchange.state !== 'call') throw new Error('Expected a call')
        return { ...exchange, call: { ...exchange.call, followUp: true } }
    }

    it.each(['view', 'IGP'])('answers a provider stream of the %s request without reading it and serves the next hook', async request => {
        const streamEvents: string[] = []
        const stream = new ReadableStream<string>({
            pull(controller) { streamEvents.push('read'); controller.close() },
            cancel() { streamEvents.push('cancel') },
        }, { highWaterMark: 0 })
        api.addProvider('synthetic', async () => ({ success: true, content: stream }))
        await api.addRisuReplacer('afterRequest', (text: string) => text + '!')
        const answers: NativeHostAnswerPart[] = []
        const lanes = new Set<unknown>()
        const respond = ({ serve, answer, emotion }: ExchangeArgs) => {
            lanes.add(emotion)
            if (!serve) return observation.promise
            if (!answer) return followUp(providerRequest())
            answers.push(answer)
            return answer.id === providerId ? followUp(afterRequest) : closed
        }
        const preparingProviders = prepareProviders()
        const onProviderStart = vi.fn(() => () => {})
        await serve(respond, { preparingProviders, onProviderStart }, request === 'IGP' ? 'send' : 'view').finished
        expect(streamEvents).toEqual(['cancel'])
        expect(answers.map(part => [part.chunk, JSON.parse(part.text)])).toEqual([
            [undefined, { ok: true, value: { kind: 'open' } }], [undefined, { ok: true, value: 'Synthetic provider text.!' }],
        ])
        // The send reports the start of its own reply only.
        expect(onProviderStart).not.toHaveBeenCalled()
        expect([...lanes]).toEqual([request === 'IGP' ? undefined : true])
    })

    it.each([
        ['fallback prompt', 'before dispatch'], ['fallback prompt', 'during permission review'],
        ['request after the reply', 'before dispatch'], ['request after the reply', 'during permission review'],
    ])('withholds the %s if the provider is replaced %s', async (request, timing) => {
        const nested = request !== 'fallback prompt'
        const recipients: string[] = []
        function register(name: string) {
            api.addProvider('synthetic', async () => {
                recipients.push(name)
                return { success: true, content: name }
            })
        }
        register('original')
        const db = getDatabase()
        const { fallbackModels } = db
        db.fallbackModels = { ...fallbackModels, model: ['ollama-hosted', 'pluginmodel:::synthetic'] }
        onTestFinished(() => { db.fallbackModels = fallbackModels })
        const pins = nested ? { preparingProviders: prepareProviders() }
            : { providerPins: pinNativeProviders(captureNativeHost(undefined, 'send').plugins) }
        if (timing === 'before dispatch') register('replacement')
        else {
            const permissions = getPluginPermissionStore()
            installPluginPermissionStore({ ...permissions, isGranted(hash, permission) {
                if (permission === 'provider') register('replacement')
                return permissions.isGranted(hash, permission)
            } })
        }
        const answers: NativeHostAnswerPart[] = []
        await serve(({ serve, answer }) => {
            if (!serve) return observation.promise
            if (!answer) return nested ? followUp(providerRequest()) : providerRequest()
            answers.push(answer)
            return closed
        }, pins).finished
        expect(recipients).toEqual([])
        expect(answers.map(answer => JSON.parse(answer.text))).toEqual([
            { ok: true, value: { kind: 'fail', value: language.pluginProviderNotFound } },
        ])
    })

    function prepareProviders(memory = false) {
        const db = getDatabase()
        const { subModel, fallbackModels } = db
        try {
            db.subModel = 'pluginmodel:::synthetic'
            if (!memory) db.fallbackModels = { ...fallbackModels, model: [db.subModel, 'pluginmodel:::next'] }
            return capturePreparingProviders(captureNativeHost(undefined, memory ? 'submodel' : 'send', !memory).plugins)
        } finally {
            db.subModel = subModel
            db.fallbackModels = fallbackModels
        }
    }

    it.each(['before', 'during'] as const)('rejects a preparing provider replaced %s permission lookup', async when => {
        const guests: string[] = []
        const guest = (id: string) => async () => {
            guests.push(id)
            return { success: true, content: id }
        }
        api.addProvider('synthetic', guest('obsolete'))
        api.addProvider('next', guest('fallback'))
        const preparingProviders = prepareProviders()
        const replace = () => api.addProvider('synthetic', guest('replacement'))
        if (when === 'before') replace()
        const permissions = getPluginPermissionStore()
        installPluginPermissionStore({
            ...permissions,
            async lastGrantAt(owner, action) {
                const granted = await permissions.lastGrantAt(owner, action)
                if (action === 'provider') {
                    guests.push('permission')
                    if (when === 'during') replace()
                }
                return granted
            },
        })
        const outcome = await serve(({ serve, answer }) => {
            if (!serve) return observation.promise
            if (!answer) return providerRequest(true)
            if (answer.id === providerId && JSON.parse(answer.text).value?.kind === 'fail') {
                return providerRequest(true, undefined, 'next', '23')
            }
            return closed
        }, { preparingProviders }).finished.catch(error => error)
        host = undefined
        expect(guests.join(), `${when} permission identity`).toBe(when === 'before' ? '' : 'permission')
        expect(outcome, `${when} permission rejection`).toMatchObject({ message: 'Native preparation provider changed' })
    })

    it('cancels a memory provider stream without reading a chunk', async () => {
        const streamEvents: string[] = []
        const stream = new ReadableStream<string>({
            pull(controller) { streamEvents.push('read'); controller.close() },
            cancel() { streamEvents.push('cancel') },
        }, { highWaterMark: 0 })
        api.addProvider('synthetic', async () => ({ success: true, content: stream }))
        const answers: NativeHostAnswerPart[] = []
        await serve(({ serve, answer }) => {
            if (!serve) return observation.promise
            if (!answer) return providerRequest(true)
            answers.push(answer)
            return closed
        }, { preparingProviders: prepareProviders(true) }).finished
        expect(streamEvents).toEqual(['cancel'])
        expect(answers.map(part => [part.chunk, JSON.parse(part.text)])).toEqual([
            [undefined, { ok: true, value: { kind: 'open' } }],
        ])
    })

    it.each(['before the primary request phase', 'after the reply'])('collects a nested provider stream %s', async time => {
        const nested = (exchange: NativeHostExchange) => time === 'after the reply' ? followUp(exchange) : exchange
        const preparing = time === 'after the reply' ? undefined : true
        const chunks = ['First', ' second']
        const stream = new ReadableStream<string>({
            pull(controller) {
                if (chunks.length) controller.enqueue(chunks.shift()!)
                else controller.close()
            },
        }, { highWaterMark: 0 })
        api.addProvider('synthetic', async () => ({ success: true, content: stream }))
        const next = vi.fn(async () => ({ success: true, content: 'late' }))
        api.addProvider('next', next)
        const answers: NativeHostAnswerPart[] = []
        await serve(({ serve, answer }) => {
            if (!serve) return observation.promise
            if (!answer) return nested(providerRequest(preparing, true))
            answers.push(answer)
            if (answer.chunk) return { state: 'more' }
            host!.stop()
            return nested(providerRequest(preparing, true, 'next', '23'))
        }, { preparingProviders: prepareProviders(), bufferedProviders: true,
            requestPhase: preparing ? new Promise<void>(() => {}) : Promise.resolve() }).finished
        expect(answers.map(part => [part.index, part.chunk, JSON.parse(part.text).value]), 'nested stream parts').toEqual([
            [0, true, { kind: 'open' }], [1, true, { kind: 'delta', value: 'First' }],
            [2, true, { kind: 'delta', value: ' second' }], [3, undefined, { kind: 'end' }],
        ])
        expect(next).not.toHaveBeenCalled()
    })

    it.each<{ name: string, chunks: (string | Uint8Array)[], noRetry?: unknown, unit: object }>([
        { name: 'text', chunks: ['Synthetic ', 'error'], unit: {} },
        { name: 'bytes', chunks: [new TextEncoder().encode('Synthetic '), new TextEncoder().encode('error')], unit: {} },
        { name: 'text of a request that must not be repeated', chunks: ['Synthetic ', 'error'], noRetry: true, unit: { noRetry: true } },
        { name: 'text with a wrong flag', chunks: ['Synthetic ', 'error'], noRetry: 'yes', unit: {} },
    ])('answers a failure with the error that the provider streamed as $name before the stream broke off', async ({ chunks, noRetry, unit }) => {
        const stream = new ReadableStream<string | Uint8Array>({
            pull(controller) {
                if (chunks.length) controller.enqueue(chunks.shift()!)
                else controller.error(new Error('Synthetic break'))
            },
        })
        vi.spyOn(console, 'error').mockImplementation(() => {})
        api.addProvider('synthetic', async () => ({ success: false, content: stream, noRetry }) as never)
        const answers: unknown[] = []
        await serve(({ serve, answer }) => {
            if (!serve) return observation.promise
            if (!answer) return providerRequest()
            answers.push(JSON.parse(answer.text))
            return closed
        }).finished
        expect(answers).toEqual([{ ok: true, value: { kind: 'fail', value: 'Synthetic error', ...unit } }])
    })

    it('waits for the delta acknowledgement while serving an editoutput preview on the held provider', async () => {
        const chunks = ['First', ' second']
        const stream = new ReadableStream<string>({
            pull(controller) {
                if (chunks.length) controller.enqueue(chunks.shift()!)
                else controller.close()
            },
        }, { highWaterMark: 0 })
        api.addProvider('synthetic', async () => ({ success: true, content: stream }))
        const receipt = deferred<NativeHostExchange>()
        const answers: NativeHostAnswerPart[] = []
        let previewAnswer: unknown
        let remaining: string[] = []
        await withScriptHandlers([text => text + '!'], async () => {
            await serve(({ serve, holding, answer }) => {
                if (!serve) {
                    if (!answer) return holding === providerId ? observation.promise : new Promise(() => {})
                    previewAnswer = { holding, id: answer.id, result: JSON.parse(answer.text) }
                    remaining = [...chunks]
                    receipt.resolve({ state: 'more' })
                    return { state: 'idle' }
                }
                if (!answer) return providerRequest()
                answers.push(answer)
                if (answer.index === 1) {
                    observation.resolve(preview)
                    return receipt.promise
                }
                return answer.chunk ? { state: 'more' } : closed
            }).finished
        }, 'editoutput')
        expect(remaining).toEqual([' second'])
        expect(previewAnswer).toEqual({ holding: providerId, id: preview.id, result: { ok: true, value: 'First!' } })
        expect(answers.map(part => [part.index, part.chunk, JSON.parse(part.text).value])).toEqual([
            [0, true, { kind: 'open' }], [1, true, { kind: 'delta', value: 'First' }],
            [2, true, { kind: 'delta', value: ' second' }], [3, undefined, { kind: 'end' }],
        ])
    })

    it('serves Lua questions, a missing persona icon and editoutput after the provider end acknowledgement goes idle', async () => {
        const stream = new ReadableStream<string>({ start(controller) { controller.enqueue('First'); controller.close() } })
        api.addProvider('synthetic', async () => ({ success: true, content: stream }))
        const calls: NativeHostExchange[] = [
            { state: 'call', id: '23', call: { kind: 'dialog', type: 'input', msg: 'Name?', deferred: true } },
            { state: 'call', id: '24', call: { kind: 'dialog', type: 'confirm', msg: 'Save?', deferred: true } },
            { state: 'call', id: '25', call: { kind: 'luaAvatar', avatar: 'persona', characterId: 'synthetic' } },
            preview,
        ]
        const done = deferred<NativeHostExchange>()
        const answers: NativeHostAnswerPart[] = []
        let next = deferred<NativeHostExchange>()
        let started = false
        let ended = false
        await withScriptHandlers([text => text + '!'], async () => {
            const active = serve(({ serve, holding, answer }) => {
                if (serve) {
                    if (!started) { started = true; return providerRequest() }
                    if (answer) return answer.chunk ? { state: 'more' } : { state: 'idle' }
                    // The foreground has returned from the final delivery. Expire the old observation.
                    ended = true
                    observation.resolve({ state: 'idle' })
                    return done.promise
                }
                if (answer) {
                    answers.push(answer)
                    if (!answer.opened) {
                        if (answer.id === preview.id) done.resolve(closed)
                        next.resolve({ state: 'idle' })
                        next = deferred<NativeHostExchange>()
                    }
                    return { state: 'idle' }
                }
                if (!ended) return observation.promise
                if (holding === providerId) return calls.shift() ?? done.promise
                // The observer can poll the same ID before answerPreview clears it.
                if (answers.some(part => part.id === holding && part.last && !part.opened)) return { state: 'idle' }
                return next.promise
            }, {
                avatarTarget: { characterId: 'synthetic', assertCurrent() {} },
                beforeNextChoice: async () => () => true,
            })
            try {
                await vi.waitFor(() => expect(get(alertStore)).toMatchObject({ type: 'input', msg: 'Name?' }))
                alertStore.set({ type: 'none', msg: 'Ada' })
                await vi.waitFor(() => expect(get(alertStore)).toMatchObject({ type: 'ask', msg: 'Save?' }))
                alertStore.set({ type: 'none', msg: 'yes' })
                await vi.waitFor(() => expect(answers.map(part => [part.id, part.opened ? 'opened' : JSON.parse(part.text)])).toEqual([
                    ['23', 'opened'], ['23', { ok: true, value: 'Ada' }],
                    ['24', 'opened'], ['24', { ok: true, value: true }],
                    ['25', { ok: true, value: '' }],
                    [preview.id, { ok: true, value: 'First!' }],
                ]))
                await active.finished
            } finally {
                active.stop()
                if (alertStore.dialogVisible()) alertStore.set({ type: 'none', msg: '' })
            }
        }, 'editoutput')
    })

    it('cancels a blocked provider read while a preview handler is still pending', async () => {
        const blocked = deferred<string>()
        const previewStarted = deferred<void>()
        let cancelled = false
        const stream = new ReadableStream<string>({
            pull() { observation.resolve(preview) },
            cancel() { cancelled = true },
        }, { highWaterMark: 0 })
        api.addProvider('synthetic', async () => ({ success: true, content: stream }))
        try {
            await withScriptHandlers([() => { previewStarted.resolve(); return blocked.promise }], async () => {
                await serve(async ({ serve, holding, answer }) => {
                    if (serve) return answer ? { state: 'more' } : providerRequest()
                    if (holding !== preview.id) return observation.promise
                    await previewStarted.promise
                    return { state: 'cancelled', id: providerId }
                }).finished
            }, 'editoutput')
            expect(cancelled).toBe(true)
        } finally {
            blocked.resolve('late result')
        }
    })

    const script = { state: 'call', id: '9007199254740996',
        call: { kind: 'script', mode: 'editprocess', text: 'Synthetic entry.' } } satisfies NativeHostExchange

    it.each<[string, ((value: unknown) => unknown)[], unknown[], object]>([
        ['no handler', [], [], { ok: true }],
        ['nullish results', [() => undefined, () => null], ['Synthetic entry.', 'Synthetic entry.'], { ok: true }],
        ['the same text', [text => `${text}`], ['Synthetic entry.'], { ok: true }],
        ['a changed text', [text => `${text} one`, () => undefined, text => `${text} two`],
            ['Synthetic entry.', 'Synthetic entry. one', 'Synthetic entry. one'], { ok: true, value: 'Synthetic entry. one two' }],
        ['a recovered intermediate value', [() => 42, value => `recovered ${value}`], ['Synthetic entry.', 42],
            { ok: true, value: 'recovered 42' }],
        ['a value that is not text', [() => 42], ['Synthetic entry.'], { ok: true, value: false }],
        ['a throw', [() => { throw new Error('Synthetic handler failure') }, () => 'unreached'], ['Synthetic entry.'],
            { ok: false, message: 'Synthetic handler failure' }],
    ])('answers an editprocess chain with %s', async (_name, handlers, inputs, outcome) => {
        const seen: unknown[] = []
        const traced = handlers.map(handler => (value: unknown) => { seen.push(value); return handler(value) })
        await withScriptHandlers(traced, async () => {
            const answers: NativeHostAnswerPart[] = []
            await serve(args => {
                if (!args.serve) return observation.promise
                if (!args.answer) return script
                answers.push(args.answer)
                return closed
            }).finished
            expect(answers).toMatchObject([{ id: script.id, index: 0, last: true }])
            expect(JSON.parse(answers[0].text)).toEqual(outcome)
            expect(seen).toEqual(inputs)
        })
    })

    const input = { state: 'call', id: '9007199254740998',
        call: { kind: 'script', mode: 'editinput', text: 'Synthetic composer.' } } satisfies NativeHostExchange

    it.each<[string, ((value: unknown) => unknown)[], unknown[], object]>([
        ['two handlers in registration order', [text => `${text} one`, text => `${text} two`],
            ['Synthetic composer.', 'Synthetic composer. one'], { ok: true, value: 'Synthetic composer. one two' }],
        ['nullish results', [() => undefined, () => null], ['Synthetic composer.', 'Synthetic composer.'], { ok: true }],
        ['a throw', [() => { throw new Error('Synthetic handler failure') }, () => 'unreached'], ['Synthetic composer.'],
            { ok: false, message: 'Synthetic handler failure' }],
    ])('answers the editinput call of a native input submit with %s', async (_name, handlers, inputs, outcome) => {
        const seen: unknown[] = []
        const traced = handlers.map(handler => (value: unknown) => { seen.push(value); return handler(value) })
        await withScriptHandlers(traced, async () => {
            const answers: NativeHostAnswerPart[] = []
            boundary.invoke.mockImplementation(async (command: string, args: Omit<ExchangeArgs, 'ticket'> & { operation: string }) => {
                expect([command, args.operation]).toEqual(['native_script_input_host_exchange', 'synthetic-operation'])
                if (!args.serve) return observation.promise
                if (!args.answer) return input
                answers.push(args.answer)
                return closed
            })
            await (host = startNativeInputHost('synthetic-operation')).finished
            expect(answers).toMatchObject([{ id: input.id, index: 0, last: true }])
            expect(JSON.parse(answers[0].text)).toEqual(outcome)
            expect(seen).toEqual(inputs)
        }, 'editinput')
    })

    const output = { state: 'call', id: '9007199254740997',
        call: { kind: 'script', mode: 'editoutput', text: 'Synthetic reply.' } } satisfies NativeHostExchange

    it.each([
        ['a request call', request, 'replacer', { ok: true, value: request.call.messages }],
        ['an editoutput call', output, 'editoutput Synthetic reply.', { ok: true }],
    ] as const)('runs editprocess calls during preparation and holds %s until the request phase opens', async (_name, held, ran, answered) => {
        const order: string[] = []
        const requestPhase = deferred<void>()
        await api.addRisuReplacer('beforeRequest', (messages: typeof request.call.messages) => {
            order.push('replacer')
            return messages
        })
        const editOutput = (text: unknown) => { order.push(`editoutput ${text}`); return undefined }
        await withScriptHandlers([editOutput], () => withScriptHandlers([(text: unknown) => { order.push(`script ${text}`); return undefined }], async () => {
            const answers: NativeHostAnswerPart[] = []
            const calls: NativeHostExchange[] = [script, held]
            const delivered = deferred<void>()
            boundary.invoke.mockImplementation(async (_command: string, args: ExchangeArgs) => {
                if (!args.serve) return observation.promise
                if (args.answer) answers.push(args.answer)
                const next = calls.shift()
                if (next === held) delivered.resolve()
                return next ?? closed
            })
            host = startNativePluginHost(ticket, undefined, { requestPhase: requestPhase.promise })
            await delivered.promise
            await vi.waitFor(() => expect(answers).toHaveLength(1))
            await new Promise(resolve => setTimeout(resolve, 0))
            expect(order).toEqual(['script Synthetic entry.'])
            requestPhase.resolve()
            await host.finished
            expect(order).toEqual(['script Synthetic entry.', ran])
            expect(answers.map(answer => JSON.parse(answer.text))).toEqual([{ ok: true }, answered])
        }), 'editoutput')
    })

    it('answers an editoutput call with the editoutput chain alone', async () => {
        const seen: string[] = []
        await withScriptHandlers([text => { seen.push(`editprocess ${text}`); return 'Unexpected.' }], () =>
            withScriptHandlers([text => { seen.push(`editoutput ${text}`); return `${text} edited` }], async () => {
                const answers: NativeHostAnswerPart[] = []
                await serve(args => {
                    if (!args.serve) return observation.promise
                    if (!args.answer) return output
                    answers.push(args.answer)
                    return closed
                }).finished
                expect(answers).toMatchObject([{ id: output.id, index: 0, last: true }])
                expect(JSON.parse(answers[0].text)).toEqual({ ok: true, value: 'Synthetic reply. edited' })
                expect(seen).toEqual(['editoutput Synthetic reply.'])
            }, 'editoutput'))
    })

    it.each([
        { name: 'reports it', released: async () => ({ state: 'idle' }), shown: true },
        { name: 'reports nothing for a reply that needs no page', released: async () => closed },
        { name: 'reports it when the core cannot be told either', released: async () => { throw new Error('Synthetic lost release') }, shown: true },
        { name: 'reports nothing for a reply the core has forgotten', released: async () => {
            throw { code: 'validation', message: 'native-generation:unknown-ticket' }
        } },
    ])('releases a restored reply whose first exchange is refused and $name', async ({ released, shown }) => {
        const sent: ExchangeArgs[] = []
        boundary.invoke.mockImplementation(async (_command: string, args: ExchangeArgs & { releasePlugins?: true }) => {
            sent.push(args)
            if (args.releasePlugins) return released()
            throw { code: 'validation', message: 'native-generation:host-consumer-limit' }
        })
        const following = expect(handoffNativePluginHost(ticket, new AbortController().signal))
        if (shown) await following.rejects.toThrow(language.risuNest.nativeGeneration.interrupted.replace('{0}', 'native-generation:host-consumer-limit'))
        else await following.resolves.toBeUndefined()
        expect(sent.at(-1)).toMatchObject({ ticket, serve: false, releasePlugins: true })
    })

    it('tries a lost release once more after a pause', async () => {
        vi.useFakeTimers({ toFake: ['setTimeout'] })
        let releases = 0
        boundary.invoke.mockImplementation(async (_command: string, args: ExchangeArgs & { releasePlugins?: true }) => {
            if (!args.releasePlugins) throw { code: 'validation', message: 'native-generation:host-consumer-limit' }
            if (++releases <= 3) throw new Error('Synthetic lost release')
            return closed
        })
        try {
            const following = expect(handoffNativePluginHost(ticket, new AbortController().signal)).resolves.toBeUndefined()
            await vi.advanceTimersByTimeAsync(500)
            expect(releases).toBe(3)
            await vi.advanceTimersByTimeAsync(1_000)
            await following
            expect(releases).toBe(4)
        } finally { vi.useRealTimers() }
    })

    // The core gives up a page that runs for more than a minute and leaves a waiting step alone.
    it('keeps claiming a restored slot while plugins are still starting', async () => {
        vi.useFakeTimers({ toFake: ['setTimeout', 'Date'] })
        const claims: number[] = []
        const controller = new AbortController()
        boundary.invoke.mockImplementation(async () => {
            claims.push(Date.now())
            return { state: claims.length < 8 ? 'idle' : 'closed' }
        })
        try {
            const following = handoffNativePluginHost(ticket, controller.signal)
            await vi.advanceTimersByTimeAsync(120_000)
            await following
            expect(claims).toHaveLength(8)
            for (const [index, claim] of claims.slice(1).entries()) expect(claim - claims[index]).toBeLessThan(25_000)
        } finally {
            controller.abort()
            vi.useRealTimers()
        }
    })

    it('hands off a restored ticket once with an empty slot and does not serve it', async () => {
        boundary.invoke.mockResolvedValue(closed)
        await handoffNativePluginHost(ticket, new AbortController().signal)
        expect(boundary.invoke.mock.calls).toEqual([['native_generation_host_exchange', {
            ticket, consumer: expect.any(String), serve: false, holding: null, answer: null, waitMs: 0,
        }]])
    })
})

describe('native trigger dialogs', () => {
    const dialog = (id: string, call: Extract<NativeHostCall, { kind: 'dialog' }>) => ({ state: 'call', id, call }) satisfies NativeHostExchange

    // Serves the calls in order and records each answer.
    function serveCalls(calls: NativeHostExchange[], answers: NativeHostAnswerPart[]) {
        return serve(args => {
            if (!args.serve) return observation.promise
            if (args.answer) answers.push(args.answer)
            return calls.shift() ?? closed
        })
    }

    it.each<[string, Extract<NativeHostCall, { kind: 'dialog' }>, object, string, object]>([
        ['an input', { kind: 'dialog', type: 'input', msg: 'Synthetic name?' }, { type: 'input', msg: 'Synthetic name?', defaultValue: '' },
            'Typed name', { ok: true, value: 'Typed name' }],
        ['an input with a default', { kind: 'dialog', type: 'input', msg: 'Synthetic name?', default: 'Rin' },
            { type: 'input', msg: 'Synthetic name?', defaultValue: 'Rin' }, 'Rin', { ok: true, value: 'Rin' }],
        ['a select with a display', { kind: 'dialog', type: 'select', msg: ['a', 'b'], display: 'Pick one' },
            { type: 'select', msg: '__DISPLAY__Pick one||a||b' }, '1', { ok: true, value: '1' }],
        ['a select', { kind: 'dialog', type: 'select', msg: ['a', 'b'] }, { type: 'select', msg: 'a||b' }, '0', { ok: true, value: '0' }],
        ['an accepted confirm', { kind: 'dialog', type: 'confirm', msg: 'Sure?' }, { type: 'ask', msg: 'Sure?' }, 'yes', { ok: true, value: true }],
        ['a declined confirm', { kind: 'dialog', type: 'confirm', msg: 'Sure?' }, { type: 'ask', msg: 'Sure?' }, 'no', { ok: true, value: false }],
    ])('answers %s with what the closed dialog returns', async (_name, call, shown, closedWith, answer) => {
        const answers: NativeHostAnswerPart[] = []
        const active = serveCalls([dialog('9007199254740997', call)], answers)
        await vi.waitFor(() => expect(get(alertStore)).toMatchObject(shown))
        expect(answers).toEqual([])
        alertStore.set({ type: 'none', msg: closedWith })
        await active.finished
        expect(answers.map(part => JSON.parse(part.text))).toEqual([answer])
    })

    it.each(['normal', 'error'] as const)('answers a %s notice once it is shown, before it is closed', async type => {
        const errors = vi.spyOn(console, 'error').mockImplementation(() => {})
        const answers: NativeHostAnswerPart[] = []
        try {
            await serveCalls([dialog('9007199254740997', { kind: 'dialog', type, msg: 'Synthetic notice.' })], answers).finished
            expect(get(alertStore)).toMatchObject({ type, msg: 'Synthetic notice.' })
            expect(answers.map(part => JSON.parse(part.text))).toEqual([{ ok: true }])
        } finally {
            alertStore.set({ type: 'none', msg: '' })
            errors.mockRestore()
        }
    })

    it('speaks a command text with the voice of the selected character', async () => {
        const spoken: string[] = []
        vi.stubGlobal('SpeechSynthesisUtterance', class { constructor(readonly text: string) {} })
        vi.stubGlobal('speechSynthesis', { getVoices: () => [], speak: ({ text }: { text: string }) => { spoken.push(text) } })
        onTestFinished(() => { vi.unstubAllGlobals() })
        const database = getDatabase()
        const { characters } = database
        onTestFinished(() => { database.characters = characters; selectedCharID.set(-1) })
        database.characters = [{ type: 'character', chaId: 'synthetic', ttsMode: 'webspeech', chats: [{ message: [] }], chatPage: 0 }] as never
        selectedCharID.set(0)
        const answers: NativeHostAnswerPart[] = []
        await serveCalls([dialog('9007199254740997', { kind: 'dialog', type: 'speak', msg: 'Synthetic *speech*.' })], answers).finished
        expect(spoken).toEqual(['Synthetic speech.'])
        expect(answers.map(part => JSON.parse(part.text))).toEqual([{ ok: true }])
    })

    it.each(['send', 'input', 'interaction'] as const)('queues overlapping Lua questions once and sends their answers under the original ids (%s)', async owner => {
        const input = dialog('9007199254740997', { kind: 'dialog', type: 'input', msg: 'Name?', deferred: true })
        const confirm = dialog('9007199254740998', { kind: 'dialog', type: 'confirm', msg: 'Save?', deferred: true })
        const calls = [input, confirm]
        const opened: NativeHostAnswerPart[] = []
        const answers: NativeHostAnswerPart[] = []
        const active = serve(({ serve, answer, holding, waitMs }) => {
            if (serve) return calls.shift() ?? observation.promise
            if (!answer) return observation.promise
            expect({ holding, waitMs }).toEqual({ holding: answer.id, waitMs: 0 })
            if (answer.opened) {
                opened.push(answer)
                if (opened.length === 1) throw new Error('Synthetic lost opening acknowledgement')
            } else {
                answers.push(answer)
                if (answers.length === 1) throw new Error('Synthetic lost answer acknowledgement')
                if (answer.id === confirm.id) observation.resolve(closed)
            }
            return { state: 'idle' }
        }, undefined, owner)
        try {
            await vi.waitFor(() => expect(opened).toEqual([input.id, input.id, confirm.id].map(id =>
                ({ opened: true, id, index: 0, last: true, text: '' }))))
            expect(get(alertStore)).toMatchObject({ type: 'input', msg: 'Name?' })
            expect(answers).toEqual([])
            alertStore.set({ type: 'none', msg: 'Typed name' })
            await vi.waitFor(() => expect(get(alertStore)).toMatchObject({ type: 'ask', msg: 'Save?' }))
            await vi.waitFor(() => expect(answers).toHaveLength(2))
            alertStore.set({ type: 'none', msg: 'yes' })
            await vi.waitFor(() => expect(answers.map(part => [part.id, JSON.parse(part.text)])).toEqual([
                [input.id, { ok: true, value: 'Typed name' }], [input.id, { ok: true, value: 'Typed name' }],
                [confirm.id, { ok: true, value: true }],
            ]))
            await active.finished
            expect(alertStore.hasDialogs()).toBe(false)
        } finally {
            active.stop()
            while (alertStore.hasDialogs()) {
                await vi.waitFor(() => expect(alertStore.dialogVisible()).toBe(true))
                alertStore.set({ type: 'none', msg: '' })
            }
        }
    })

    it('queues the dialog that follows a notice behind it, as TS does', async () => {
        const answers: NativeHostAnswerPart[] = []
        const shown: string[] = []
        const input = dialog('9007199254740998', { kind: 'dialog', type: 'input', msg: 'Synthetic name?' })
        const calls: NativeHostExchange[] = [dialog('9007199254740997', { kind: 'dialog', type: 'normal', msg: 'Synthetic notice.' }), input]
        const delivered = deferred<void>()
        const unsubscribe = alertStore.subscribe(value => { if (value.type !== 'none') shown.push(value.type) })
        try {
            const active = serve(args => {
                if (!args.serve) return observation.promise
                if (args.answer) answers.push(args.answer)
                const next = calls.shift()
                if (next === input) delivered.resolve()
                return next ?? closed
            })
            await delivered.promise
            await new Promise(resolve => setTimeout(resolve, 0))
            expect(answers.map(part => JSON.parse(part.text))).toEqual([{ ok: true }])
            expect(get(alertStore)).toMatchObject({ type: 'normal', msg: 'Synthetic notice.' })
            alertStore.set({ type: 'none', msg: '' })
            await vi.waitFor(() => expect(get(alertStore)).toMatchObject({ type: 'input', msg: 'Synthetic name?' }))
            alertStore.set({ type: 'none', msg: 'Typed name' })
            await active.finished
            expect(shown).toEqual(['normal', 'input'])
            expect(answers.map(part => JSON.parse(part.text))).toEqual([{ ok: true }, { ok: true, value: 'Typed name' }])
        } finally { unsubscribe() }
    })
})
