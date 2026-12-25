// @vitest-environment node
import { readFile } from 'node:fs/promises'
import { resolve } from 'node:path'
import { beforeAll, expect, it, vi } from 'vitest'
import type { Chat, Message, character } from '../../src/ts/storage/database.svelte'
import { DBState } from '../../src/ts/stores.svelte'
import { planHistoryWindowHypaV3, selectHistoryWindow, type HistoryWindowReader } from '../../src/ts/process/historyWindowSelection'
import { planSummaryAwarePromptMetadata } from '../../src/ts/process/summaryAwarePromptHistory'
import type { ConversationMessageMetadata } from '../../src/ts/storage/persistentDataStore'
import { admitHistoryWindow } from '../../src/ts/process/historyWindowGeneration'
import {
    attachHistoryWindow,
    getHistoryMessage,
    getHistoryMessageAt,
    sliceHistory,
    toHistorySpliceIndex,
} from '../../src/ts/process/historyWindowIndex'
import { openHistoryWindowCopy, writeHistoryWindowChat } from '../../src/ts/process/historyWindowWrite'
import { createStoreHistoryWindow, historyMessages } from '../../src/ts/process/tests/historyWindowTestUtils'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

// The edit set runs the Lua chat APIs and block triggers on a window chat. Edit listeners run in the node environment,
// where Worker is undefined, so scriptings.ts uses its main-thread Wasmoon engine; no conversation session is active,
// so both reach the window chat they are handed. The parser passes text through, so a trigger reads its effect fields
// as written.
vi.mock('../../src/ts/storage/persistentDataRuntime.svelte', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).persistentRuntimeModule())
vi.mock('../../src/ts/parser/parser.svelte', async () => (await import('../../src/ts/parser/parser.testSupport')).parserStubModule())
vi.mock('../../src/ts/alert', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).alertModule())
vi.mock('../../src/ts/globalApi.svelte', () => ({ fetchNative: vi.fn(), readImage: vi.fn() }))
vi.mock('../../src/ts/platform', async () => (await import('../../src/ts/platform.testSupport')).platformModule({ runtime: 'tauri', os: 'windows' }))
vi.mock('../../src/ts/tokenizer', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).tokenizerModule())
vi.mock('../../src/ts/util', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).utilModule())
vi.mock('../../src/ts/storage/database.svelte', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).databaseModule({
    getCurrentChat: vi.fn(() => ({ id: 'conversation-1', message: [] })),
}))
vi.mock('../../src/ts/stores.svelte', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).storesModule())
vi.mock('../../src/ts/process/modules', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).modulesModule())
vi.mock('../../src/ts/process/files/inlays', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).inlaysModule())
vi.mock('../../src/ts/process/lorebook.svelte', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).lorebookModule())
vi.mock('../../src/ts/process/memory/hypamemory', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).hypamemoryModule())
vi.mock('../../src/ts/process/request/request', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).requestModule())
vi.mock('../../src/ts/process/stableDiff', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).stableDiffModule())
vi.mock('../../src/ts/process/command', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).commandModule())

const generator = import.meta.url
const windowIndex = 'src/ts/process/historyWindowIndex.ts'

// ["undefined"], ["null"], ["bool", b], ["number", repr], ["string", s], ["array", items], ["object", [key, value][]]
type Tagged = ['undefined'] | ['null'] | ['bool', boolean] | ['number', string] | ['string', string] | ['array', Tagged[]] | ['object', [string, Tagged][]]
const number = (repr: string) => repr === '-0' ? -0 : Number(repr)
const repr = (value: number) => Object.is(value, -0) ? '-0' : String(value)
function decode(value: Tagged): unknown {
    switch (value[0]) {
        case 'undefined': return undefined
        case 'null': return null
        case 'bool': return value[1]
        case 'number': return number(value[1])
        case 'string': return value[1]
        case 'array': return value[1].map(decode)
        case 'object': return Object.fromEntries(value[1].map(([key, item]) => [key, decode(item)]))
    }
}

type SelectionCase = OracleCase & {
    maxContext: string; multiplier: string; minimumMessages: string; extendTo: number | null
    tokens: number[]; emptyTokens: number; disabled: [number, Tagged][]; data: [number, Tagged][]
}

it('selects the window that selectHistoryWindow selects', async () => {
    const set = readOracleCases<SelectionCase>('history-window', 'selection')
    const results = []
    for (const entry of set.cases) {
        const records: Record<string, unknown>[] = entry.tokens.map((_, index) => ({
            role: index % 2 ? 'char' : 'user', data: `r${index}`, chatId: `id-${index}`,
        }))
        for (const [index, value] of entry.data) {
            if (value[0] === 'undefined') delete records[index].data
            else records[index].data = decode(value)
        }
        for (const [index, value] of entry.disabled) records[index].disabled = decode(value)
        const rows = records as unknown as Message[]
        const reads: [number, number][] = []
        const reader: HistoryWindowReader = {
            totalMessages: rows.length,
            async read(startIndex, limit) {
                reads.push([startIndex, limit])
                return rows.slice(startIndex, startIndex + limit)
            },
        }
        const counted: string[] = []
        let tokens = 0
        const countTokens = async (text: string) => {
            const match = /^r(\d+)$/.exec(text)
            const count = match ? entry.tokens[Number(match[1])] : entry.emptyTokens
            counted.push(text)
            tokens += count
            return count
        }
        // The budget as prepareGenerationHistoryWindow computes it.
        const tokenBudget = number(entry.maxContext) * number(entry.multiplier)
        const selection = await selectHistoryWindow({
            reader, tokenBudget, countTokens, minimumMessages: number(entry.minimumMessages), extendTo: entry.extendTo,
        })
        expect(selection.messages.every((message, index) => message === rows[selection.start + index])).toBe(true)
        expect(selection.messages.length).toBe(rows.length - selection.start)
        results.push({
            start: selection.start, endedAtAllBefore: selection.endedAtAllBefore, totalMessages: selection.totalMessages,
            counted, tokens, reads, bodyRows: selection.bodyRows, bodyPages: selection.bodyPages,
        })
    }
    const pinned = (id: string) => results[set.cases.findIndex((entry) => entry.id === id)]
    expect(pinned('budget-met-exactly').start).toBe(37)
    expect(pinned('multiplier-fraction-above').start).toBe(9)
    expect(pinned('extend-crosses-marker')).toMatchObject({ start: 60, endedAtAllBefore: true })
    expect(settleOracle(set, results, { generator, tsSources: ['src/ts/process/historyWindowSelection.ts'] })).toMatch(/written|matched/)
})

type SummariesCase = OracleCase & { messages: (string | [string, true | 'allBefore'])[]; summaries: string[][]; preserve: boolean }

it('reaches the summarized message that the summary plans reach', () => {
    const set = readOracleCases<SummariesCase>('history-window', 'summaries')
    const results = set.cases.map((entry) => {
        const messages = entry.messages.map((row, index) => ({
            index, chatId: typeof row === 'string' ? row : row[0], ...(typeof row === 'string' ? {} : { disabled: row[1] }), parserInert: true,
        })) as unknown as ConversationMessageMetadata[]
        const conversation = { hypaV3Data: { summaries: entry.summaries.map(chatMemos => ({ text: 'Stored.', chatMemos, isImportant: false })) } } as unknown as Chat
        const decision = planSummaryAwarePromptMetadata(conversation, messages, entry.preserve)
        return {
            ...planHistoryWindowHypaV3(conversation, messages, entry.preserve),
            tail: decision.route === 'summary-aware' ? [decision.plan.bodyStartIndex, decision.plan.boundaryMemo] : null,
        }
    })
    expect(results[set.cases.findIndex((entry) => entry.id === 'later-summaries-deleted')]).toMatchObject({ extendTo: 1, tail: [2, 'b'] })
    expect(settleOracle(set, results, { generator, tsSources: [
        'src/ts/process/historyWindowSelection.ts', 'src/ts/process/summaryAwarePromptHistory.ts',
    ] })).toMatch(/written|matched/)
})

type ModeCase = OracleCase & {
    requested: boolean; enabled: boolean; maxContext: string; supaMemory: boolean; supaModelType: Tagged
    hanuraiEnable: boolean; hypav2: boolean; hypaV3: boolean
}

it('admits the window mode that admitHistoryWindow admits', () => {
    const set = readOracleCases<ModeCase>('history-window', 'mode')
    const results = set.cases.map((entry) => admitHistoryWindow({
        requested: entry.requested, enabled: entry.enabled, maxContext: number(entry.maxContext), supaMemory: entry.supaMemory,
        supaModelType: decode(entry.supaModelType) as string, hanuraiEnable: entry.hanuraiEnable, hypav2: entry.hypav2,
        hypaV3: entry.hypaV3,
    }))
    expect(new Set(results)).toEqual(new Set([null, 'none', 'hypaV3']))
    expect(settleOracle(set, results, { generator, tsSources: ['src/ts/process/historyWindowGeneration.ts'] })).toMatch(/written|matched/)
})

type IndexCase = OracleCase & { start: number; length: number; indices: string[]; slices: [string | null, string | null][] }

it('maps indices the way the historyWindowIndex helpers map them', () => {
    const set = readOracleCases<IndexCase>('history-window', 'index')
    const results = set.cases.map((entry) => {
        const chat = { id: 'conversation-1', message: historyMessages(entry.length, entry.start) } as Chat
        attachHistoryWindow(chat, entry.start)
        const position = (message: Message | undefined) => message === undefined ? null : chat.message.indexOf(message)
        const indices = entry.indices.map((text) => {
            const index = number(text)
            const splice = toHistorySpliceIndex(chat, index)
            return [position(getHistoryMessageAt(chat, index)), position(getHistoryMessage(chat, index)),
                splice === null ? null : repr(splice)]
        })
        const slices = entry.slices.map(([from, to]) => {
            const kept = sliceHistory(chat, from === null ? undefined : number(from), to === null ? undefined : number(to)).map(position)
            if (kept.some((at, offset) => at !== kept[0]! + offset)) throw new Error(`${entry.id}: a slice that is not contiguous`)
            return kept.length === 0 ? null : [kept[0], kept[0]! + kept.length]
        })
        return { indices, slices }
    })
    expect(results[set.cases.findIndex((entry) => entry.id === 'window-6-4')].indices[0]).toEqual([null, null, null])
    expect(settleOracle(set, results, { generator, tsSources: [windowIndex] })).toMatch(/written|matched/)
})

type Op = [string, ...(string | null)[]]
type EditCase = OracleCase & { site: 'lua' | 'trigger'; total: number; start: number; ops: Op[]; expect?: Record<string, string> }

let scriptings: typeof import('../../src/ts/process/scriptings')
let triggers: typeof import('../../src/ts/process/triggers')

beforeAll(async () => {
    const jsonLuaSource = await readFile(resolve(process.cwd(), 'public/lua/json.lua'), 'utf8')
    vi.stubGlobal('fetch', vi.fn(async () => new Response(jsonLuaSource, { status: 200 })))
    scriptings = await import('../../src/ts/process/scriptings')
    triggers = await import('../../src/ts/process/triggers')
})

// A Lua number literal whose JS value is the repr's number.
function luaNumber(text: string) {
    if (text === 'NaN') return '(0/0)'
    if (text === 'Infinity') return 'math.huge'
    if (text === '-Infinity') return '(-math.huge)'
    if (text === '-0') return '(-0.0)'
    if (!Number.isFinite(Number(text))) throw new Error(`no Lua literal for ${text}`)
    return `(${text})`
}
const luaArgument = (value: string | null) => value === null ? 'nil' : luaNumber(value)
const luaString = (value: string | null) => JSON.stringify(value ?? '')

function luaBody(ops: Op[]) {
    return ops.map(([name, ...args]) => {
        switch (name) {
            case 'setChat': case 'setChatRole': return `${name}(id, ${luaArgument(args[0])}, ${luaString(args[1])})`
            case 'cutChat': {
                const end = args[1] === null ? '' : args[1] === 'nil' ? ', nil' : `, ${luaNumber(args[1])}`
                return `cutChat(id, ${luaArgument(args[0])}${end})`
            }
            case 'removeChat': return `removeChat(id, ${luaArgument(args[0])})`
            case 'insertChat': return `insertChat(id, ${luaArgument(args[0])}, ${luaString(args[1])}, ${luaString(args[2])})`
            case 'addChat': return `addChat(id, ${luaString(args[0])}, ${luaString(args[1])})`
            default: throw new Error(`unknown Lua op ${name}`)
        }
    }).join('\n')
}

function triggerEffects(ops: Op[]) {
    return ops.map(([name, ...args]) => {
        switch (name) {
            case 'cutchat': return { type: 'cutchat', start: args[0], end: args[1] }
            case 'modifychat': return { type: 'modifychat', index: args[0], value: args[1] }
            default: throw new Error(`unknown trigger op ${name}`)
        }
    })
}

const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/

it('applies window edits the way the Lua and trigger edit sites apply them', async () => {
    const set = readOracleCases<EditCase>('history-window', 'edits')
    const results = []
    for (const entry of set.cases) {
        const store = historyMessages(entry.total)
        const ids = new Set(store.map((message) => message.chatId))
        const { chat, controller } = createStoreHistoryWindow(store, entry.start)
        let committed: boolean
        if (entry.site === 'lua') {
            const copy = openHistoryWindowCopy(controller)
            await scriptings.runScripted(`
                listenEdit('editInput', function(id, value, meta)
                    ${luaBody(entry.ops)}
                    return value
                end)
            `, { char: { chaId: `history-window-${entry.id}` } as never, chat: copy.chat, data: 'input', mode: 'editInput' })
            committed = copy.commit()
        } else {
            const char = {
                type: 'character', chaId: `history-window-${entry.id}`, name: 'Character', chatPage: 0, chats: [chat],
                triggerscript: [{ comment: 'window', type: 'start', conditions: [], effect: triggerEffects(entry.ops) }],
                customscript: [], defaultVariables: '', firstMessage: 'first', alternateGreetings: [], lowLevelAccess: false,
            } as unknown as character
            DBState.db = { characters: [char], templateDefaultVariables: '' } as never
            const result = await triggers.runTrigger(char, 'start', { chat })
            committed = result ? writeHistoryWindowChat(controller, result.chat) : false
        }
        expect(store.slice(0, entry.start)).toEqual(historyMessages(entry.start))
        for (const [index, data] of Object.entries(entry.expect ?? {})) expect(store[Number(index)]?.data, `${entry.id} ${index}`).toBe(data)
        results.push({
            committed,
            rows: store.map((message) => [message.role, message.data,
                ids.has(message.chatId) ? message.chatId : uuid.test(message.chatId ?? '') ? 'new' : 'other']),
        })
    }
    expect(settleOracle(set, results, {
        generator,
        tsSources: [windowIndex, 'src/ts/process/historyWindowWrite.ts', 'src/ts/process/scriptings.ts', 'src/ts/process/triggers.ts'],
    })).toMatch(/written|matched/)
})
