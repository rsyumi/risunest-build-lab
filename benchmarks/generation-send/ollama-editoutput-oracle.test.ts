import { expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { get } from 'svelte/store'
import '../../src/ts/stores.svelte'
import { alertStore, selectedCharID } from '../../src/ts/stores.svelte'
import { executePluginV3, getV3PluginInstance, loadV3Plugins, type RisuaiAPIV3 } from '../../src/ts/plugins/apiV3/v3.svelte'
import type { RisuPlugin } from '../../src/ts/plugins/plugins.svelte'
import { localforageInstance } from '../../src/ts/plugins/localforage.testSupport'
import { characterFormatUpdate } from '../../src/ts/characters'
import { sendChat } from '../../src/ts/process/index.svelte'
import { reserveGeneration } from '../../src/ts/process/generationState'
import { deriveEffectivePresetMirrors, normalizeDatabaseDefaults, setDatabase, getDatabase, type Database } from '../../src/ts/storage/database.svelte'
import { deriveEffectivePersonaMirrors } from '../../src/ts/storage/effectiveIdentityState'
import { createLocalPluginPermissionStore, installPluginPermissionStore } from '../../src/ts/storage/nativePluginPermissions'
import { getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { getPersistentDataRuntime } from '../../src/ts/storage/persistentDataRuntime.svelte'
import { projectCompleteScalableWorkingSet } from '../../src/ts/storage/workingSetCatalog'
import { startOllamaFixture } from '../../tests/native/ollamaFixture.mjs'
import { allowTestLoopbackOrigin } from '../../tests/support/testNetwork'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'

const id = vi.hoisted(() => ({ value: 0 }))
vi.mock('uuid', async original => ({
    ...await original<typeof import('uuid')>(),
    v4: () => `00000000-0000-4000-8000-${String(++id.value).padStart(12, '0')}`,
}))
vi.hoisted(() => vi.useFakeTimers({ toFake: ['queueMicrotask'] }))
vi.runAllTicks()
vi.useRealTimers()

const thrown = 'Synthetic editoutput failure.'
const replyText = '  Synthetic editoutput oracle reply.  '
const continuedBase = 'Synthetic continued base.'
const plugin: RisuPlugin = {
    name: 'synthetic-ollama-editoutput-oracle', version: '3.0', enabled: true, script: '',
    realArg: {}, arguments: {}, customLink: [], argMeta: {},
}
let stopSend = () => {}
const handlers = {
    observe: () => undefined,
    edit: (input: unknown) => `${input} [edited]`,
    first: (input: unknown) => `${input} [first]`,
    second: (input: unknown) => `${input} [second]`,
    null: () => null,
    number: () => 42,
    // Feeds the character's `MARK` output rule, which runs after the chain.
    mark: (input: unknown) => `${input} MARK`,
    throw: () => { throw new Error(thrown) },
    // A continue runs the chain on the reply alone, then on the continued message's data plus the reply.
    'throw-second': (input: unknown) => {
        if (String(input).startsWith(continuedBase)) throw new Error(thrown)
        return `${input} [first pass]`
    },
    // Stop arrives while the handler runs; TypeScript sees it when the handler returns.
    stop: (input: unknown) => {
        stopSend()
        return `${input} [late]`
    },
    // CBS that the script pass parses after the chain and that native output processing keeps unevaluated.
    screen: (input: unknown) => `${input} {{screenwidth}}`,
    // The streamed rows' second snapshot: Stop arrives while its chain runs, or the chain throws.
    'stop-second': (input: unknown) => {
        if (String(input).includes(' streamed')) stopSend()
        return `${input} [edited]`
    },
    'throw-second-snapshot': (input: unknown) => {
        if (String(input).includes(' streamed')) throw new Error(thrown)
        return `${input} [edited]`
    },
    'throw-last-snapshot': (input: unknown) => {
        if (String(input).includes(' reply.')) throw new Error(thrown)
        return `${input} [edited]`
    },
} satisfies Record<string, (input: unknown) => unknown>
const afterHandlers = {
    append: (input: unknown) => `${input} [after]`,
    number: () => 42,
} satisfies Record<string, (input: unknown) => unknown>
// `stream` holds the reply's chunks: the last one ends the stream unless `cut` ends the body without it, and each is
// released after the chain of the one before it ran, so the display mode `off` processes every snapshot.
type Case = { id: string; handlers: (keyof typeof handlers)[]; afterRequest?: keyof typeof afterHandlers
    continue?: boolean; outputRule?: boolean; stream?: string[]; cut?: boolean }
type Invocation = { handler: string; input: unknown; output?: unknown; thrown?: string }
const oracle = readOracleCases<Case>('provider', 'ollama-editoutput')
const base = JSON.parse(readFileSync('tests/fixtures/native-generation/ollama-text.json', 'utf8')) as {
    root: Record<string, unknown>; preset: Record<string, unknown>; character: Record<string, unknown>
    conversation: Record<string, unknown>; messages: Record<string, unknown>[]
}
const canonical = <T>(value: T): T => JSON.parse(JSON.stringify(value))

async function prepare(row: Case, origin: string) {
    id.value = 0
    const character = row.outputRule ? { ...base.character,
        customscript: [{ type: 'editoutput', in: 'MARK', out: 'RULE', flag: 'g' }],
    } : base.character
    const messages = structuredClone(base.messages)
    if (row.continue) messages.push({ ...structuredClone(base.messages[1]), chatId: 'message-d', data: continuedBase })
    const streaming = row.stream ? { useStreaming: true, streamingDisplayOptimizationMode: 'off' } : {}
    const database = normalizeDatabaseDefaults(structuredClone({
        ...base.root, ...streaming, ollamaURL: origin, botPresets: [{ ...base.preset, ...(row.stream && { useStreaming: true }) }],
        characters: [{ ...character, chats: [{ ...base.conversation, message: messages }] }],
    }) as unknown as Database)
    characterFormatUpdate(database.characters[0])
    deriveEffectivePresetMirrors(database)
    deriveEffectivePersonaMirrors(database)
    const store = getPersistentDataStore()
    const { revision } = await store.replaceFromDatabase(database)
    const reloaded = await store.materializeDatabase()
    setDatabase(projectCompleteScalableWorkingSet(reloaded, 'character', revision, new Set(['character'])))
    selectedCharID.set(0)
    const runtime = getPersistentDataRuntime()
    await runtime.initializeActiveWorkingSet(getDatabase())
    await runtime.flushPendingDataLocally('synthetic-editoutput-prepare')
    const root = (await store.readRoot()).value
    const preset = (await store.readPreset('preset-a'))!.value
    const stored = (await store.readCharacter('character'))!.value
    const conversation = (await store.readConversation('character', 'conversation'))!.value
    return {
        runtime, store, original: conversation.message.map(message => message.data),
        database: {
            ...root, ollamaURL: 'http://synthetic-ollama.invalid',
            botPresets: [preset], characters: [{ ...stored, chats: [conversation] }],
        },
    }
}

// Each call site runs the whole chain on one text: `text` is what the first handler received, `result` what the chain
// left, and `thrown` the message of a handler that threw.
function chains(invocations: Invocation[], length: number) {
    const entries: { text: unknown; result?: unknown; thrown?: string }[] = []
    for (let start = 0; start < invocations.length; start += length) {
        const chain = invocations.slice(start, start + length)
        let data = chain[0].input
        const failure = chain.find(invocation => invocation.thrown !== undefined)
        if (failure) { entries.push({ text: chain[0].input, thrown: failure.thrown }); continue }
        for (const invocation of chain) if (invocation.output !== null) data = invocation.output
        entries.push({ text: chain[0].input, result: data })
    }
    return entries
}

it('captures real Ollama sends through the editoutput script handler chains', async () => {
    const server = await startOllamaFixture({ corsOrigin: location.origin })
    const revoke = allowTestLoopbackOrigin(server.origin)
    const clock = vi.spyOn(Date, 'now').mockReturnValue(Date.UTC(2026, 0, 1))
    const store = getPersistentDataStore()
    await store.open()
    const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(plugin.script))
    const hash = Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, '0')).join('')
    const permissions = createLocalPluginPermissionStore(() => localforageInstance(new Map()) as unknown as LocalForage)
    await permissions.grant(hash, 'replacer')
    await permissions.recordGrant(plugin.name, 'replacer', Date.now())
    installPluginPermissionStore(permissions)
    const results = []
    try {
        for (const row of oracle.cases) {
            server.setReply({ content: replyText, body: undefined, headers: {} })
            if (row.stream) server.setStream(row.stream.map((content, index) => ({ hold: true,
                lines: [{ message: { role: 'assistant', content }, done: !row.cut && index === row.stream!.length - 1 }] })))
            const state = await prepare(row, server.origin)
            await executePluginV3(plugin)
            const { host } = getV3PluginInstance(plugin.name)!
            const api = Reflect.get(host, 'apiFactory') as RisuaiAPIV3
            const invocations: Invocation[] = []
            // Script handlers stay registered when their plugin unloads, so each row removes its own.
            const registered = row.handlers.map(name => (input: unknown) => {
                try {
                    const output = handlers[name](input)
                    invocations.push({ handler: name, input, output: output ?? null })
                    return output
                } catch (error) {
                    invocations.push({ handler: name, input, thrown: (error as Error).message })
                    throw error
                }
            })
            for (const handler of registered) await api.addRisuScriptHandler('editoutput', handler as never)
            const after: { input: unknown; output: unknown }[] = []
            if (row.afterRequest) {
                const replace = afterHandlers[row.afterRequest]
                await api.addRisuReplacer('afterRequest', (input: unknown) => {
                    const output = replace(input)
                    after.push({ input, output })
                    return output as never
                })
            }
            const previousRequests = server.requests.length
            alertStore.set({ type: 'none', msg: '' })
            const controller = new AbortController()
            stopSend = () => controller.abort()
            const reservation = reserveGeneration()
            expect(reservation, row.id).not.toBeNull()
            let error: string | null = null
            let completed = false
            let settled = false
            try {
                const sending = sendChat({ historyLimit: false, continue: row.continue === true, signal: controller.signal }, reservation!)
                    .finally(() => { settled = true })
                for (const index of row.stream?.keys() ?? []) {
                    await vi.waitFor(() => {
                        if (settled) return
                        expect(server.heldStreamSteps, row.id).toEqual([index])
                        expect(invocations, row.id).toHaveLength(index * row.handlers.length)
                    }, { timeout: 10_000 })
                    if (settled) break
                    server.releaseStep(index)
                }
                completed = await sending
            }
            catch (failure) { error = failure instanceof Error ? failure.message : String(failure) }
            finally {
                reservation!.release()
                for (const handler of registered) await api.removeRisuScriptHandler('editoutput', handler as never)
                await loadV3Plugins([])
            }
            await state.runtime.flushPendingDataLocally('synthetic-editoutput-result')
            const saved = (await state.store.readConversation('character', 'conversation'))!.value
            const requests = server.requests.slice(previousRequests)
            const data = saved.message.map(message => message.data)
            const alert = get(alertStore)
            // A reply that is not text fails `processOutput` before any handler runs.
            expect(invocations.map(({ handler }) => handler).slice(0, row.handlers.length), row.id)
                .toEqual(row.id === 'after-non-text' ? [] : row.handlers)
            expect(data.slice(0, state.original.length - Number(row.continue === true)), row.id)
                .toEqual(state.original.slice(0, state.original.length - Number(row.continue === true)))
            if (['no-handler', 'observe', 'edit', 'chain', 'null', 'order', 'continue', 'deferred-cbs', 'stream'].includes(row.id)) {
                expect(completed, `${row.id}: ${error ?? 'no error'}`).toBe(true)
            }
            if (['throw', 'continue-throw', 'stream-throw', 'stream-throw-last'].includes(row.id)) expect(error, row.id).toBe(thrown)
            results.push(canonical({
                ...(row.id === 'no-handler' || row.continue || row.outputRule || row.stream ? { database: state.database } : {}),
                invocations, entries: row.handlers.length ? chains(invocations, row.handlers.length) : [],
                after: after.map(call => ({ input: call.input, output: call.output })),
                requests: requests.map(({ text }) => text),
                // The rows from the first one the send can write: the new reply, or the continued message.
                written: data.slice(state.original.length - Number(row.continue === true)),
                error, completed, visibleError: alert.type === 'error' ? alert.msg : null,
            }))
        }
        expect(settleOracle(oracle, results, {
            generator: import.meta.url,
            tsSources: ['src/ts/process/index.svelte.ts', 'src/ts/process/scripts.ts', 'src/ts/process/generationResponseApplication.ts',
                'src/ts/plugins/plugins.svelte.ts', 'src/ts/plugins/apiV3/v3.svelte.ts', 'src/ts/process/request/request.ts'],
        })).toMatch(/written|matched/)
    } finally {
        stopSend = () => {}
        await loadV3Plugins([])
        installPluginPermissionStore(null)
        clock.mockRestore()
        revoke()
        await server.close()
    }
}, 180_000)
