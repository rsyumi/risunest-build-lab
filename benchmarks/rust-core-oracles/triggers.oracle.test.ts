import { readFileSync } from 'node:fs'
import { setImmediate as immediate } from 'node:timers/promises'
import { get } from 'svelte/store'
import { afterEach, expect, it, vi } from 'vitest'

// Vitest's asynchronous module graph can schedule Svelte effects before cyclic imports initialize, so the module
// roots start once the imports and a synthetic database exist.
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
// The conversation is held by an active session, so the trigger reaches it through the script access scope. Host
// boundaries (Lua, slash commands, model and image requests, embeddings, dialogs, waits) are recorded, not executed: the
// native runner declines every case that reaches one, except the Lua calls of a case that scripts them (`lua`), the
// dialogs, whose answers a case scripts (`dialog`), and the waits.
const runtime = vi.hoisted(() => ({ session: null as unknown, hosts: [] as unknown[], lua: null as LuaCall[] | null }))
vi.mock('../../src/ts/storage/persistentDataRuntime.svelte', async (original) => ({
    ...await original<typeof import('../../src/ts/storage/persistentDataRuntime.svelte')>(),
    ...(await import('../../src/ts/process/tests/scriptingsTestHarness')).persistentRuntimeModule(() => runtime.session as never),
}))
vi.mock('../../src/ts/alert', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).alertModule())
vi.mock('../../src/ts/process/request/request', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).requestModule())
vi.mock('../../src/ts/process/stableDiff', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).stableDiffModule())
vi.mock('../../src/ts/process/files/inlays', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).inlaysModule())
vi.mock('../../src/ts/process/memory/hypamemory', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).hypamemoryModule())
vi.mock('../../src/ts/process/command', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).commandModule())
vi.mock('../../src/ts/process/scriptings', async (original) => ({
    ...await original<typeof import('../../src/ts/process/scriptings')>(),
    runScripted: vi.fn(async (code: string, options: LuaOptions) => {
        if (!runtime.lua) {
            runtime.hosts.push(['lua', code])
            return { stopSending: false, chat: options.chat }
        }
        // A scripted call stands in for the Lua engine: it reads and writes through the trigger's own `getVar` and
        // `setVar`, edits a message through the access as the Lua `setChat` does, and returns as `runScripted` does.
        const call = runtime.lua.shift()
        if (!call) throw new Error('lua-script exhausted')
        const reads: [string, unknown][] = []
        runtime.hosts.push(['lua', code, options.mode ?? 'manual', options.lowLevelAccess ?? false, options.userStarted ?? false, reads])
        // The code's top level failing throws out of `runScripted` before any handler runs.
        if (call.init !== undefined) throw new Error(call.init)
        let stopSending = false
        let failed = false
        for (const op of call.ops ?? []) {
            // An error inside the handler ends it; `runScripted` logs it and returns what the handler did before it.
            if (op[0] === 'error') { failed = true; break }
            if (op[0] === 'get') reads.push([op[1], options.getVar(op[1]) ?? null])
            else if (op[0] === 'set') options.setVar(op[1], op[2])
            else if (op[0] === 'setChat') { const data = op[2]; options.access!.editMessage(op[1], message => { message.data = data }) }
            else stopSending = true
        }
        if (!failed && call.returns === false) stopSending = true
        return { stopSending, chat: options.access?.currentChat() ?? options.chat, res: failed ? undefined : call.returns }
    }),
}))
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'
import { ActiveConversationSession } from '../../src/ts/storage/activeConversationSession'
import { deriveEffectivePresetMirrors, getDatabase, normalizeDatabaseDefaults, setDatabase, type Database } from '../../src/ts/storage/database.svelte'
import { CurrentTriggerIdStore, selectedCharID } from '../../src/ts/stores.svelte'
import { pluginV2 } from '../../src/ts/plugins/plugins.svelte'
import { ScriptConversationAccess } from '../../src/ts/process/scriptConversationAccess'
import { attachHistoryWindow, getHistoryMessageAt, toHistorySpliceIndex } from '../../src/ts/process/historyWindowIndex'
import { processMultiCommand } from '../../src/ts/process/command'
import { requestChatData } from '../../src/ts/process/request/request'
import { HypaProcesser } from '../../src/ts/process/memory/hypamemory'
import { alertError, alertInput, alertNormal, alertSelect } from '../../src/ts/alert'
import { runTrigger } from '../../src/ts/process/triggers'
import { createHistoryWindowController } from '../../src/ts/process/historyWindowController'

type Fields = { [key: string]: unknown }
type TriggerCase = OracleCase & {
    mode: 'start' | 'output' | 'input' | 'manual' | 'display' | 'request'
    manualName?: string
    triggerId?: string
    previousTriggerId?: string | null
    root?: Fields
    character?: Fields
    chat?: Fields
    random?: number[]
    historyStart?: number
    // The decline the native runner gives instead of TS's result, when the case is outside what it runs.
    native?: `unsupported-${string}`
    // The native run declines while running, after an admission that passed.
    admitted?: true
    // Variable writes an earlier stage committed through the session before the trigger runs.
    earlier?: [string, unknown][]
    // Chat edits an earlier Lua run left in the stored chat before the trigger runs.
    earlierEdits?: EarlierEdit[]
    // The replies `requestChatData` gives, in call order.
    llm?: LlmReply[]
    // What each `runScripted` call does, in call order.
    lua?: LuaCall[]
    // What `alertInput` and `alertSelect` resolve with, in call order.
    dialog?: string[]
}
// A call whose code fails at its top level (`init`), or a handler that runs `ops` in order and returns `returns`; an
// `error` op ends the handler as a Lua error does.
type LuaCall = { init?: string; ops?: LuaOp[]; returns?: unknown }
type LuaOp = ['get', string] | ['set', string, string] | ['setChat', number, string] | ['stopChat'] | ['error', string]
type LuaOptions = {
    chat: unknown
    mode?: string
    lowLevelAccess?: boolean
    userStarted?: boolean
    getVar: (key: string) => unknown
    setVar: (key: string, value: string) => void
    access?: ScriptConversationAccess
}
type LlmReply =
    | { type: 'success' | 'fail'; result: string }
    | { type: 'multiline'; result: [string, string][] }
    | { type: 'streaming'; chunks: string[] }
    | { type: 'throw'; message: string }
type Base = { root: Fields; character: Fields; chat: Fields }
type Message = { role: string; data: string; chatId: string }
// `removeChat`, `insertChat`, `setChatRole` and `setFullChatMain` (after its chatId merge, which the array already
// shows) as the Lua API makes them on the chat it writes (`src/ts/process/scriptings.ts:343-353`, `:511-556`,
// `:600-633`).
type EarlierEdit =
    | { remove: number }
    | { insert: [number, 'user' | 'char', string, string] }
    | { setRole: [number, 'user' | 'char'] }
    | { replace: Fields[] }
function applyEarlierEdit(chat: Parameters<typeof toHistorySpliceIndex>[0], edit: EarlierEdit) {
    if ('setRole' in edit) {
        const message = getHistoryMessageAt(chat, edit.setRole[0])
        if (message) message.role = edit.setRole[1]
        return
    }
    if ('replace' in edit) {
        chat.message = structuredClone(edit.replace) as never
        return
    }
    const start = toHistorySpliceIndex(chat, 'remove' in edit ? edit.remove : edit.insert[0])
    if (start === null) return
    if ('remove' in edit) chat.message.splice(start, 1)
    else chat.message.splice(start, 0, { role: edit.insert[1], data: edit.insert[2], chatId: edit.insert[3] })
}

const set = readOracleCases<TriggerCase>('triggers', 'run')
// The base records live beside the cases so the Rust replay merges them the same way.
const base = (JSON.parse(readFileSync(set.casesPath, 'utf8')) as { base: Base }).base

/** The database a case describes: base records shallowly overridden by the case's records. */
function databaseFor(entry: TriggerCase): Fields {
    const chat = { ...base.chat, ...entry.chat }
    const character = { ...base.character, ...entry.character, chats: [chat] }
    return structuredClone({ ...base.root, ...entry.root, characters: [character] })
}

const characterFields = ['chaId', 'triggerscript', 'lowLevelAccess', 'defaultVariables', 'firstMessage', 'alternateGreetings', 'modules']
const rootFields = ['templateDefaultVariables', 'modules', 'enabledModules', 'moduleIntergration', 'personas', 'aiModel',
    'currentPluginProvider', 'useTokenizerCaching']
// What the trigger reads must be what the case wrote, so the Rust replay can read the case directly.
function triggerView(database: Fields): Fields {
    const character = (database.characters as Fields[])[0]
    const chat = (character.chats as Fields[])[0]
    return {
        root: Object.fromEntries(rootFields.map(field => [field, database[field]])),
        character: Object.fromEntries(characterFields.map(field => [field, character[field]])),
        chat: { message: chat.message, scriptstate: chat.scriptstate, note: chat.note, fmIndex: chat.fmIndex, modules: chat.modules },
    }
}

const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/

afterEach(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

it('records real runTrigger runs over synthetic characters and chats', async () => {
    // Regex operations run on the main thread, as on a host without Worker support.
    vi.stubGlobal('Worker', undefined)
    vi.mocked(processMultiCommand).mockImplementation(async (command: string) => { runtime.hosts.push(['command', command]); return '' })
    // Each call takes the case's next scripted reply; a case that runs out throws.
    const llm: LlmReply[] = []
    vi.mocked(requestChatData).mockImplementation(async (arg, model) => {
        const { formated, ...options } = arg
        runtime.hosts.push(['llm', model, structuredClone(formated), structuredClone(options)])
        const reply = llm.shift()
        if (!reply) throw new Error('llm-script exhausted')
        if (reply.type === 'throw') throw new Error(reply.message)
        if (reply.type === 'streaming') {
            const result = new ReadableStream<{ [key: string]: string }>({
                start(controller) {
                    for (const chunk of reply.chunks) controller.enqueue({ 0: chunk })
                    controller.close()
                },
            })
            return { type: 'streaming', result }
        }
        return reply as never
    })
    // `similaritySearch` returns the added texts in reverse: the cases compare the trigger's side of the search (split,
    // documents, query, join, outputVar), not ranking or the embedding and cache flow.
    vi.mocked(HypaProcesser).mockImplementation(function () {
        let added: string[] = []
        return {
            addText: async (texts: string[]) => { added = texts.slice() },
            similaritySearch: async (query: string) => {
                runtime.hosts.push(['similarity', added.slice(), query])
                return added.slice().reverse()
            },
        } as never
    })
    vi.mocked(alertNormal).mockImplementation((text: string) => { runtime.hosts.push(['alert', text]) })
    vi.mocked(alertError).mockImplementation((text) => { runtime.hosts.push(['alertError', text]) })
    // Each dialog resolves with the case's next scripted answer; a case that runs out throws.
    const dialog: string[] = []
    const answer = () => {
        const next = dialog.shift()
        if (next === undefined) throw new Error('dialog-script exhausted')
        return next
    }
    vi.mocked(alertInput).mockImplementation(async (text: string) => { runtime.hosts.push(['alertInput', text]); return answer() })
    vi.mocked(alertSelect).mockImplementation(async (options: string[], display?: string) => {
        runtime.hosts.push(display === undefined ? ['alertSelect', options.slice()] : ['alertSelect', options.slice(), display])
        return answer()
    })
    // `sleep` (`src/ts/util.ts`) passes a promise's resolve function to `setTimeout`: such a timer is recorded and fires at
    // once, and any other runs as it would. A mock of that module does not reach `triggers.ts`, which its import cycle
    // loads before the mock exists.
    const realSetTimeout = globalThis.setTimeout
    const sleepTimer = (callback: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) => {
        if (typeof callback !== 'function' || callback.name !== '' || !/\[native code\]/.test(Function.prototype.toString.call(callback))) {
            return realSetTimeout(callback, ms, ...args)
        }
        runtime.hosts.push(['sleep', ms])
        queueMicrotask(() => callback(...args))
        return 0 as unknown as ReturnType<typeof setTimeout>
    }
    const tokenizer: string[] = []
    const results: unknown[] = []
    for (const entry of set.cases) {
        const database = databaseFor(entry)
        // A case with a preset stores stale root mirrors; the load gives the effective ones from the selected preset.
        if (entry.root?.botPresets !== undefined) {
            normalizeDatabaseDefaults(database as unknown as Database)
            deriveEffectivePresetMirrors(database as unknown as Database)
        }
        const provider = String(database.currentPluginProvider)
        pluginV2.providerOptions.set(provider, {
            tokenizer: 'custom',
            tokenizerFunc: (text: string) => {
                tokenizer.push(text)
                return new Array<number>(Math.ceil(text.length / 4)).fill(0)
            },
        })
        const char = (database.characters as Fields[])[0] as never as Parameters<typeof runTrigger>[0]
        const chat = char.chats[0]
        // A stored `message` that is not an array is recorded as it is left.
        const rows = () => Array.isArray(chat.message) ? chat.message as Message[] : null
        const originalIds = new Set((rows() ?? []).map(message => message.chatId))
        if (entry.historyStart !== undefined) attachHistoryWindow(chat, entry.historyStart)
        // The stored chat is the one the database and the session both hold, so CBS and the effects read the edits.
        for (const edit of entry.earlierEdits ?? []) applyEarlierEdit(chat, edit)
        const expectedView = triggerView(structuredClone(database))
        setDatabase(database as unknown as Database)
        selectedCharID.set(0)
        if (!startup.ready) {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        }
        // Let the store effects settle before the tape starts.
        await immediate()
        expect(triggerView(getDatabase({ snapshot: true }) as unknown as Fields), entry.id).toEqual(expectedView)
        const prefix = entry.historyStart === undefined ? [] : Array.from({ length: entry.historyStart }, (_, index) => ({
            role: 'user' as const, data: `unloaded ${index}`, chatId: `prefix-${index}`,
        }))
        const complete = entry.historyStart === undefined ? chat : {
            ...structuredClone(chat), message: [...structuredClone(prefix), ...structuredClone(chat.message)],
        }
        const session = new ActiveConversationSession({ characterId: char.chaId, conversationId: chat.id!, conversation: complete, storeRevision: 1 })
        runtime.session = session
        const window = entry.historyStart === undefined ? undefined : createHistoryWindowController({
            captureWindowed: () => null,
            captureSession: () => ({ session, conversation: complete }),
            getCurrentSession: () => session,
            readLiveMetadata: () => complete,
        }, chat, entry.historyStart)
        const scriptstateBefore = { ...chat.scriptstate }
        if (entry.earlier) (runtime.session as ActiveConversationSession).updateChatVariables(new Map(entry.earlier as [string, string][]))
        runtime.hosts.splice(0)
        tokenizer.splice(0)
        llm.splice(0, llm.length, ...structuredClone(entry.llm ?? []))
        runtime.lua = entry.lua ? structuredClone(entry.lua) : null
        dialog.splice(0, dialog.length, ...(entry.dialog ?? []))
        CurrentTriggerIdStore.set(entry.previousTriggerId ?? null)
        const writes: [string, string | number | boolean | null][] = []
        const setVariable = ScriptConversationAccess.prototype.setVariable
        vi.spyOn(ScriptConversationAccess.prototype, 'setVariable').mockImplementation(function (this: ScriptConversationAccess, key: string, value: string) {
            const changed = setVariable.call(this, key, value)
            if (changed) writes.push([key, value === undefined ? null : value])
            return changed
        })
        const logged: unknown[] = []
        vi.spyOn(console, 'log').mockImplementation((...args: unknown[]) => { logged.push(args.map(String)) })
        const tape = entry.random ?? []
        let drawn = 0
        vi.spyOn(Math, 'random').mockImplementation(() => {
            if (drawn >= tape.length) throw new Error('rng-tape exhausted')
            return tape[drawn++]
        })
        const display = entry.mode === 'display' || entry.mode === 'request'
        let result: Awaited<ReturnType<typeof runTrigger>> | undefined
        let error: { name: string; message: string } | undefined
        vi.stubGlobal('setTimeout', sleepTimer)
        try {
            result = await runTrigger(char, entry.mode, {
                chat,
                historyWindow: window,
                ...(entry.manualName !== undefined ? { manualName: entry.manualName } : {}),
                ...(entry.triggerId !== undefined ? { triggerId: entry.triggerId } : {}),
                ...(display ? { displayMode: true, displayData: entry.mode === 'request' ? '[]' : 'shown' } : {}),
            })
        } catch (thrown) {
            error = { name: (thrown as Error).name, message: (thrown as Error).message }
        } finally {
            vi.stubGlobal('setTimeout', realSetTimeout)
        }
        window?.release()
        if (window) {
            expect(complete.message.slice(0, prefix.length), entry.id).toEqual(prefix)
            expect(complete.message.slice(prefix.length), entry.id).toEqual(chat.message)
            for (const [key, value] of Object.entries(chat.scriptstate ?? {})) {
                if (value !== scriptstateBefore[key]) writes.push([key.slice(1), value ?? null])
            }
        }
        vi.mocked(Math.random).mockRestore()
        vi.mocked(console.log).mockRestore()
        vi.mocked(ScriptConversationAccess.prototype.setVariable).mockRestore()
        pluginV2.providerOptions.delete(provider)
        runtime.session = null
        // Every scripted Lua call ran.
        expect(runtime.lua ?? [], entry.id).toEqual([])
        runtime.lua = null
        // Every scripted dialog answer was used.
        expect(dialog, entry.id).toEqual([])
        const messages = rows()?.map(message => {
            const known = originalIds.has(message.chatId)
            if (!known) expect(message.chatId, entry.id).toMatch(uuid)
            return [message.role, message.data, known ? message.chatId : 'new']
        }) ?? chat.message
        results.push({
            returned: result === undefined ? 'undefined' : result === null ? 'null' : 'result',
            ...(result ? {
                systemPrompt: result.additonalSysPrompt, tokens: result.tokens, stopSending: result.stopSending,
                sendAIprompt: result.sendAIprompt,
            } : {}),
            writes,
            messages,
            note: chat.note ?? null,
            scriptstate: Object.entries(chat.scriptstate ?? {}).map(([key, value]) => [key, value === undefined ? null : value]),
            triggerId: get(CurrentTriggerIdStore),
            random: drawn,
            tokenizer: tokenizer.slice(),
            console: logged,
            hosts: runtime.hosts.slice(),
            ...(error ? { error } : {}),
        })
    }
    expect(results.length).toBeGreaterThanOrEqual(150)
    settleOracle(set, results, {
        generator: import.meta.url,
        tsSources: ['src/ts/process/triggers.ts', 'src/ts/process/scriptConversationAccess.ts', 'src/ts/process/historyWindowIndex.ts',
            'src/ts/process/historyWindowController.ts', 'src/ts/process/outputScriptConversation.ts',
            'src/ts/process/regexOperations.ts', 'src/ts/process/modules.ts', 'src/ts/util.ts', 'src/ts/tokenizer.ts',
            'src/ts/storage/database.svelte.ts', 'src/ts/storage/effectiveIdentityState.ts'],
    })
})

type RouteCase = TriggerCase & { route: Fields }

// A contract, not a run of `runTrigger`: TS runs every one of these triggers, and an owner declines them when it answers
// no model request or does not act on `stopSending` or `sendAIprompt` (the native Send route now acts on `stopSending`).
// The decline comes before any host request or effect: in admission, or where a case marks it `admitted`, when the run
// reaches it.
it('records the route declines of the native trigger runner', () => {
    const contracts = readOracleCases<RouteCase>('triggers', 'route-declines')
    const results = contracts.cases.map(entry => entry.native === undefined
        ? { contract: 'route', decline: null }
        : { contract: 'route', decline: entry.native.slice('unsupported-'.length), phase: entry.admitted ? 'running' : 'admission' })
    expect(settleOracle(contracts, results, { generator: import.meta.url, tsSources: [] })).toMatch(/^(written|matched)$/)
})
