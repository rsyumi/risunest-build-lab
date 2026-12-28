import { expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { get } from 'svelte/store'
import '../../src/ts/stores.svelte'
import { alertStore, CharEmotion, selectedCharID } from '../../src/ts/stores.svelte'
import { executePluginV3, getV3PluginInstance, loadV3Plugins, type RisuaiAPIV3 } from '../../src/ts/plugins/apiV3/v3.svelte'
import type { RisuPlugin } from '../../src/ts/plugins/plugins.svelte'
import { localforageInstance } from '../../src/ts/plugins/localforage.testSupport'
import { characterFormatUpdate } from '../../src/ts/characters'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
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

const thrown = 'Synthetic editprocess failure.'
const replyText = 'Synthetic editprocess oracle reply.'
const plugin: RisuPlugin = {
    name: 'synthetic-ollama-editprocess-oracle', version: '3.0', enabled: true, script: '',
    realArg: {}, arguments: {}, customLink: [], argMeta: {},
}
const handlers = {
    observe: () => undefined,
    edit: (input: unknown) => `${input} [edited]`,
    first: (input: unknown) => `${input} [first]`,
    second: (input: unknown) => `${input} [second]`,
    null: () => null,
    number: () => 42,
    // Feeds the character's `MARK` rule, whose replacement names a variable write.
    mark: (input: unknown) => `${input} MARK`,
    // CBS that the script pass parses after the chain and that native preparation declines.
    screen: (input: unknown) => `${input} {{screenwidth}}`,
    throw: () => { throw new Error(thrown) },
} satisfies Record<string, (input: unknown) => unknown>
type Case = { id: string; handlers: (keyof typeof handlers)[]; markScript?: boolean }
type Invocation = { handler: string; input: unknown; output?: unknown; thrown?: string }
const oracle = readOracleCases<Case>('provider', 'ollama-editprocess')
const base = JSON.parse(readFileSync('tests/fixtures/native-generation/ollama-text.json', 'utf8')) as {
    root: Record<string, unknown>; preset: Record<string, unknown>; character: Record<string, unknown>
    conversation: Record<string, unknown>; messages: { data: string }[]
}
const canonical = <T>(value: T): T => JSON.parse(JSON.stringify(value))

async function prepare(row: Case, origin: string) {
    id.value = 0
    const character = row.markScript ? { ...base.character,
        emotionImages: [['warm', 'warm.png'], ['seen', 'seen.png'], ['curious', 'curious.png']],
        customscript: [
            { type: 'editprocess', in: 'greeting', out: '@@emo warm', flag: 'g' },
            { type: 'editprocess', in: '(greeting|answer).*MARK', out: '@@emo seen', flag: 'g' },
            { type: 'editprocess', in: 'question.*MARK', out: '@@emo curious', flag: 'g' },
            { type: 'editprocess', in: 'MARK', out: '@@emo missing', flag: 'g' },
            { type: 'editprocess', in: 'MARK', out: '{{setvar::marked::1}}', flag: 'g' },
        ],
    } : base.character
    const database = normalizeDatabaseDefaults(structuredClone({
        ...base.root, ollamaURL: origin, botPresets: [base.preset],
        characters: [{ ...character, chats: [{ ...base.conversation, message: structuredClone(base.messages) }] }],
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
    await runtime.flushPendingDataLocally('synthetic-editprocess-prepare')
    const root = (await store.readRoot()).value
    const preset = (await store.readPreset('preset-a'))!.value
    const stored = (await store.readCharacter('character'))!.value
    const conversation = (await store.readConversation('character', 'conversation'))!.value
    return {
        runtime, store, originalCount: conversation.message.length,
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

it('captures real Ollama sends through the editprocess script handler chains', async () => {
    const server = await startOllamaFixture({ corsOrigin: location.origin })
    const revoke = allowTestLoopbackOrigin(server.origin)
    const clock = vi.spyOn(Date, 'now').mockReturnValue(Date.UTC(2026, 0, 1))
    const store = getPersistentDataStore()
    await store.open()
    installPluginPermissionStore(createLocalPluginPermissionStore(() => localforageInstance(new Map()) as unknown as LocalForage))
    const results = []
    try {
        for (const row of oracle.cases) {
            server.setReply({ content: replyText, body: undefined, headers: {} })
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
            for (const handler of registered) await api.addRisuScriptHandler('editprocess', handler as never)
            const previousRequests = server.requests.length
            alertStore.set({ type: 'none', msg: '' })
            resetScriptCache()
            CharEmotion.set({})
            const reservation = reserveGeneration()
            expect(reservation, row.id).not.toBeNull()
            let error: string | null = null
            let completed = false
            try { completed = await sendChat({ historyLimit: false }, reservation!) }
            catch (failure) { error = failure instanceof Error ? failure.message : String(failure) }
            finally {
                reservation!.release()
                for (const handler of registered) await api.removeRisuScriptHandler('editprocess', handler as never)
                await loadV3Plugins([])
            }
            await state.runtime.flushPendingDataLocally('synthetic-editprocess-result')
            const saved = (await state.store.readConversation('character', 'conversation'))!.value
            const requests = server.requests.slice(previousRequests)
            const reply = saved.message.length > state.originalCount ? saved.message.at(-1)!.data : null
            const alert = get(alertStore)
            const processEmotions = (get(CharEmotion).character ?? []).map(([name]) => name)
            expect(processEmotions, row.id).toEqual(row.markScript ? ['warm', 'seen', 'curious', 'seen', 'curious'] : [])
            expect(invocations.map(({ handler }) => handler).slice(0, row.handlers.length), row.id).toEqual(row.handlers)
            if (row.id === 'throw') expect(error).toBe(thrown)
            if (['no-handler', 'observe', 'edit', 'chain', 'null', 'rule', 'decline'].includes(row.id)) {
                expect(completed, `${row.id}: ${error ?? 'no error'}`).toBe(true)
                expect(reply, row.id).toBe(replyText)
            }
            results.push(canonical({
                ...(row.id === 'no-handler' || row.markScript ? { database: state.database } : {}),
                invocations, entries: row.handlers.length ? chains(invocations, row.handlers.length) : [],
                requests: requests.map(({ text }) => text), reply, error, completed,
                visibleError: alert.type === 'error' ? alert.msg : null,
                ...(row.markScript ? { scriptstate: saved.scriptstate ?? null, processEmotions } : {}),
            }))
        }
        expect(settleOracle(oracle, results, {
            generator: import.meta.url,
            tsSources: ['src/ts/process/index.svelte.ts', 'src/ts/process/scripts.ts', 'src/ts/plugins/plugins.svelte.ts',
                'src/ts/plugins/apiV3/v3.svelte.ts', 'src/ts/parser/parser.svelte.ts'],
        })).toMatch(/written|matched/)
    } finally {
        await loadV3Plugins([])
        installPluginPermissionStore(null)
        clock.mockRestore()
        revoke()
        await server.close()
    }
}, 180_000)
