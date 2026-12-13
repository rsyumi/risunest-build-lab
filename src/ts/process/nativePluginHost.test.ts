import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { get } from 'svelte/store'
import { alertStore, loadedStore } from '../stores.svelte'
import { language } from 'src/lang'
import { executePluginV3, getV3PluginInstance, loadV3Plugins, type RisuaiAPIV3 } from '../plugins/apiV3/v3.svelte'
import type { RisuPlugin } from '../plugins/plugins.svelte'
import { pluginStartupGate } from '../plugins/pluginStartupGate'
import { localforageInstance } from '../plugins/localforage.testSupport'
import { createLocalPluginPermissionStore, installPluginPermissionStore } from '../storage/nativePluginPermissions'
import { deferred } from '../storage/saveCoordinator.testSupport'
import type { NativeHostAnswerPart, NativeHostCall, NativeHostExchange } from '../storage/nativeGeneration'
import { handoffNativePluginHost, startNativeEmbeddingHost, startNativeInputHost, startNativePluginHost } from './nativePluginHost'

const boundary = vi.hoisted(() => ({ native: false, invoke: vi.fn() }))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() => ({
    runtime: boundary.native ? 'tauri' : 'web', os: 'windows',
})))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), invoke: boundary.invoke,
}))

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
}

let api: RisuaiAPIV3
let host: ReturnType<typeof startNativePluginHost> | undefined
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

function serve(respond: (args: ExchangeArgs) => NativeHostExchange | Promise<NativeHostExchange>) {
    boundary.invoke.mockImplementation(async (command: string, args: ExchangeArgs) => {
        if (command !== 'native_generation_host_exchange') throw new Error(`Unexpected native command: ${command}`)
        return respond(args)
    })
    return host = startNativePluginHost(ticket)
}

describe('native plugin host exchange', () => {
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
        const preparation = startNativeEmbeddingHost(ticket, { assertCurrent() {} })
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

    const provider = { state: 'call', id: '21', call: { kind: 'provider', name: 'synthetic', argument: {
        prompt_chat: [], mode: 'model', max_tokens: 20, bias: [], temperature: 1, frequency_penalty: 0,
        presence_penalty: 0, min_p: 0, top_k: 0, top_p: 1, repetition_penalty: 1,
    } } } satisfies NativeHostExchange
    const preview = { state: 'call', id: '22', call: { kind: 'script', mode: 'editoutput', text: 'First' } } satisfies NativeHostExchange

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
            if (!answer) return { ...provider, call: { ...provider.call, preparing: true } }
            answers.push(answer)
            return closed
        }).finished
        expect(streamEvents).toEqual(['cancel'])
        expect(answers.map(part => [part.chunk, JSON.parse(part.text)])).toEqual([
            [undefined, { ok: true, value: { kind: 'open' } }],
        ])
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
                    if (!answer) return holding === provider.id ? observation.promise : new Promise(() => {})
                    previewAnswer = { holding, id: answer.id, result: JSON.parse(answer.text) }
                    remaining = [...chunks]
                    receipt.resolve({ state: 'more' })
                    return { state: 'idle' }
                }
                if (!answer) return provider
                answers.push(answer)
                if (answer.index === 1) {
                    observation.resolve(preview)
                    return receipt.promise
                }
                return answer.chunk ? { state: 'more' } : closed
            }).finished
        }, 'editoutput')
        expect(remaining).toEqual([' second'])
        expect(previewAnswer).toEqual({ holding: provider.id, id: preview.id, result: { ok: true, value: 'First!' } })
        expect(answers.map(part => [part.index, part.chunk, JSON.parse(part.text).value])).toEqual([
            [0, true, { kind: 'open' }], [1, true, { kind: 'delta', value: 'First' }],
            [2, true, { kind: 'delta', value: ' second' }], [3, undefined, { kind: 'end' }],
        ])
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
                    if (serve) return answer ? { state: 'more' } : provider
                    if (holding !== preview.id) return observation.promise
                    await previewStarted.promise
                    return { state: 'cancelled', id: provider.id }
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
        ['an input', { kind: 'dialog', type: 'input', msg: 'Synthetic name?' }, { type: 'input', msg: 'Synthetic name?' },
            'Typed name', { ok: true, value: 'Typed name' }],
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

    it('queues overlapping Lua questions once and sends their answers under the original ids', async () => {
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
        })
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
