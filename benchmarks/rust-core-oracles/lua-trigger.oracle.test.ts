// @vitest-environment node
import { beforeAll, expect, it, vi } from 'vitest'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { tokenize } from '../../src/ts/tokenizer'
import { runEmbedding } from '../../src/ts/process/transformers'
import { generateAIImage } from '../../src/ts/process/stableDiff'
import { getInlayAsset, writeInlayImage } from '../../src/ts/process/files/inlays'
import { requestChatData } from '../../src/ts/process/request/request'
import { ActiveConversationSession } from '../../src/ts/storage/activeConversationSession'
import { getDatabase } from '../../src/ts/storage/database.svelte'
import { alertStore, DBState } from '../../src/ts/stores.svelte'
import { rebuildScriptDisplayRow, requestScriptDisplayRefresh } from '../../src/ts/process/scriptDisplayRefresh'
import { getModuleTriggers } from '../../src/ts/process/modules'
import { localTimeZone } from '../../src/ts/process/localTimeZone'
import { loadLoreBookV3PromptFromCompatibilitySnapshot } from '../../src/ts/process/lorebook.svelte'
import { getPersonaPrompt, parseKeyValue } from '../../src/ts/util'
import { hasher, risuChatParser } from '../../src/ts/parser/parser.svelte'
import { luaAssetResponse } from '../generation-send/happyDomLuaRuntime'
import { readMirroredLuaTriggerCases } from './lua-trigger.cases.mjs'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

// The start triggers of the Lua rows of the Ollama Send oracle (`benchmarks/generation-send/ollama-oracle.test.ts`), run
// by the TS Lua host as a send runs them: `runTrigger(character, 'start')` over the conversation an active session holds,
// in the Node environment, where Worker is undefined. Named manual triggers use the local Asyncify executor.
const runtime = vi.hoisted(() => ({ session: null as unknown, chat: null as unknown }))

vi.mock('../../src/ts/storage/persistentDataRuntime.svelte', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).persistentRuntimeModule(() => runtime.session as never))
vi.mock('../../src/ts/parser/parser.svelte', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).parserModule())
vi.mock('../../src/ts/globalApi.svelte', () => ({ fetchNative: vi.fn(), readImage: vi.fn() }))
vi.mock('../../src/ts/platform', async () => (await import('../../src/ts/platform.testSupport')).platformModule({ runtime: 'tauri', os: 'windows' }))
vi.mock('../../src/ts/tokenizer', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).tokenizerModule())
vi.mock('../../src/ts/util', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).utilModule())
vi.mock('../../src/ts/storage/database.svelte', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).databaseModule({
    getCurrentChat: vi.fn(() => runtime.chat as never),
}))
vi.mock('../../src/ts/stores.svelte', async () => ({
    ...(await import('../../src/ts/process/tests/scriptingsTestHarness')).storesModule(),
    alertStore: (await import('../../src/ts/alertQueue')).createAlertQueue({ type: 'none', msg: '' }),
}))
vi.mock('../../src/ts/process/scriptDisplayRefresh', async original => {
    const actual = await original<typeof import('../../src/ts/process/scriptDisplayRefresh')>()
    return { ...actual, requestScriptDisplayRefresh: vi.fn(actual.requestScriptDisplayRefresh), rebuildScriptDisplayRow: vi.fn(actual.rebuildScriptDisplayRow) }
})
vi.mock('../../src/ts/process/modules', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).modulesModule())
vi.mock('../../src/ts/process/files/inlays', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).inlaysModule())
vi.mock('../../src/ts/process/lorebook.svelte', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).lorebookModule())
vi.mock('../../src/ts/process/transformers', async original => ({
    ...await original<typeof import('../../src/ts/process/transformers')>(),
    runEmbedding: vi.fn(),
}))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(),
    invoke: async (command: string) => {
        if (command === 'tokenize_batch') throw new Error('Native tokenizer unavailable')
        // A cold native cache. The frame starts with the little-endian byte length of its JSON header.
        if (command === 'pds_read_hypa_embeddings') return Uint8Array.of(2, 0, 0, 0, 123, 125)
        if (command !== 'pds_write_hypa_embeddings') throw new Error(`Unexpected command: ${command}`)
    },
}))
vi.mock('../../src/ts/process/request/request', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).requestModule())
vi.mock('../../src/ts/process/stableDiff', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).stableDiffModule())
vi.mock('../../src/ts/process/command', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).commandModule())

const settle = {
    generator: import.meta.url,
    tsSources: ['src/ts/process/triggers.ts', 'src/ts/process/scriptings.ts', 'src/ts/process/luaCodeWrapper.ts', 'src/ts/process/luaRuntime.ts',
        'src/ts/process/luaLocalOutputExecutor.ts', 'src/ts/process/luaAsyncifyModule.ts', 'src/ts/process/luaAsyncifyRuntime.ts',
        'public/lua/json.lua', 'src/ts/process/scriptConversationAccess.ts', 'src/ts/storage/activeConversationSession.ts',
        'src/ts/parser/parser.svelte.ts', 'src/ts/parser/chatVar.svelte.ts', 'src/ts/util.ts', 'src/ts/process/moduleSelection.ts'],
}

type Tagged = ['undefined'] | ['null'] | ['bool', boolean] | ['number', string] | ['string', string] | ['array', Tagged[]] | ['object', [string, Tagged][]]
type Row = { role: string; data: string; chatId: string; [field: string]: unknown }
type Trigger = { effect?: { type: string; code?: string }[]; lowLevelAccess?: boolean; [field: string]: unknown }
// `modules` are the selected modules' triggers as `getModuleTriggers` returns them; `request` is the array an `editRequest`
// listener edits after the start trigger ran.
type TriggerCase = OracleCase & {
    images?: (string | false)[]
    records?: {
        character: { name: string; desc: string; firstMessage: string; backgroundHTML?: string }
        localLore: unknown[]
    }
    triggers: Trigger[]; lowLevelAccess: boolean; modules: Trigger[]; rows: Row[]; scriptstate: Record<string, unknown>; note: string
    request?: { role: string; content: string }[]
}
const byUnits = (left: string, right: string) => left < right ? -1 : left > right ? 1 : 0
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/

// Lua `pairs` order decides key order after a run, so objects compare with sorted keys.
function tag(value: unknown): Tagged {
    if (value === undefined) return ['undefined']
    if (value === null) return ['null']
    if (typeof value === 'boolean') return ['bool', value]
    if (typeof value === 'number') return ['number', Object.is(value, -0) ? '-0' : String(value)]
    if (typeof value === 'string') return ['string', value]
    if (Array.isArray(value)) return ['array', value.map(tag)]
    if (typeof value === 'object') return ['object', Object.keys(value).sort(byUnits).map(key => [key, tag((value as Record<string, unknown>)[key])])]
    throw new Error(`untaggable ${typeof value}`)
}

// A message as `[role, data, id, other fields]`: an id the case's rows held is kept, a version 4 UUID they did not hold is
// new (`addChat`, `insertChat`, `setFullChatMain`).
function message(row: Record<string, unknown>, ids: Set<unknown>) {
    const id = row.chatId
    const idTag = ids.has(id) ? ['kept', id] : typeof id === 'string' && uuid.test(id) ? ['new'] : ['other', tag(id)]
    const extra = Object.keys(row).filter(key => !['role', 'data', 'chatId'].includes(key)).sort(byUnits)
    return [tag(row.role), tag(row.data), idTag, extra.map(key => [key, tag(row[key])])]
}

// What the run left in the conversation the session holds: variables with sorted keys, the author note and the history.
function conversation(chat: { scriptstate: Record<string, unknown>; note?: unknown; message: Row[] }, ids: Set<unknown>) {
    return { scriptstate: Object.keys(chat.scriptstate).sort(byUnits).map(key => [key, tag(chat.scriptstate[key])]),
        note: tag(chat.note), messages: chat.message.map(row => message(row, ids)) }
}

// The canonical PromptMessage order (crates/core/ir/src/chat.rs `PromptMessage::to_value`), other keys sorted.
const promptFields = ['role', 'content', 'name', 'memo', 'attr', 'multimodals', 'thoughts', 'removable', 'cachePoint']
function canonicalRequest(value: unknown): Tagged {
    if (!Array.isArray(value)) return tag(value)
    return ['array', value.map(entry => {
        if (typeof entry !== 'object' || entry === null || Array.isArray(entry)) return tag(entry)
        const record = entry as Record<string, unknown>
        const known = promptFields.filter(key => key in record && record[key] !== undefined
            && !(key === 'multimodals' && Array.isArray(record[key]) && (record[key] as unknown[]).length === 0))
        const extra = Object.keys(record).filter(key => !promptFields.includes(key)).sort(byUnits)
        return ['object', [...known, ...extra].map(key => [key, tag(record[key])])] as Tagged
    })]
}

let scriptings: typeof import('../../src/ts/process/scriptings')
let triggers: typeof import('../../src/ts/process/triggers')

beforeAll(async () => {
    vi.stubGlobal('Image', class { src = '' })
    const fetch = globalThis.fetch
    const wasm = createRequire(import.meta.url).resolve('wasmoon/dist/glue.wasm')
    vi.stubGlobal('fetch', async (input: RequestInfo | URL, init?: RequestInit) => {
        if (input === wasm && init?.credentials === 'same-origin' && !init.method) {
            return new Response(new Uint8Array(readFileSync(wasm)), { headers: { 'Content-Type': 'application/wasm' } })
        }
        return luaAssetResponse(input) ?? fetch(input, init)
    })
    // Trigger effects and the Lua host parse CBS with the product parser and read key-value defaults with the product helper.
    vi.doMock('@tauri-apps/api/webviewWindow', () => ({ getCurrentWebviewWindow: () => null }))
    vi.doMock('dompurify', async () => {
        const { Window } = await import('happy-dom')
        const { default: createDOMPurify } = await vi.importActual<typeof import('dompurify')>('dompurify')
        return { default: createDOMPurify(new Window() as unknown as Parameters<typeof createDOMPurify>[0]) }
    })
    const util = await vi.importActual<typeof import('../../src/ts/util')>('../../src/ts/util')
    vi.mocked(parseKeyValue).mockImplementation(util.parseKeyValue)
    vi.mocked(getPersonaPrompt).mockImplementation(util.getPersonaPrompt)
    const parser = await vi.importActual<typeof import('../../src/ts/parser/parser.svelte')>('../../src/ts/parser/parser.svelte')
    const tokenizer = await vi.importActual<typeof import('../../src/ts/tokenizer')>('../../src/ts/tokenizer')
    vi.mocked(tokenize).mockImplementation(tokenizer.tokenize)
    vi.mocked(hasher).mockImplementation(parser.hasher)
    vi.mocked(risuChatParser).mockImplementation(parser.risuChatParser)
    // The Send rows' characters, conversations and modules hold no lorebook.
    vi.mocked(loadLoreBookV3PromptFromCompatibilitySnapshot).mockResolvedValue({ actives: [] } as never)
    scriptings = await import('../../src/ts/process/scriptings')
    triggers = await import('../../src/ts/process/triggers')
})

function startConversation(entry: TriggerCase) {
    const chat = { id: `lua-trigger-chat-${entry.id}`, message: structuredClone(entry.rows), scriptstate: structuredClone(entry.scriptstate),
        note: entry.note, localLore: structuredClone(entry.records?.localLore ?? []) }
    const char = { type: 'character', chaId: `lua-trigger-${entry.id}`, name: 'Synthetic character', chatPage: 0, chats: [chat],
        triggerscript: structuredClone(entry.triggers), lowLevelAccess: entry.lowLevelAccess, defaultVariables: '', globalLore: [],
        alternateGreetings: [], ...entry.records?.character }
    const database = { characters: [char], templateDefaultVariables: '' }
    DBState.db = database as never
    vi.mocked(getDatabase).mockReturnValue(database as never)
    vi.mocked(getModuleTriggers).mockReturnValue(structuredClone(entry.modules) as never)
    runtime.chat = chat
    runtime.session = new ActiveConversationSession({ characterId: char.chaId, conversationId: chat.id, conversation: chat as never, storeRevision: 1 })
    return { char, chat }
}

it('runs the start triggers of the Lua Send rows through the TS Lua host', async () => {
    const set = readOracleCases<TriggerCase>('lua', 'trigger')
    expect(set.cases, 'mirrored Lua Send cases').toEqual(JSON.parse(JSON.stringify(readMirroredLuaTriggerCases())))
    const errors = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    const logs = vi.spyOn(console, 'log').mockImplementation(() => undefined)
    const results: unknown[] = []
    try {
        for (const entry of set.cases) {
            expect([...entry.triggers, ...entry.modules].some(trigger => trigger.effect?.some(effect => effect.type === 'triggerlua')), entry.id).toBe(true)

            const { char, chat } = startConversation(entry)
            const ids = new Set<unknown>(entry.rows.map(message => message.chatId))
            const result: Record<string, unknown> = {}
            const calls: unknown[] = []
            const images = [...entry.images ?? []]
            vi.mocked(generateAIImage).mockImplementation(async (prompt, owner, negative, mode, options) => {
                expect(owner.chaId).toBe(char.chaId)
                expect(mode).toBe('inlay')
                calls.push(['image', prompt, negative, options?.orientation ?? null])
                const answer = images.shift()
                if (answer === undefined) throw new Error('unexpected image request')
                return answer && 'data:image/png;base64,' + answer
            })
            vi.mocked(writeInlayImage).mockImplementation(async image => image.src.split(',')[1])
            try {
                // The send's start trigger: it owns the conversation access, commits it when the run ends, and commits
                // variables and the author note without messages when the run throws.
                errors.mockClear()
                let start: { threw: boolean; stopSending: boolean }
                try {
                    const outcome = await triggers.runTrigger(char as never, 'start', { chat: chat as never })
                    start = { threw: false, stopSending: outcome?.stopSending ?? false }
                } catch {
                    start = { threw: true, stopSending: false }
                }
                // `errors` counts what the host logged and continued past, such as a Lua runtime error.
                expect(images, entry.id).toEqual([])
                if (calls.length) result.images = calls
                if (entry.records) expect(start.threw, entry.id).toBe(false)
                result.start = { ...start, errors: errors.mock.calls.length, ...conversation(chat, ids),
                    ...(entry.records ? { records: tag({ name: char.name, desc: char.desc, firstMessage: char.firstMessage,
                        backgroundHTML: char.backgroundHTML, localLore: chat.localLore }) } : {}) }
                if (entry.request) {
                    errors.mockClear()
                    const data = await scriptings.runLuaEditTrigger(char as never, 'editRequest', structuredClone(entry.request) as never)
                    result.editRequest = { data: canonicalRequest(data), errors: errors.mock.calls.length, ...conversation(chat, ids) }
                }
            } finally {
                runtime.session = null
                runtime.chat = null
            }
            results.push(result)
        }
    } finally {
        errors.mockRestore()
        logs.mockRestore()
    }
    expect(settleOracle(set, results, settle)).toMatch(/written|matched/)
}, 60000)

type RedrawCase = OracleCase & { mode: 'start' | 'output' | 'editOutput'; triggers: Trigger[] }

it('records what the scripts of a send ask the page to draw again and what they store', async () => {
    const set = readOracleCases<RedrawCase>('lua', 'redraws')
    const errors = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    const logs = vi.spyOn(console, 'log').mockImplementation(() => undefined)
    const results: unknown[] = []
    const redraws: (number | string | null)[] = []
    // A refresh of the rows that read a changed variable is not a request of the script.
    vi.mocked(requestScriptDisplayRefresh).mockImplementation(request => { if ('all' in request) redraws.push(null) })
    vi.mocked(rebuildScriptDisplayRow).mockImplementation(index => { redraws.push(index) })
    try {
        for (const entry of set.cases) {
            const reply = { role: 'char', data: 'Reply.', chatId: 'message-d' }
            const { char, chat } = startConversation({ id: entry.id, triggers: entry.triggers, lowLevelAccess: false, modules: [],
                rows: [{ role: 'user', data: 'First question.', chatId: 'message-a' }, { role: 'char', data: 'First answer.', chatId: 'message-b' },
                    { role: 'user', data: 'Second question.', chatId: 'message-c' }, ...(entry.mode === 'start' ? [] : [reply])],
                scriptstate: {}, note: '' })
            redraws.length = 0
            try {
                if (entry.mode === 'editOutput') {
                    chat.message.at(-1)!.data = await scriptings.runLuaEditTrigger(char as never, 'editOutput', reply.data, { index: 3 })
                } else await triggers.runTrigger(char as never, entry.mode, { chat: chat as never })
            } finally {
                runtime.session = null
                runtime.chat = null
            }
            results.push({ redraws: [...redraws], scriptstate: chat.scriptstate, messages: chat.message.map(row => row.data) })
        }
    } finally {
        errors.mockRestore()
        logs.mockRestore()
        vi.mocked(requestScriptDisplayRefresh).mockReset()
        vi.mocked(rebuildScriptDisplayRow).mockReset()
    }
    expect(settleOracle(set, results, { ...settle, tsSources: [...settle.tsSources, 'src/ts/process/scriptDisplayRefresh.ts'] })).toMatch(/written|matched/)
})

type ModelReply = { text: string } | { fail: string } | { throw: string } | { stream: string[] }
type ModelCase = OracleCase & {
    mode: 'start' | 'output' | 'editOutput'; triggers: Trigger[]; lowLevelAccess?: boolean; replies: ModelReply[]
    inlays?: Record<string, { type: 'image'; data: string; width: number; height: number }>
}

it('records the model requests of the scripts of a send and what they make of the replies', async () => {
    const set = readOracleCases<ModelCase>('lua', 'models')
    const errors = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    const logs = vi.spyOn(console, 'log').mockImplementation(() => undefined)
    const results: unknown[] = []
    try {
        for (const entry of set.cases) {
            const reply = { role: 'char', data: 'Reply.', chatId: 'message-d' }
            const { char, chat } = startConversation({ id: entry.id, triggers: entry.triggers, lowLevelAccess: entry.lowLevelAccess ?? true, modules: [],
                rows: [{ role: 'user', data: 'First question.', chatId: 'message-a' }, ...(entry.mode === 'start' ? [] : [reply])], scriptstate: {}, note: '' })
            const replies = [...entry.replies]
            const requests: unknown[] = []
            vi.mocked(getInlayAsset).mockImplementation(async id => (entry.inlays?.[id] ?? null) as never)
            vi.mocked(requestChatData).mockImplementation(async (request, mode) => {
                requests.push({ mode, streaming: [request.useStreaming ?? false, request.forceStreaming ?? false], messages: JSON.parse(JSON.stringify(request.formated)) })
                const answer = replies.shift()
                if (!answer) throw new Error('Unexpected model request')
                if ('throw' in answer) throw new Error(answer.throw)
                if ('fail' in answer) return { type: 'fail', result: answer.fail }
                if ('text' in answer) return { type: 'success', result: answer.text }
                return { type: 'streaming', result: new ReadableStream({ start(controller) {
                    for (const text of answer.stream) controller.enqueue({ '0': text })
                    controller.close()
                } }) }
            })
            try {
                if (entry.mode === 'editOutput') {
                    chat.message.at(-1)!.data = await scriptings.runLuaEditTrigger(char as never, 'editOutput', reply.data, { index: 1 })
                } else await triggers.runTrigger(char as never, entry.mode, { chat: chat as never })
            } finally {
                runtime.session = null
                runtime.chat = null
            }
            expect(replies, entry.id).toEqual([])
            results.push({ requests, scriptstate: chat.scriptstate, messages: chat.message.map(row => row.data) })
        }
    } finally {
        errors.mockRestore()
        logs.mockRestore()
        vi.mocked(getInlayAsset).mockReset()
        vi.mocked(requestChatData).mockReset()
    }
    expect(settleOracle(set, results, { ...settle, tsSources: [...settle.tsSources, 'src/ts/process/outputScriptConversation.ts'] })).toMatch(/written|matched/)
})

type HostOptionCase = OracleCase & { code: string; lowLevelAccess: boolean; answers: (string | false | { throw: string })[] }

it('records the default of a dialog and the options of an image that an output handler gives', async () => {
    const set = readOracleCases<HostOptionCase>('lua', 'host-options')
    const errors = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    const logs = vi.spyOn(console, 'log').mockImplementation(() => undefined)
    const results: unknown[] = []
    try {
        for (const entry of set.cases) {
            const { char, chat } = startConversation({ id: entry.id, lowLevelAccess: entry.lowLevelAccess, modules: [], scriptstate: {}, note: '',
                rows: [{ role: 'user', data: 'Question.', chatId: 'message-a' }, { role: 'char', data: 'Reply.', chatId: 'message-b' }],
                triggers: [{ type: 'output', comment: '', conditions: [], effect: [{ type: 'triggerlua', code: entry.code }] }] })
            const answers = [...entry.answers]
            const calls: unknown[] = []
            // What a provider and the inlay store read of the options.
            vi.mocked(generateAIImage).mockImplementation(async (prompt, _owner, negative, mode, options) => {
                expect(mode).toBe('inlay')
                const characters = Array.isArray(options?.characters) && options.characters.length > 0
                    ? options.characters.map(character => Object.fromEntries((['prompt', 'negative', 'x', 'y'] as const)
                        .filter(key => character[key] !== undefined).map(key => [key, character[key]]))) : null
                calls.push({ kind: 'image', prompt, negative, orientation: options?.orientation ?? null, characters,
                    use_coords: typeof options?.use_coords === 'boolean' ? options.use_coords : null, name: null })
                const answer = answers.shift()
                if (answer === undefined) throw new Error('unexpected image request')
                if (typeof answer === 'object') throw new Error(answer.throw)
                return answer && 'data:image/png;base64,' + answer
            })
            vi.mocked(writeInlayImage).mockImplementation(async (image, options) => {
                Object.assign(calls.at(-1)!, { name: options?.name ?? null })
                return image.src.split(',')[1]
            })
            const unsubscribe = alertStore.subscribe(({ type, msg, defaultValue }) => {
                if (type === 'none') return
                calls.push({ kind: type, msg, default: String(defaultValue) })
                const answer = answers.shift()
                alertStore.set({ type: 'none', msg: typeof answer === 'string' ? answer : '' })
                if (type !== 'input' || typeof answer !== 'string') throw new Error('Unexpected dialog')
            })
            try {
                await triggers.runTrigger(char as never, 'output', { chat: chat as never })
                await alertStore.idle()
                expect(answers, entry.id).toEqual([])
                expect(chat.scriptstate.$result, entry.id).toBeTypeOf('string')
                results.push({ calls, result: chat.scriptstate.$result })
            } finally {
                unsubscribe()
                runtime.session = null
                runtime.chat = null
            }
        }
    } finally {
        errors.mockRestore()
        logs.mockRestore()
        vi.mocked(generateAIImage).mockReset()
        vi.mocked(writeInlayImage).mockReset()
    }
    expect(settleOracle(set, results, { ...settle, tsSources: [...settle.tsSources, 'src/ts/process/naiCharacterPrompts.ts', 'src/ts/alert.ts'] })).toMatch(/written|matched/)
})

type LibraryCase = OracleCase & { timeZone: string; now: number; code: string }

it('records what the standard library gives to scripts in each time zone', async () => {
    const set = readOracleCases<LibraryCase>('lua', 'library')
    const zone = process.env.TZ
    const quiet = [vi.spyOn(console, 'error'), vi.spyOn(console, 'log')].map(spy => spy.mockImplementation(() => undefined))
    const results: unknown[] = []
    try {
        for (const entry of set.cases) {
            process.env.TZ = entry.timeZone
            const now = vi.spyOn(Date, 'now').mockReturnValue(entry.now)
            const code = `function onStart(id) setChatVar(id, 'result', (function() ${entry.code} end)()) end`
            const { char, chat } = startConversation({ id: entry.id, triggers: [{ comment: '', type: 'start', conditions: [], effect: [{ type: 'triggerlua', code }] }],
                lowLevelAccess: false, modules: [], rows: [], scriptstate: {}, note: '' })
            try {
                await triggers.runTrigger(char as never, 'start', { chat: chat as never })
                expect(chat.scriptstate.$result, entry.id).toEqual(expect.any(String))
                results.push({ zone: localTimeZone(entry.now), text: chat.scriptstate.$result })
            } finally {
                now.mockRestore()
                runtime.session = null
                runtime.chat = null
            }
        }
    } finally {
        if (zone === undefined) delete process.env.TZ
        else process.env.TZ = zone
        for (const spy of quiet) spy.mockRestore()
    }
    expect(settleOracle(set, results, { ...settle, tsSources: [...settle.tsSources, 'src/ts/process/localTimeZone.ts'] })).toMatch(/written|matched/)
})

type InteractionCase = OracleCase & {
    code: string; lowLevelAccess: boolean; answers: (string | boolean)[]; embeddings?: number[][][]; aiModel?: string
}

it('records Lua interaction requests and typed replies through the alert queue and HypaProcesser', async () => {
    const set = readOracleCases<InteractionCase>('lua', 'interactions')
    const results: unknown[] = []
    const errors = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    const logs = vi.spyOn(console, 'log').mockImplementation(() => undefined)
    try {
        for (const entry of set.cases) {
            const { char, chat } = startConversation({
                id: entry.id, lowLevelAccess: entry.lowLevelAccess, modules: [], scriptstate: {}, note: '',
                rows: [{ role: 'user', data: 'hello', chatId: 'message' }],
                triggers: [{ type: 'start', comment: '', conditions: [], effect: [{ type: 'triggerlua', code: entry.code }] }],
            })
            if (entry.aiModel) getDatabase().aiModel = entry.aiModel
            const answers = [...entry.answers]
            const embeddings = [...entry.embeddings ?? []]
            const hosts: [string, string | string[]][] = []
            vi.mocked(runEmbedding).mockImplementation(async texts => {
                hosts.push(['embed', [...texts]])
                const vectors = embeddings.shift()
                if (!vectors || vectors.length !== texts.length) throw new Error('Unexpected embedding request')
                return vectors.map(vector => Float32Array.from(vector))
            })
            const unsubscribe = alertStore.subscribe(({ type, msg }) => {
                if (type === 'none') return
                const name = { normal: 'alertNormal', error: 'alertError', input: 'alertInput', select: 'alertSelect', ask: 'alertConfirm' }
                if (!(type in name)) {
                    alertStore.set({ type: 'none', msg: '' })
                    throw new Error(`Unexpected alert: ${type}`)
                }
                hosts.push([name[type as keyof typeof name], type === 'select' ? msg.split('||') : msg])
                const answer = type === 'normal' || type === 'error' ? '' : answers.shift()
                alertStore.set({ type: 'none', msg: typeof answer === 'boolean' ? (answer ? 'yes' : 'no') : answer ?? '' })
                if (answer === undefined) throw new Error('Unexpected dialog')
            })
            try {
                errors.mockClear()
                await triggers.runTrigger(char as never, 'start', { chat: chat as never })
                await alertStore.idle()
                expect(answers, entry.id).toEqual([])
                expect(embeddings, entry.id).toEqual([])
                // alertError logs the message itself. Other errors are reported by the script host.
                const notices = hosts.filter(([name]) => name === 'alertError').map(([, text]) => text)
                const failures = errors.mock.calls.filter(([error]) => !notices.includes(error))
                expect(failures, entry.id).toEqual([])
                expect(chat.scriptstate.$result, entry.id).toBeTypeOf('string')
                results.push({ hosts, result: chat.scriptstate.$result, errors: failures.length })
            } finally {
                unsubscribe()
                runtime.session = null
                runtime.chat = null
            }
        }
    } finally {
        errors.mockRestore()
        logs.mockRestore()
    }
    expect(settleOracle(set, results, {
        generator: import.meta.url,
        tsSources: ['src/ts/process/triggers.ts', 'src/ts/process/scriptings.ts', 'src/ts/process/luaCodeWrapper.ts',
            'src/ts/process/luaRuntime.ts', 'src/ts/process/scriptConversationAccess.ts', 'src/ts/storage/activeConversationSession.ts',
            'src/ts/parser/parser.svelte.ts', 'src/ts/alert.ts', 'src/ts/alertQueue.ts', 'src/ts/process/memory/hypamemory.ts',
            'src/ts/process/memory/hypaCacheKey.ts', 'src/ts/storage/hypaEmbeddingCache.ts', 'src/ts/tokenizer.ts', 'src/ts/model/modellist.ts',
            'src/ts/model/providers/openai.ts'],
    })).toMatch(/written|matched/)
})
