import { expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { get } from 'svelte/store'
import '../../src/ts/stores.svelte'
import { alertStore, selectedCharID } from '../../src/ts/stores.svelte'
import { alertError } from '../../src/ts/alert'
import { executePluginV3, getV3PluginInstance, loadV3Plugins, type RisuaiAPIV3 } from '../../src/ts/plugins/apiV3/v3.svelte'
import type { RisuPlugin } from '../../src/ts/plugins/plugins.svelte'
import type { ChatOutputListenerArg } from '../../src/ts/plugins/pluginChatOutputListeners'
import { localforageInstance } from '../../src/ts/plugins/localforage.testSupport'
import { characterFormatUpdate } from '../../src/ts/characters'
import { risuEscape } from '../../src/ts/parser/parser.svelte'
import { sendChat, type OpenAIChat } from '../../src/ts/process/index.svelte'
import { reserveGeneration } from '../../src/ts/process/generationState'
import type { triggerEffect } from '../../src/ts/process/triggers'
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

const thrown = 'Synthetic beforeRequest failure.'
const afterThrown = 'Synthetic afterRequest failure.'
const replyText = 'Synthetic plugin oracle reply.'
const plugin: RisuPlugin = {
    name: 'synthetic-ollama-plugin-oracle', version: '3.0', enabled: true, script: '',
    realArg: {}, arguments: {}, customLink: [], argMeta: {},
}
type Prompt = OpenAIChat[]
type Value = Prompt | null | undefined
const required = (input: Value): Prompt => {
    if (!input?.length) throw new Error('Expected a synthetic prompt')
    return input
}
const suffix = (input: Value, text: string): Prompt => required(input).map((row, index, rows) =>
    index === rows.length - 1 ? { ...row, content: row.content + text } : row)
const multimodals = [{ type: 'image', base64: 'data:image/png;base64,AA==', width: 1, height: 1 }] satisfies OpenAIChat['multimodals']
const handlers = {
    edit: (input: Value) => suffix(input, ' [edited]'),
    first: (input: Value) => suffix(input, ' [first]'),
    second: (input: Value) => suffix(input, ' [second]'),
    append: (input: Value) => [...required(input), { role: 'assistant', content: 'Synthetic added answer.' }] satisfies Prompt,
    remove: (input: Value) => required(input).slice(1),
    identity: (input: Value) => input,
    fields: (input: Value) => [...required(input).slice(0, -1), {
        ...required(input).at(-1)!, name: 'Synthetic name', memo: 'synthetic-memo', multimodals,
    }],
    'observe-fields': (input: Value) => {
        const last = required(input).at(-1)!
        expect(last).toMatchObject({ name: 'Synthetic name', memo: 'synthetic-memo', multimodals })
        return suffix(input, ' [fields observed]')
    },
    undefined: () => undefined,
    null: () => null,
    recover: (input: Value) => {
        expect(input == null).toBe(true)
        return [{ role: 'user', content: input === null ? 'Recovered from null.' : 'Recovered from undefined.' }] satisfies Prompt
    },
    throw: () => { throw new Error(thrown) },
} satisfies Record<string, (input: Value) => Value>
const afterHandlers = {
    banOnce: (_input: unknown, attempt: number) => attempt === 1 ? '한' : 'Accepted.',
    edit: (input: unknown) => `${input} [after]`,
    first: (input: unknown) => `${input} [first]`,
    second: (input: unknown) => `${input} [second]`,
    number: () => 42,
    null: () => null,
    undefined: () => undefined,
    recover: (input: unknown) => {
        expect(input).toBeNull()
        return 'Synthetic reply recovered by afterRequest.'
    },
    throw: () => { throw new Error(afterThrown) },
} satisfies Record<string, (input: unknown, attempt: number) => unknown>
type Case = { id: string; hooks: (keyof typeof handlers)[]; escape?: boolean; banCharacterset?: string[]; requestRetrys?: number;
    afterHooks?: (keyof typeof afterHandlers)[]; streaming?: boolean; outputScript?: boolean; requestEffects?: triggerEffect[] }
const oracle = readOracleCases<Case>('provider', 'ollama-plugin')
const base = JSON.parse(readFileSync('tests/fixtures/native-generation/ollama-text.json', 'utf8')) as {
    root: Record<string, unknown>; preset: Record<string, unknown>; character: Record<string, unknown>
    conversation: Record<string, unknown>; messages: { data: string }[]
}
const canonical = <T>(value: T): T => JSON.parse(JSON.stringify(value))

async function prepare(row: Case, origin: string) {
    id.value = 0
    const messages = structuredClone(base.messages)
    if (row.escape) messages.at(-1)!.data = risuEscape('Synthetic {escaped} (input).')
    const characterSeed = row.outputScript ? { ...base.character,
        customscript: [{ type: 'editoutput', in: 'Synthetic', out: 'Processed' }],
    } : base.character
    const database = normalizeDatabaseDefaults(structuredClone({
        ...base.root, ollamaURL: origin, ...(row.streaming ? { useStreaming: true } : {}),
        ...(row.banCharacterset ? { banCharacterset: row.banCharacterset, requestRetrys: row.requestRetrys } : {}),
        botPresets: [base.preset],
        characters: [{ ...characterSeed,
            ...(row.requestEffects ? { triggerscript: [{ type: 'request', comment: '', conditions: [], effect: row.requestEffects }] } : {}),
            chats: [{ ...base.conversation, message: messages }] }],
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
    await runtime.flushPendingDataLocally('synthetic-plugin-prepare')
    const root = (await store.readRoot()).value
    const preset = (await store.readPreset('preset-a'))!.value
    const character = (await store.readCharacter('character'))!.value
    const conversation = (await store.readConversation('character', 'conversation'))!.value
    return {
        runtime, store, originalCount: conversation.message.length,
        database: {
            ...root, ollamaURL: 'http://synthetic-ollama.invalid',
            botPresets: [preset], characters: [{ ...character, chats: [conversation] }],
        },
    }
}

it('captures real Ollama sends through the v3 request replacer chains', async () => {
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
            server.setReply(row.streaming ? {
                headers: { 'content-type': 'application/x-ndjson' },
                body: [
                    { model: 'synthetic-model', done: false, message: { role: 'assistant', content: 'Synthetic ' } },
                    { model: 'synthetic-model', done: true, message: { role: 'assistant', content: 'plugin oracle reply.' } },
                ].map(frame => JSON.stringify(frame)).join('\n') + '\n',
            } : { content: replyText, body: undefined, headers: {} })
            const state = await prepare(row, server.origin)
            await executePluginV3(plugin)
            const { host } = getV3PluginInstance(plugin.name)!
            const api = Reflect.get(host, 'apiFactory') as RisuaiAPIV3
            const seen: { hook: string; input: 'prompt' | 'undefined' | 'null' }[] = []
            const events: ChatOutputListenerArg[] = []
            let prompt: Prompt | null = null
            let mode: string | null = null
            let answer: { ok: true; value: Value } | { ok: false; message: string } | null = null
            const afterSeen: { hook: string; input: unknown; inputType: string }[] = []
            let afterPrompt: string | null = null
            let afterMode: string | null = null
            let afterAnswer: { ok: true; value: unknown } | { ok: false; message: string } | null = null
            const afterAttempts: { afterMode: string; afterPrompt: unknown; afterAnswer: typeof afterAnswer }[] = []
            if (row.hooks.length > 0 || row.afterHooks?.length) {
                await api.addRisuChatListener('output', (event: ChatOutputListenerArg) => { events.push(event) }, { history: 'current' })
            }
            for (const hook of row.hooks) {
                await api.addRisuReplacer('beforeRequest', (input: Value, callbackMode: string) => {
                    if (seen.length === 0) {
                        prompt = canonical(required(input))
                        mode = callbackMode
                    } else if (row.banCharacterset) expect(canonical(required(input)), 'every attempt gets the original prompt').toEqual(prompt)
                    expect(callbackMode).toBe('model')
                    seen.push({ hook, input: input === undefined ? 'undefined' : input === null ? 'null' : 'prompt' })
                    try {
                        const output = handlers[hook](input)
                        answer = { ok: true, value: output ?? null }
                        return output
                    } catch (error) {
                        answer = { ok: false, message: (error as Error).message }
                        throw error
                    }
                })
            }
            for (const hook of row.afterHooks ?? []) {
                await api.addRisuReplacer('afterRequest', (input: unknown, callbackMode: string) => {
                    if (afterSeen.length === 0) {
                        expect(typeof input).toBe('string')
                        afterPrompt = input as string
                        afterMode = callbackMode
                    }
                    expect(callbackMode).toBe('model')
                    afterSeen.push({ hook, input: input ?? null, inputType: typeof input })
                    try {
                        const output = afterHandlers[hook](input, afterSeen.length)
                        afterAnswer = { ok: true, value: output ?? null }
                        if (row.banCharacterset) afterAttempts.push({ afterMode: callbackMode, afterPrompt: input, afterAnswer })
                        return output
                    } catch (error) {
                        afterAnswer = { ok: false, message: (error as Error).message }
                        throw error
                    }
                })
            }
            const previousRequests = server.requests.length
            if (row.afterHooks) alertStore.set({ type: 'none', msg: '' })
            const reservation = reserveGeneration()
            expect(reservation, row.id).not.toBeNull()
            let error: string | null = null
            let completed = false
            try { completed = await sendChat({ historyLimit: false }, reservation!) }
            catch (failure) {
                error = failure instanceof Error ? failure.message : String(failure)
                if (row.afterHooks) alertError(failure instanceof Error ? failure : error)
            }
            finally {
                reservation!.release()
                await loadV3Plugins([])
            }
            await state.runtime.flushPendingDataLocally('synthetic-plugin-result')
            const saved = (await state.store.readConversation('character', 'conversation'))!.value
            const requests = server.requests.slice(previousRequests)
            if (row.afterHooks) {
                const reply = saved.message.length > state.originalCount ? saved.message.at(-1)!.data : null
                const failed = ['after-invalid', 'after-null', 'after-undefined', 'after-throw'].includes(row.id)
                const attempts = row.banCharacterset ? 2 : 1
                expect(seen.map(({ hook }) => hook), row.id).toEqual(Array(attempts).fill(row.hooks).flat())
                expect(afterSeen.map(({ hook }) => hook), row.id).toEqual(row.streaming ? [] : Array(attempts).fill(row.afterHooks).flat())
                expect(requests.map(({ method, url }) => [method, url]), row.id).toEqual(Array(attempts).fill(['POST', '/api/chat']))
                if (row.banCharacterset) {
                    expect(state.database).toMatchObject({ requestRetrys: 1, banCharacterset: row.banCharacterset })
                    expect(reply, row.id).toBe('Accepted.')
                }
                expect(requests[0].json.stream).toBe(row.streaming ?? false)
                expect(completed, row.id).toBe(!failed)
                expect(saved.message.length, row.id).toBe(state.originalCount + Number(row.id !== 'after-throw'))
                expect(events, row.id).toHaveLength(failed ? 0 : 1)
                if (events.length) expect(events[0].chat.message[events[0].messageIndex]).toMatchObject({ data: reply, chatId: saved.message.at(-1)!.chatId })
                const alert = get(alertStore)
                const visibleError = alert.type === 'error' ? alert.msg : null
                if (failed) expect(visibleError, row.id).toEqual(expect.any(String))
                else expect(visibleError, row.id).toBeNull()
                if (row.id === 'after-throw') expect(visibleError).toBe(afterThrown)
                results.push(canonical({
                    ...(row.outputScript || row.streaming || row.banCharacterset ? { database: state.database } : {}),
                    ...(row.banCharacterset ? { afterAttempts } : {}),
                    prompt, mode, answer, seen, requests: requests.map(({ text }) => text), reply, error,
                    afterPrompt, afterMode, afterAnswer, afterSeen, completed, outputListeners: events.length,
                    visibleError,
                }))
                continue
            }
            const success = !['undefined', 'null', 'throw'].includes(row.id)
            expect(completed, `${row.id}: ${error ?? "no error"}`).toBe(success)
            expect(seen.map(({ hook }) => hook), row.id).toEqual(row.hooks)
            expect(requests.map(({ method, url }) => [method, url]), row.id).toEqual(success ? [['POST', '/api/chat']] : [])
            expect(saved.message.length, row.id).toBe(state.originalCount + Number(success))
            const reply = success ? saved.message.at(-1)!.data : null
            if (success) {
                expect(reply).toBe(replyText)
                expect(error).toBeNull()
            } else if (row.id === 'throw') expect(error).toBe(thrown)
            else expect(error).toEqual(expect.any(String))
            if (row.requestEffects) {
                const body = requests[0].json
                expect(body.stream, row.id).toBe(row.streaming ?? false)
                expect(saved.scriptstate, row.id).toEqual(base.conversation.scriptstate)
                if (row.id === 'request-fields') {
                    expect(body.messages[0]).toEqual({ role: 'user', content: 'Synthetic author note. [fields observed]' })
                } else if (row.id === 'request-stream') {
                    expect(body.messages[0]).toEqual({ role: 'system', content: 'Streamed system.' })
                } else {
                    expect(body.messages[0], row.id).toEqual({ role: 'system', content: 'Synthetic main.' })
                    if (row.hooks.length) expect(body.messages.at(-1).content).toBe('Synthetic author note. [edited]')
                }
            }
            expect(events).toHaveLength(success && row.hooks.length > 0 ? 1 : 0)
            if (events.length) expect(events[0].chat.message[events[0].messageIndex]).toMatchObject({ data: reply, chatId: saved.message.at(-1)!.chatId })
            results.push(canonical({
                ...(row.id === 'no-plugin' || row.escape || row.requestEffects ? { database: state.database } : {}),
                prompt, mode, answer, seen, requests: requests.map(({ text }) => text), reply, error,
            }))
        }
        expect(settleOracle(oracle, results, {
            generator: import.meta.url,
            tsSources: ['src/ts/process/index.svelte.ts', 'src/ts/process/request/request.ts', 'src/ts/plugins/apiV3/v3.svelte.ts',
                'src/ts/plugins/plugins.svelte.ts', 'src/ts/parser/parser.svelte.ts', 'src/ts/plugins/pluginChatOutputListeners.ts',
                'src/ts/process/generationResponseApplication.ts', 'src/ts/process/triggers.ts', 'src/ts/alert.ts'],
        })).toMatch(/written|matched/)
    } finally {
        await loadV3Plugins([])
        installPluginPermissionStore(null)
        clock.mockRestore()
        revoke()
        await server.close()
    }
}, 180_000)
