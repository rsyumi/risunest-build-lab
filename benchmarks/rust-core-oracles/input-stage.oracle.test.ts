import { afterEach, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { setImmediate as immediate } from 'node:timers/promises'
import { luaAssetResponse } from '../generation-send/happyDomLuaRuntime'
import { readOracleCases, settleOracle } from './oracleFile'

vi.mock('../../src/ts/process/luaRuntime', async (original) =>
    (await import('../generation-send/happyDomLuaRuntime')).luaRuntimeWithNodeLoader(original))

// Module-level effects read the database, so their roots start once the first synthetic database is set.
const startup = vi.hoisted(() => ({ roots: [] as (() => void)[], ready: false, dispose: [] as (() => void)[] }))
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (fn: () => void) => {
        if (startup.ready) return actual.effect_root(fn)
        let dispose: (() => void) | undefined
        startup.roots.push(() => { dispose = actual.effect_root(fn); startup.dispose.push(dispose) })
        return () => dispose?.()
    } }
})
// Record IDs come from the random source; a counter keeps the stored records of the expected file stable.
const ids = vi.hoisted(() => ({ next: 0 }))
vi.mock('uuid', async (original) => {
    const actual = await original<typeof import('uuid')>()
    return { ...actual, v4: () => `00000000-0000-4000-8000-${String(++ids.next).padStart(12, '0')}` }
})

import { get } from 'svelte/store'
import { v4 } from 'uuid'
import { deriveEffectivePresetMirrors, getDatabase, normalizeDatabaseDefaults, setDatabase, type Database, type Message } from '../../src/ts/storage/database.svelte'
import { deriveEffectivePersonaMirrors } from '../../src/ts/storage/effectiveIdentityState'
import { alertStore } from '../../src/ts/alertQueue'
import { CharEmotion, selectedCharID } from '../../src/ts/stores.svelte'
import { characterFormatUpdate } from '../../src/ts/characters'
import { getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import {
    acquireCompleteConversation, assertPersistentMutationAllowed, captureSelectedConversationTarget,
    commitPersistentUnitIntent, flushPendingDataLocally, getActiveConversationSession, getPersistentDataRuntime,
    getPersistentNavigationGeneration, getPersistentRevision, getPersistentStorageAuthorityEpoch,
    invalidateActiveConversationSession, refreshSelectedConversationAfterReplacement,
} from '../../src/ts/storage/persistentDataRuntime.svelte'
import { projectCompleteScalableWorkingSet } from '../../src/ts/storage/workingSetCatalog'
import { getDeviceSettings, updateDeviceSettings, updateStartupExclusions } from '../../src/ts/storage/deviceSettings'
import type { RecoveryExclusion } from '../../src/ts/storage/startupExclusions'
import { openSelectedHistoryWindow } from '../../src/ts/process/index.svelte'
import { createPromptScriptOperationScope, processScript } from '../../src/ts/process/scripts'
import { runTrigger } from '../../src/ts/process/triggers'
import { captureConversationMutationTarget, isConversationMutationTargetCurrent } from '../../src/ts/conversationMutations'
import { appendDefaultChatInput } from '../../src/lib/ChatScreens/defaultChatInput'
import { createSelectedConversationOperations } from '../../src/ts/selectedConversationOperations'
import { createProductionPluginDatabaseAccess } from '../../src/ts/plugins/pluginDatabaseAccess'
import { pluginStorageStore, pluginV2 } from '../../src/ts/plugins/plugins.svelte'

type RecordValue = Record<string, unknown>
type Handler = { name: string; replaceA?: string; readDescription?: boolean; append?: string; throws?: string; result?: 'null' | 'undefined' }
type Base = { root: RecordValue; preset: RecordValue; character: RecordValue; conversation: RecordValue; messages: Message[] }
type Case = {
    id: string
    text: string
    root?: RecordValue; preset?: RecordValue; character?: RecordValue; conversation?: RecordValue; messages?: Message[]
    startupExclusions?: RecoveryExclusion[]
    // The history window of a send with the loading limit on; without it the stage reads the complete conversation.
    window?: { multiplier: number }
    decline?: string
    // `editinput` plugin handlers registered before the submit, and once the stage has started.
    plugins?: Handler[]
    latePlugins?: Handler[]
}

// The case file comes from input-stage.cases.mjs.
const set = readOracleCases<Case>('input', 'stage')
const base = (JSON.parse(readFileSync(set.casesPath, 'utf8')) as { base: Base }).base
const now = 1_765_000_000_123

function databaseFor(entry: Case): Database {
    const conversation = { ...base.conversation, ...entry.conversation, message: entry.messages ?? base.messages }
    const character = { ...base.character, ...entry.character, chats: [conversation] }
    return structuredClone({ ...base.root, ...entry.root, botPresets: [{ ...base.preset, ...entry.preset }], characters: [character] }) as unknown as Database
}

function prepared(database: Database) {
    const result = normalizeDatabaseDefaults(database)
    characterFormatUpdate(result.characters[0])
    // characterFormatUpdate stamps these from the clock.
    result.characters[0].creation_date = 1767225600000
    result.characters[0].lastInteraction = 1767225600000
    deriveEffectivePresetMirrors(result)
    deriveEffectivePersonaMirrors(result)
    return result
}

async function activate(database: Database, label: string) {
    const store = getPersistentDataStore()
    await store.open()
    const { revision } = await store.replaceFromDatabase(database)
    setDatabase(projectCompleteScalableWorkingSet(database, 'character', revision, new Set(['character'])))
    selectedCharID.set(0)
    startup.ready = true
    for (const start of startup.roots.splice(0)) start()
    const runtime = getPersistentDataRuntime()
    await runtime.initializeActiveWorkingSet(getDatabase())
    await runtime.flushPendingDataLocally(label)
    await immediate()
    return { store, runtime }
}

// The native command reads only stored records, so TS runs after loading them back.
async function nativeView() {
    const store = getPersistentDataStore()
    return {
        root: (await store.readRoot()).value,
        preset: (await store.readPreset('preset-a'))!.value,
        character: (await store.readCharacter('character'))!.value,
        conversation: (await store.readConversation('character', 'conversation'))!.value,
    }
}

const selectedConversation = () => {
    const character = getDatabase().characters[get(selectedCharID)]
    const conversation = character?.chats[character.chatPage]
    return character && conversation ? { character, conversation } : null
}

async function handlerRead(owner: string, replaceA?: string) {
    const storage = pluginStorageStore.forOwner(owner)
    const access = createProductionPluginDatabaseAccess({
        owner, getPersistentRevision, commitPersistentUnitIntent, flushPendingData: flushPendingDataLocally,
        assertPersistentMutationAllowed, getStorageAuthorityEpoch: getPersistentStorageAuthorityEpoch,
        getCompatibilityDatabase: getDatabase, getSelectedCharacterId: () => selectedConversation()?.character.chaId ?? null,
        getLiveRuntime: getPersistentDataRuntime, captureSelectedConversationTarget, acquireCompleteConversation,
        refreshSelectedConversationAfterReplacement, invalidateActiveConversationSession,
        reportIdentityReplacementRejected: () => { throw new Error('Plugin chat identity changed') },
        getNavigationGeneration: getPersistentNavigationGeneration, storageObservation: storage.observation,
        readPluginStorageSnapshot: () => storage.snapshot(), snapshot: json,
    })
    const context = { pluginName: owner, signal: new AbortController().signal }
    try {
        if (replaceA === undefined) {
            const character = (await access.getCharacterFromIndex(0, context))!
            return { desc: character.desc }
        }
        const chat = (await access.getChatFromIndex(0, 0, context))!
        const read = { value: chat.scriptstate?.$a, last: chat.message.at(-1)?.data }
        chat.scriptstate = { ...chat.scriptstate, $a: replaceA }
        await access.setChatToIndex(0, 0, chat, context)
        return read
    } finally {
        access.closeReadBaselines()
    }
}

type PluginTrace = { handlerRead?: RecordValue; input?: string }

function handler(spec: Handler, calls: string[], trace: PluginTrace) {
    return async (text: string) => {
        if (!calls.length) trace.input = text
        calls.push(spec.name)
        if (spec.replaceA !== undefined || spec.readDescription) trace.handlerRead = await handlerRead(spec.name, spec.replaceA)
        if (spec.throws !== undefined) throw new Error(spec.throws)
        if (spec.append !== undefined) return text + spec.append
        return spec.result === 'null' ? null : undefined
    }
}

// What `sendMainComplete` does for a nonblank input over the complete conversation the chat screen acquires: the input
// trigger, `processScript` in `editinput` mode, then the append. `started` runs once the stage has started.
async function completeStage(runtime: ReturnType<typeof getPersistentDataRuntime>, text: string, started = () => {}) {
    const operations = createSelectedConversationOperations({
        captureSelectedConversationTarget: () => runtime.captureSelectedConversationTarget(),
        acquireCompleteConversation: (reason, target) => runtime.acquireCompleteConversation(reason, target),
        captureWindowedMessageMutation: (target, index, evidence) => runtime.captureWindowedMessageMutation(target, index, evidence),
        getCurrentSession: () => runtime.getActiveConversationSession(),
        getCurrentViewportSource: () => runtime.getActiveConversationViewportSource(),
        acquirePersistentRevision: (revision) => runtime.store.acquireRevision(revision),
        captureCurrent: selectedConversation,
    })
    return operations.withCompleteSelectedConversation('send-message', async (context) => {
        const require = () => {
            const authority = context.requireCurrent()
            return captureConversationMutationTarget(authority.character, authority.conversation, authority.session)
        }
        const target = require()
        return appendDefaultChatInput({
            target,
            recaptureTarget: require,
            runInputTrigger: (onConversationCommit) => {
                started()
                return runTrigger(target.character as never, 'input', { chat: target.conversation, onConversationCommit })
            },
            processInput: (onConversationCommit) => processScript(target.character as never, text, 'editinput', {}, { onConversationCommit }),
            isTargetCurrent: (current) => {
                context.requireCurrent()
                const selected = selectedConversation()
                return isConversationMutationTargetCurrent(current, selected?.character, selected?.conversation, getActiveConversationSession())
            },
            createMessage: (data) => ({ role: 'user', data, time: Date.now(), name: null }),
        })
    })
}

// What `sendMainWindowed` does for a nonblank input over the window it opens. Returns the window's absolute start.
async function windowedStage(text: string, total: number) {
    const character = getDatabase().characters[0]
    const window = await openSelectedHistoryWindow({ register: true })
    expect(window).not.toBeNull()
    try {
        await runTrigger(character, 'input', { chat: window!.chat, historyWindow: window!.controller })
        const scope = createPromptScriptOperationScope(character, { historyWindow: { chat: window!.chat, conversationId: 'conversation' } })
        let processed: string
        try {
            processed = await processScript(character, text, 'editinput', {}, { promptOperationScope: scope })
            scope.finish()
        } finally {
            scope.release()
        }
        const start = total - window!.chat.message.length
        const message: Message = { role: 'user', data: processed, time: Date.now(), name: null, chatId: v4() }
        expect(window!.controller.applyRange(window!.chat.message.length, 0, [message], 'append')).toBe(true)
        return start
    } finally {
        window!.release()
    }
}

// A stored row with its message ID as the case gave it, as `new` when the stage gave it one, or absent.
function storedRow(row: Message, given: Set<unknown>) {
    const { chatId, ...rest } = row as Message & { chatId?: string }
    return { ...rest, ...(chatId === undefined ? {} : { chatId: given.has(chatId) ? chatId : { new: true } }) }
}

// Every case stores a full root of mostly identical defaults; later cases keep only their differences from the
// first case's root, and the replay applies them in place.
function compactRoots(results: { database: { root?: RecordValue; rootChanges?: unknown } }[]) {
    const first = results[0]?.database.root
    if (!first) return results
    for (const result of results.slice(1)) {
        const root = result.database.root!
        const changed = Object.fromEntries(Object.entries(root).filter(([key, value]) =>
            !Object.hasOwn(first, key) || JSON.stringify(value) !== JSON.stringify(first[key])))
        const removed = Object.keys(first).filter(key => !Object.hasOwn(root, key))
        delete result.database.root
        result.database.rootChanges = { set: changed, removed }
    }
    return results
}

const json = <T>(value: T): T => JSON.parse(JSON.stringify(value)) as T

afterEach(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

function serveLuaAssets() {
    const fetch = globalThis.fetch
    // Wasmoon tries streaming compilation of the installed module before its filesystem fallback.
    const wasm = createRequire(import.meta.url).resolve('wasmoon/dist/glue.wasm')
    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        if (input === wasm && init?.credentials === 'same-origin' && !init.method) {
            return new Response(new Uint8Array(readFileSync(wasm)), { headers: { 'Content-Type': 'application/wasm' } })
        }
        return luaAssetResponse(input) ?? fetch(input, init)
    })
}

it('records what the TypeScript input stage stores for each synthetic submit', async () => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    serveLuaAssets()
    const errors: string[] = []
    vi.spyOn(console, 'error').mockImplementation((error: unknown) => {
        const message = error instanceof Error ? error.message : String(error)
        // The Lua runtime adds engine-specific source locations around the script's own error.
        errors.push(message.match(/(?:input|edit) boom/)?.[0] ?? message)
    })
    const notices: [string, string][] = []
    vi.spyOn(alertStore, 'set').mockImplementation(alert => {
        if (alert.type !== 'error') return
        const end = alert.msg.indexOf('\n')
        notices.push([alert.msg.slice(0, end), alert.msg.slice(end + 1)])
    })
    const results: { database: { root?: RecordValue }; [field: string]: unknown }[] = []
    for (const entry of set.cases) {
        await activate(prepared(databaseFor(entry)), `input-stage-${entry.id}`)
        const view = await nativeView()
        const { store, runtime } = await activate(await getPersistentDataStore().materializeDatabase(), `input-stage-${entry.id}-reload`)
        const given = new Set<unknown>(view.conversation.message.map((row: Message) => row.chatId).filter((id: unknown) => id !== undefined))
        CharEmotion.set({})
        errors.length = 0
        notices.length = 0
        // A character edit needs a resident conversation in TS. The generation history still uses the token limit.
        const resident = entry.id === 'record-v2-plugin-window' ? await runtime.acquireCompleteConversation('send-message') : null
        const previous = getDeviceSettings()
        updateStartupExclusions(entry.startupExclusions ?? [])
        if (entry.window) updateDeviceSettings({ generationHistoryLimitEnabled: true, generationHistoryLimitMultiplier: entry.window.multiplier })
        const clock = vi.spyOn(Date, 'now').mockReturnValue(now)
        let start: number | null = null
        const calls: string[] = []
        let rejected: string | undefined
        const trace: PluginTrace = {}
        for (const spec of entry.plugins ?? []) pluginV2.editinput.add(handler(spec, calls, trace))
        const late = () => { for (const spec of entry.latePlugins ?? []) pluginV2.editinput.add(handler(spec, calls, trace)) }
        try {
            if (entry.window) start = await windowedStage(entry.text, view.conversation.message.length)
            else {
                const appended = await completeStage(runtime, entry.text, late).catch((error: unknown) => {
                    rejected = error instanceof Error ? error.message : String(error)
                    return null
                })
                // Only a throwing handler rejects the stage.
                expect(rejected === undefined ? appended : rejected, entry.id)
                    .toBe(entry.plugins?.find(spec => spec.throws !== undefined)?.throws ?? true)
            }
        } finally {
            resident?.release()
            pluginV2.editinput.clear()
            clock.mockRestore()
            updateStartupExclusions([])
            updateDeviceSettings({ generationHistoryLimitEnabled: previous.generationHistoryLimitEnabled,
                generationHistoryLimitMultiplier: previous.generationHistoryLimitMultiplier })
        }
        await runtime.flushPendingDataLocally(`input-stage-${entry.id}-after`)
        const saved = (await store.readConversation('character', 'conversation'))!.value
        const lua = entry.id.startsWith('lua-')
        let records
        if (entry.id === 'trigger-record-write' || entry.id.startsWith('record-')) {
            const { desc, replaceGlobalNote, globalLore } = (await store.readCharacter('character'))!.value
            records = { desc, replaceGlobalNote, globalLore, personaPrompt: (await store.readRoot()).value.personas[0].personaPrompt }
            if (entry.id === 'trigger-record-write') expect(records.desc, entry.id).toBe('Written.')
            if (entry.id === 'record-v2-plugin-window') {
                expect(start, entry.id).toBeGreaterThan(0)
                expect(trace.handlerRead, entry.id).toEqual({ desc: 'Guide.' })
            }
        }
        expect(notices.map(([title]) => title), entry.id)
            .toEqual(entry.id === 'lua-handler-errors' ? ['Lua (input)', 'Lua (editInput)'] : [])
        const { 'Lua (input)': inputError, 'Lua (editInput)': editError } = Object.fromEntries(notices)
        results.push(json({
            database: view, window: start === null ? null : { start }, records,
            rows: saved.message.map(row => storedRow(row, given)),
            scriptstate: saved.scriptstate ?? null,
            note: saved.note ?? null,
            emotions: (get(CharEmotion).character ?? []).map(([name, image]) => [name, image]),
            errors: [...errors],
            ...(entry.plugins || entry.latePlugins ? { calls, handlerRead: trace.handlerRead } : {}),
            ...(lua ? { lua: {
                // With no plugin or regex, each listener's final text goes directly into the stored row.
                text: trace.input ?? saved.message.at(-1)!.data,
                ...(inputError ? { luaInputTriggerNotice: { kind: 'error', message: inputError } } : {}),
                ...(editError ? { luaInputNotice: { kind: 'error', message: editError } } : {}),
                desc: (await store.readCharacter('character'))!.value.desc,
                personaPrompt: (await store.readRoot()).value.personas[0].personaPrompt,
                localLore: saved.localLore,
            } } : {}),
            ...(rejected === undefined ? {} : { rejected }),
        }))
    }
    expect(settleOracle(set, compactRoots(results), {
        generator: import.meta.url,
        tsSources: [
            'src/lib/ChatScreens/defaultChatInput.ts', 'src/ts/conversationMutations.ts', 'src/ts/process/scripts.ts',
            'src/ts/process/regexExecutionPlan.ts', 'src/ts/process/triggers.ts', 'src/ts/parser/parser.svelte.ts', 'src/ts/cbs.ts',
            'src/ts/process/index.svelte.ts', 'src/ts/process/historyWindowSelection.ts', 'src/ts/storage/database.svelte.ts',
            'src/ts/plugins/plugins.svelte.ts', 'src/ts/plugins/pluginDatabaseAccess.ts',
            'src/ts/process/scriptings.ts', 'src/ts/process/luaCodeWrapper.ts', 'src/ts/process/luaRuntime.ts',
            'src/ts/process/scriptConversationAccess.ts', 'public/lua/json.lua',
            'src/ts/parser/cbsSyntax.ts', 'src/ts/parser/chatVar.svelte.ts', 'src/ts/toggleDefinitions.ts',
        ],
    })).toMatch(/written|matched/)
}, 600_000)

it('rejects Lua initialization errors and non-text final input without appending a message', async () => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    serveLuaAssets()
    for (const [id, code, error] of [
        ['lua-init', "error('input initialization failed')", 'input initialization failed'],
        ['lua-final-false', "listenEdit('editInput', function() return false end)", TypeError],
    ] as const) {
        const entry = { id, text: 'Hello', character: { triggerscript: [
            { comment: '', type: 'start', conditions: [], effect: [{ type: 'triggerlua', code }] },
        ] } }
        await activate(prepared(databaseFor(entry)), id)
        const { store, runtime } = await activate(await getPersistentDataStore().materializeDatabase(), `${id}-reload`)
        const before = (await store.readConversation('character', 'conversation'))!.value
        await expect(completeStage(runtime, entry.text), id).rejects.toThrow(error)
        await runtime.flushPendingDataLocally(`${id}-after`)
        expect((await store.readConversation('character', 'conversation'))!.value, id).toEqual(before)
    }
}, 600_000)

// A script step that throws after the `input` trigger wrote: what the next save of the TypeScript stage stores. The
// handler runs after the trigger has committed.
it('records what TypeScript stores when the script step throws after the input trigger', async () => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    vi.spyOn(console, 'error').mockImplementation(() => {})
    const entry: Case = { id: 'script-step-throws', text: 'Hello.', character: { triggerscript: [{ comment: '', type: 'input', conditions: [], effect: [
        { type: 'setvar', operator: '=', var: 'a', value: '1' }, { type: 'modifychat', index: '0', value: 'Edited.' },
    ] }] } }
    const failure = () => { throw new Error('Synthetic script step failure') }
    const observed: Record<string, unknown> = {}
    pluginV2.editinput.add(failure)
    try {
        for (const windowed of [false, true]) {
            const label = `input-stage-throws-${windowed}`
            await activate(prepared(databaseFor(entry)), label)
            const { store, runtime } = await activate(await getPersistentDataStore().materializeDatabase(), `${label}-reload`)
            const total = (await store.readConversation('character', 'conversation'))!.value.message.length
            const previous = getDeviceSettings()
            if (windowed) updateDeviceSettings({ generationHistoryLimitEnabled: true, generationHistoryLimitMultiplier: 1 })
            try {
                const stage = windowed ? windowedStage(entry.text, total) : completeStage(runtime, entry.text)
                await expect(stage).rejects.toThrow('Synthetic script step failure')
            } finally {
                updateDeviceSettings({ generationHistoryLimitEnabled: previous.generationHistoryLimitEnabled,
                    generationHistoryLimitMultiplier: previous.generationHistoryLimitMultiplier })
            }
            await runtime.flushPendingDataLocally(`${label}-after`)
            const saved = (await store.readConversation('character', 'conversation'))!.value
            observed[windowed ? 'windowed' : 'complete'] = json({ rows: saved.message.map((row: Message) => row.data), scriptstate: saved.scriptstate ?? null })
        }
    } finally {
        pluginV2.editinput.delete(failure)
    }
    // The trigger's row edit and variable write are stored without the user row on both paths.
    const kept = { rows: ['Edited.', 'First answer.'], scriptstate: { $a: '1' } }
    expect(observed).toEqual({ complete: kept, windowed: kept })
}, 600_000)
