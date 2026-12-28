import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { setImmediate as immediate } from 'node:timers/promises'
import { get } from 'svelte/store'
import { afterEach, expect, it, vi } from 'vitest'
import { luaAssetResponse } from '../generation-send/happyDomLuaRuntime'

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
// boundaries are recorded for replay. Lua character writes run the real host so commands and trigger effects can
// read both the selected character and the invocation's copy.
const runtime = vi.hoisted(() => ({ session: null as unknown, hosts: [] as unknown[], lua: null as LuaCall[] | null, runningLua: false }))
vi.mock('../../src/ts/process/luaRuntime', async original => (await import('../generation-send/happyDomLuaRuntime')).luaRuntimeWithNodeLoader(original))
vi.mock('../../src/ts/storage/persistentDataRuntime.svelte', async (original) => ({
    ...await original<typeof import('../../src/ts/storage/persistentDataRuntime.svelte')>(),
    ...(await import('../../src/ts/process/tests/scriptingsTestHarness')).persistentRuntimeModule(() => runtime.session as never),
    getActiveConversationSession: () => runtime.session as never,
}))
vi.mock('../../src/ts/alert', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).alertModule())
vi.mock('../../src/ts/process/request/request', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).requestModule())
vi.mock('../../src/ts/process/stableDiff', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).stableDiffModule())
vi.mock('../../src/ts/process/files/inlays', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).inlaysModule())
vi.mock('../../src/ts/process/memory/hypamemory', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).hypamemoryModule())
// The similarity runs build the real `HypaProcesser`: its MiniLM inference and the embedding cache's native commands are
// the boundaries, answered from each case.
const searchBoundary = vi.hoisted(() => ({ cache: null as unknown, embed: null as unknown }))
vi.mock('../../src/ts/storage/hypaEmbeddingCache', async (original) => ({
    ...await original<typeof import('../../src/ts/storage/hypaEmbeddingCache')>(),
    getHypaEmbeddingCache: () => {
        if (!searchBoundary.cache) throw new Error('Unplanned embedding cache')
        return searchBoundary.cache as import('../../src/ts/storage/hypaEmbeddingCache').HypaEmbeddingCache
    },
}))
vi.mock('../../src/ts/process/transformers', async (original) => ({
    ...await original<typeof import('../../src/ts/process/transformers')>(),
    runEmbedding: (async (...args) => {
        if (!searchBoundary.embed) throw new Error('Unplanned embedding')
        return (searchBoundary.embed as typeof import('../../src/ts/process/transformers')['runEmbedding'])(...args)
    }) satisfies typeof import('../../src/ts/process/transformers')['runEmbedding'],
}))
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
        if (call.character) {
            const { runScripted } = await vi.importActual<typeof import('../../src/ts/process/scriptings')>('../../src/ts/process/scriptings')
            runtime.runningLua = true
            try { return await runScripted(code, options) }
            finally { runtime.runningLua = false }
        }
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
import { generateAIImage } from '../../src/ts/process/stableDiff'
import { writeInlayImage } from '../../src/ts/process/files/inlays'
import { ActiveConversationSession } from '../../src/ts/storage/activeConversationSession'
import { deriveEffectivePresetMirrors, getDatabase, normalizeDatabaseDefaults, setDatabase, type Database } from '../../src/ts/storage/database.svelte'
import { CurrentTriggerIdStore, selectedCharID } from '../../src/ts/stores.svelte'
import { pluginV2 } from '../../src/ts/plugins/plugins.svelte'
import { ScriptConversationAccess } from '../../src/ts/process/scriptConversationAccess'
import { attachHistoryWindow, getHistoryMessageAt, toHistorySpliceIndex } from '../../src/ts/process/historyWindowIndex'
import * as commands from '../../src/ts/process/command'
import { requestChatData } from '../../src/ts/process/request/request'
import { HypaProcesser } from '../../src/ts/process/memory/hypamemory'
import { alertError, alertInput, alertNormal, alertSelect } from '../../src/ts/alert'
import { runTrigger } from '../../src/ts/process/triggers'
import { createHistoryWindowController } from '../../src/ts/process/historyWindowController'

type Fields = { [key: string]: unknown }
type TriggerCase = OracleCase & {
    images?: (string | false)[]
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
type LuaCall = { init?: string; ops?: LuaOp[]; returns?: unknown; character?: { name: string; desc: string } }
type LuaOp = ['get', string] | ['set', string, string] | ['setChat', number, string] | ['stopChat'] | ['error', string]
type ScriptOptions = Parameters<typeof import('../../src/ts/process/scriptings').runScripted>[1]
type LuaOptions = ScriptOptions & Required<Pick<ScriptOptions, 'getVar' | 'setVar'>>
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
    const character: Fields = { ...base.character, ...entry.character, chats: [chat] }
    // Opening a character gives a chat without a greeting index the character's, and does not store it.
    chat.fmIndex ??= character.firstMsgIndex ?? -1
    return structuredClone({ ...base.root, ...entry.root, characters: [character] })
}

const characterFields = ['chaId', 'triggerscript', 'lowLevelAccess', 'defaultVariables', 'firstMessage', 'alternateGreetings', 'modules',
    'globalLore', 'desc', 'replaceGlobalNote']
const rootFields = ['templateDefaultVariables', 'modules', 'enabledModules', 'moduleIntergration', 'personas', 'aiModel',
    'currentPluginProvider', 'useTokenizerCaching', 'personaPrompt', 'selectedPersona']
// What the trigger reads must be what the case wrote, so the Rust replay can read the case directly.
function triggerView(database: Fields): Fields {
    const character = (database.characters as Fields[])[0]
    const chat = (character.chats as Fields[])[0]
    return {
        root: Object.fromEntries(rootFields.map(field => [field, database[field]])),
        globalChatVariables: database.globalChatVariables ?? {},
        character: Object.fromEntries(characterFields.map(field => [field, character[field]])),
        chat: { message: chat.message, scriptstate: chat.scriptstate, note: chat.note, fmIndex: chat.fmIndex, modules: chat.modules,
            bindedPersona: chat.bindedPersona, GLGlobalVariables: chat.GLGlobalVariables },
    }
}

/** The records the record effects write, as the database holds them. */
function records(includeName: boolean): unknown {
    const database = getDatabase({ snapshot: true }) as unknown as Fields
    const character = (database.characters as Fields[])[0]
    const persona = (database.personas as Fields[] | undefined)?.[database.selectedPersona as number]
    return JSON.parse(JSON.stringify({
        ...(includeName ? { name: character.name } : {}),
        globalLore: character.globalLore, desc: character.desc, replaceGlobalNote: character.replaceGlobalNote,
        personaPrompt: database.personaPrompt, persona: persona?.personaPrompt,
    }))
}

const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/

afterEach(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

it('records real runTrigger runs over synthetic characters and chats', async () => {
    // Regex operations run on the main thread, as on a host without Worker support.
    vi.stubGlobal('Worker', undefined)
    const fetch = globalThis.fetch
    // Wasmoon tries streaming compilation of the installed module before its filesystem fallback.
    const wasm = createRequire(import.meta.url).resolve('wasmoon/dist/glue.wasm')
    vi.stubGlobal('fetch', async (input: RequestInfo | URL, init?: RequestInit) => {
        if (input === wasm && init?.credentials === 'same-origin' && !init.method) {
            return new Response(new Uint8Array(readFileSync(wasm)), { headers: { 'Content-Type': 'application/wasm' } })
        }
        return luaAssetResponse(input) ?? fetch(input, init)
    })
    // Commands write directly through the session and print diagnostics distinct from the script console.
    let inCommand = false
    const processMultiCommand = commands.processMultiCommand
    vi.spyOn(commands, 'processMultiCommand').mockImplementation(async (...args) => {
        inCommand = true
        try { return await processMultiCommand(...args) }
        finally { inCommand = false }
    })
    // Each call takes the case's next scripted reply; a case that runs out throws.
    const llm: LlmReply[] = []
    vi.mocked(requestChatData).mockImplementation(async (arg, model) => {
        // The engine that may answer and the switch of its MCP tools are no part of the request.
        const { formated, nativeAux: _nativeAux, toolUse: _toolUse, ...options } = arg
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
        if (runtime.runningLua || typeof callback !== 'function' || callback.name !== '' || !/\[native code\]/.test(Function.prototype.toString.call(callback))) {
            return realSetTimeout(callback, ms, ...args)
        }
        runtime.hosts.push(['sleep', ms])
        queueMicrotask(() => callback(...args))
        return 0 as unknown as ReturnType<typeof setTimeout>
    }
    vi.stubGlobal('Image', class { src = '' })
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
        let chat = char.chats[0]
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
        // Slash commands address the selected Svelte chat by identity. Give the session that same object.
        if (char.triggerscript.some(trigger => trigger.effect.some(effect => effect.type === 'command' || effect.type === 'v2Command'))) {
            chat = getDatabase().characters[0].chats[0]
        }
        const characterWrite = entry.lua?.find(call => call.character)?.character
        const recordsBefore = records(!!characterWrite)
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
        const images = [...entry.images ?? []]
        vi.mocked(generateAIImage).mockImplementation(async (prompt, owner, negative, mode, options) => {
            expect(owner.chaId).toBe(char.chaId)
            expect(mode).toBe('inlay')
            runtime.hosts.push(['image', prompt, negative, options?.orientation ?? null])
            const answer = images.shift()
            if (answer === undefined) throw new Error('unexpected image request')
            return answer && 'data:image/png;base64,' + answer
        })
        vi.mocked(writeInlayImage).mockImplementation(async image => image.src.split(',')[1])
        tokenizer.splice(0)
        llm.splice(0, llm.length, ...structuredClone(entry.llm ?? []))
        runtime.lua = entry.lua ? structuredClone(entry.lua) : null
        dialog.splice(0, dialog.length, ...(entry.dialog ?? []))
        CurrentTriggerIdStore.set(entry.previousTriggerId ?? null)
        const writes: [string, string | number | boolean | null][] = []
        const unsubscribe = session.subscribe(event => {
            if (!inCommand) return
            for (const key of event?.variableUpdate?.keys ?? []) writes.push([key, chat.scriptstate?.['$' + key] ?? null])
        })
        const setVariable = ScriptConversationAccess.prototype.setVariable
        vi.spyOn(ScriptConversationAccess.prototype, 'setVariable').mockImplementation(function (this: ScriptConversationAccess, key: string, value: string) {
            const changed = setVariable.call(this, key, value)
            if (changed) writes.push([key, value === undefined ? null : value])
            return changed
        })
        const logged: unknown[] = []
        vi.spyOn(console, 'log').mockImplementation((...args: unknown[]) => {
            if (inCommand || runtime.runningLua) return
            // getGLChatVar traces its key. v2ConsoleLog passes only the value, even when it has this name.
            if (args.length === 2 && args[0] === 'getGLChatVar') return
            logged.push(args.map(String))
        })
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
        unsubscribe()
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
        expect(images, entry.id).toEqual([])
        const messages = rows()?.map(message => {
            const known = originalIds.has(message.chatId)
            if (!known) expect(message.chatId, entry.id).toMatch(uuid)
            return [message.role, message.data, known ? message.chatId : 'new']
        }) ?? chat.message
        const recordsAfter = records(!!characterWrite)
        if (characterWrite) expect(recordsAfter, entry.id).toMatchObject(characterWrite)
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
            ...(JSON.stringify(recordsAfter) !== JSON.stringify(recordsBefore) ? { records: recordsAfter } : {}),
            ...(error ? { error } : {}),
        })
    }
    expect(results.length).toBeGreaterThanOrEqual(150)
    settleOracle(set, results, {
        generator: import.meta.url,
        tsSources: ['src/ts/process/triggers.ts', 'src/ts/process/command.ts', 'src/ts/process/selectedChatVariables.ts',
            'src/ts/process/scriptings.ts', 'src/ts/process/luaCodeWrapper.ts', 'src/ts/process/luaRuntime.ts',
            'src/ts/process/luaLocalOutputExecutor.ts', 'src/ts/process/luaAsyncifyModule.ts', 'src/ts/process/luaAsyncifyRuntime.ts',
            'public/lua/json.lua', 'src/ts/parser/parser.svelte.ts', 'src/ts/cbs.ts',
            'src/ts/process/scriptConversationAccess.ts', 'src/ts/process/historyWindowIndex.ts',
            'src/ts/process/historyWindowController.ts', 'src/ts/process/outputScriptConversation.ts',
            'src/ts/process/infunctions.ts', 'src/ts/process/cbsArithmetic.ts', 'src/ts/parser/chatVar.svelte.ts',
            'src/ts/process/regexOperations.ts', 'src/ts/process/regexExecutor.ts', 'src/ts/process/modules.ts', 'src/ts/util.ts', 'src/ts/tokenizer.ts',
            'src/ts/storage/database.svelte.ts', 'src/ts/storage/effectiveIdentityState.ts'],
    })
}, 60000)

type RouteCase = TriggerCase & { route: Fields }

// A contract, not a run of `runTrigger`: TS runs every one of these triggers, and an owner declines them when it answers
// no model request or does not act on `stopSending` or `sendAIprompt` (the native Send route acts on both flags).
// The decline comes before any host request or effect: in admission, or where a case marks it `admitted`, when the run
// reaches it.
it('records the route declines of the native trigger runner', () => {
    const contracts = readOracleCases<RouteCase>('triggers', 'route-declines')
    const results = contracts.cases.map(entry => entry.native === undefined
        ? { contract: 'route', decline: null }
        : { contract: 'route', decline: entry.native.slice('unsupported-'.length), phase: entry.admitted ? 'running' : 'admission' })
    expect(settleOracle(contracts, results, { generator: import.meta.url, tsSources: [] })).toMatch(/^(written|matched)$/)
})

type SimilarityCase = TriggerCase & {
    embeddings: ({ vectors: number[][] } | { failure: string })[]
    seeds?: { text: string; vector: number[] }[]
}
type CacheRow = { key: string; producer: string; model: string; endpoint: string | null; preprocessVersion: number; dimensions: number; byteLength: number; metadata: string | null; bytes: Uint8Array }

const hex = (bytes: Uint8Array) => Array.from(bytes, byte => byte.toString(16).padStart(2, '0')).join('')
// The frames of `pds_read_hypa_embeddings` and `pds_write_hypa_embeddings`: a little-endian header length, a JSON
// header, then the vector bytes in header order.
function readFrame(rows: CacheRow[]): Uint8Array {
    const header = new TextEncoder().encode(JSON.stringify({ entries: rows.map(({ key, dimensions, byteLength }) => ({ key, dimensions, byteLength })) }))
    const frame = new Uint8Array(4 + header.length + rows.reduce((count, row) => count + row.bytes.length, 0))
    new DataView(frame.buffer).setUint32(0, header.length, true)
    frame.set(header, 4)
    let offset = 4 + header.length
    for (const row of rows) { frame.set(row.bytes, offset); offset += row.bytes.length }
    return frame
}
function writtenRows(frame: Uint8Array): CacheRow[] {
    const size = new DataView(frame.buffer, frame.byteOffset, frame.byteLength).getUint32(0, true)
    const header = JSON.parse(new TextDecoder().decode(frame.subarray(4, 4 + size))) as { entries: Omit<CacheRow, 'bytes'>[] }
    let offset = 4 + size
    return header.entries.map(row => {
        const bytes = frame.slice(offset, offset + row.byteLength)
        offset += row.byteLength
        return { ...row, bytes }
    })
}
const shownRows = (rows: CacheRow[]) => rows.map(({ bytes, byteLength: _, ...row }) => ({ ...row, bytes: hex(bytes) }))
const byKey = (rows: Iterable<CacheRow>) => [...rows].sort((a, b) => a.key < b.key ? -1 : a.key > b.key ? 1 : 0)

// `checkSimilarity` and `v2CheckSimilarity` through the real `HypaProcesser`: the cache keys and identity, the documents
// each MiniLM call embeds, the order of the scored results, and what the run stores and writes to the cache.
it('records real runTrigger similarity searches through the real HypaProcesser', async () => {
    vi.stubGlobal('Worker', undefined)
    const actual = await vi.importActual<typeof import('../../src/ts/process/memory/hypamemory')>('../../src/ts/process/memory/hypamemory')
    vi.mocked(HypaProcesser).mockImplementation(function () { return new actual.HypaProcesser() } as never)
    const { HYPA_PREPROCESS_VERSION, hypaCacheKeys, hypaEmbeddingIdentity } = await import('../../src/ts/process/memory/hypaCacheKey')
    const { createNativeHypaEmbeddingCache, resilientHypaEmbeddingCache } = await import('../../src/ts/storage/hypaEmbeddingCache')
    const searches = readOracleCases<SimilarityCase>('triggers', 'similarity')
    expect((JSON.parse(readFileSync(searches.casesPath, 'utf8')) as { base: Base }).base).toEqual(base)
    const results: unknown[] = []
    for (const entry of searches.cases) {
        const database = databaseFor(entry)
        expect(database.hypaModel, entry.id).toBeUndefined()
        const provider = String(database.currentPluginProvider)
        pluginV2.providerOptions.set(provider, { tokenizer: 'custom', tokenizerFunc: (text: string) => new Array<number>(Math.ceil(text.length / 4)).fill(0) })
        const char = (database.characters as Fields[])[0] as never as Parameters<typeof runTrigger>[0]
        const chat = char.chats[0]
        setDatabase(database as unknown as Database)
        selectedCharID.set(0)
        if (!startup.ready) {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        }
        await immediate()
        runtime.session = new ActiveConversationSession({ characterId: char.chaId, conversationId: chat.id!, conversation: chat, storeRevision: 1 })
        runtime.hosts.splice(0)
        CurrentTriggerIdStore.set(null)
        // The cache rows stored before the run, keyed and written as `HypaProcesser` writes its own.
        const identity = hypaEmbeddingIdentity('MiniLM', '', undefined)
        const seeds = entry.seeds ?? []
        const seedKeys = await hypaCacheKeys(seeds.map(seed => ({ producer: 'hypa-v1-text' as const, content: seed.text, identity })))
        const stored = new Map<string, CacheRow>(seeds.map((seed, index) => {
            const bytes = new Uint8Array(Float32Array.from(seed.vector).buffer)
            return [seedKeys[index], { key: seedKeys[index], producer: 'hypa-v1-text', model: identity.model, endpoint: null,
                preprocessVersion: HYPA_PREPROCESS_VERSION, dimensions: seed.vector.length, byteLength: bytes.length, metadata: null, bytes }]
        }))
        const seeded = shownRows(byKey(stored.values()))
        const cacheWrites: unknown[] = []
        searchBoundary.cache = resilientHypaEmbeddingCache(createNativeHypaEmbeddingCache(async <T>(command: string, args?: unknown): Promise<T> => {
            if (command === 'pds_read_hypa_embeddings') {
                return readFrame((args as { keys: string[] }).keys.flatMap(key => stored.has(key) ? [stored.get(key)!] : [])) as T
            }
            if (command !== 'pds_write_hypa_embeddings') throw new Error(`Unplanned cache command: ${command}`)
            const rows = writtenRows(args as Uint8Array)
            cacheWrites.push(shownRows(rows))
            for (const row of rows) stored.set(row.key, row)
            return undefined as T
        }, false))
        const calls: unknown[] = []
        const tape = structuredClone(entry.embeddings)
        searchBoundary.embed = (async (texts, model, device) => {
            calls.push({ texts: [...texts], model, device })
            const next = tape.shift()
            if (!next) throw new Error('embedding-tape exhausted')
            if ('failure' in next) throw new Error(next.failure)
            return next.vectors.map(row => Float32Array.from(row))
        }) satisfies typeof import('../../src/ts/process/transformers')['runEmbedding']
        const writes: [string, string | number | boolean | null][] = []
        const setVariable = ScriptConversationAccess.prototype.setVariable
        vi.spyOn(ScriptConversationAccess.prototype, 'setVariable').mockImplementation(function (this: ScriptConversationAccess, key: string, value: string) {
            const changed = setVariable.call(this, key, value)
            if (changed) writes.push([key, value === undefined ? null : value])
            return changed
        })
        vi.spyOn(Math, 'random').mockImplementation(() => { throw new Error('rng-tape exhausted') })
        let result: Awaited<ReturnType<typeof runTrigger>> | undefined
        let error: { name: string; message: string } | undefined
        try {
            result = await runTrigger(char, 'start', { chat })
        } catch (thrown) {
            error = { name: (thrown as Error).name, message: (thrown as Error).message }
        }
        vi.mocked(Math.random).mockRestore()
        vi.mocked(ScriptConversationAccess.prototype.setVariable).mockRestore()
        pluginV2.providerOptions.delete(provider)
        runtime.session = null
        searchBoundary.cache = null
        searchBoundary.embed = null
        expect(tape, entry.id).toEqual([])
        expect(runtime.hosts, entry.id).toEqual([])
        results.push({
            returned: result === undefined ? 'undefined' : result === null ? 'null' : 'result',
            writes,
            scriptstate: Object.entries(chat.scriptstate ?? {}).map(([key, value]) => [key, value === undefined ? null : value]),
            calls,
            seeded,
            cacheWrites,
            durable: shownRows(byKey(stored.values())),
            ...(error ? { error } : {}),
        })
    }
    expect(settleOracle(searches, results, {
        generator: import.meta.url,
        tsSources: ['src/ts/process/triggers.ts', 'src/ts/process/memory/hypamemory.ts', 'src/ts/process/memory/hypaCacheKey.ts',
            'src/ts/storage/hypaEmbeddingCache.ts', 'src/ts/process/scriptConversationAccess.ts'],
    })).toMatch(/^(written|matched)$/)
})
