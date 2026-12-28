import { expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

// This oracle has no mounted UI. Application startup effects remain suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
})

import { createPureCbsCallbacks, makeArray, parseArray } from '../../src/ts/cbsPure'
import { caseUnicode } from '../../src/ts/process/caseUnicode'
import { getModelInfo } from '../../src/ts/model/modellist'
import { normalizeDatabaseDefaults, setDatabaseLite, type Chat, type Database, type Message } from '../../src/ts/storage/database.svelte'
import { createDisplayCbsPlan, DisplayCbsExecutor } from '../../src/ts/process/displayCbsCompiler'
import { DBState, selectedCharID } from '../../src/ts/stores.svelte'
import { get } from 'svelte/store'
import { risuChatParser } from '../../src/ts/parser/parser.svelte'
import { attachHistoryWindow, getHistoryMessageAt, sliceHistory, toHistorySpliceIndex } from '../../src/ts/process/historyWindowIndex'

// Capture metadata for comparing engine tables in this benchmark.
function tailoredCase() {
    const locale = new Intl.DateTimeFormat().resolvedOptions().locale.split('-')[0].toLowerCase()
    return ['az', 'el', 'lt', 'tr'].includes(locale) || 'I'.toLocaleLowerCase() !== 'i' || 'i'.toLocaleUpperCase() !== 'I'
        || 'İ'.toLocaleLowerCase() !== 'i̇' || 'Ì'.toLocaleLowerCase() !== 'ì'
        || 'ά'.toLocaleUpperCase() !== 'Ά' || 'և'.toLocaleUpperCase() !== 'ԵՒ'
}

// The case files come from cbs-host.cases.mjs.
it('records the case mapping of every code point through the CBS case functions', () => {
    const set = readOracleCases<OracleCase>('cbs', 'case-table')
    expect(set.cases.map(entry => entry.id)).toEqual(['all-code-points'])
    const callbacks = createPureCbsCallbacks({ parseArray, makeArray, calcString: () => 0 })
    const functions = { lower: callbacks.lower, upper: callbacks.upper, capitalize: callbacks.capitalize }
    const tables: Record<keyof typeof functions, [number, string][]> = { lower: [], upper: [], capitalize: [] }
    // Runs of code points with one Final_Sigma context class: bit 1 when a capital sigma before the code point stays
    // medial, bit 0 when one after it is final.
    const classes: [number, number, number][] = []
    for (let code = 0; code <= 0x10ffff; code++) {
        // A surrogate code point is its lone unit.
        const text = code >= 0xd800 && code <= 0xdfff ? String.fromCharCode(code) : String.fromCodePoint(code)
        for (const name of Object.keys(functions) as (keyof typeof functions)[]) {
            const mapped = functions[name]([text])
            if (mapped !== text) tables[name].push([code, mapped])
        }
        const sigma = Number(functions.lower(['ΑΣ' + text])[1] === 'σ') * 2
            + Number(functions.lower(['Α' + text + 'Σ']).endsWith('ς'))
        const last = classes.at(-1)
        if (last && last[2] === sigma) last[1] = code
        else classes.push([code, code, sigma])
    }
    const result = { caseUnicode: caseUnicode(), tailoredCase: tailoredCase(), ...tables, classes }
    expect(settleOracle(set, [result], { generator: import.meta.url,
        tsSources: ['src/ts/cbsPure.ts', 'src/ts/process/caseUnicode.ts'] })).toMatch(/written|matched/)
})

type HistoryEdit =
    | { kind: 'setData'; index: number; data: string }
    | { kind: 'setRole' | 'remove'; index: number }
    | { kind: 'insert'; index: number; data: string; chatId: string }
    | { kind: 'append'; data: string; chatId: string }
    | { kind: 'cut'; start: number; end: number }

type HistoryCase = OracleCase & {
    historyStart: number
    characterId: string
    chatId: string
    greeting: string
    messages: Message[]
    source: string
    chatIndex: number
    edits: HistoryEdit[]
}

// Use the same window primitives as the TS script edits, then run the real CBS parser on each resulting chat.
function editHistory(chat: Chat, edit: HistoryEdit) {
    switch (edit.kind) {
        case 'setData': {
            const row = getHistoryMessageAt(chat, edit.index)
            if (row) row.data = edit.data
            return
        }
        case 'setRole': {
            const row = getHistoryMessageAt(chat, edit.index)
            if (row) row.role = 'user'
            return
        }
        case 'remove': {
            const index = toHistorySpliceIndex(chat, edit.index)
            if (index !== null) chat.message.splice(index, 1)
            return
        }
        case 'insert': {
            const index = toHistorySpliceIndex(chat, edit.index)
            if (index !== null) chat.message.splice(index, 0, { role: 'user', data: edit.data, chatId: edit.chatId })
            return
        }
        case 'append':
            chat.message.push({ role: 'char', data: edit.data, chatId: edit.chatId })
            return
        case 'cut':
            chat.message = sliceHistory(chat, edit.start, edit.end)
    }
}

it('records CBS history reads after edits to a windowed chat', () => {
    const set = readOracleCases<HistoryCase>('cbs', 'history-window')
    const results = set.cases.map(entry => {
        const db = normalizeDatabaseDefaults({
            characters: [{ chaId: entry.characterId, name: 'Aria', type: 'character', chatPage: 0, firstMessage: entry.greeting,
                chats: [{ id: entry.chatId, name: 'Chat', note: '', localLore: [], fmIndex: -1, message: structuredClone(entry.messages) }] }],
            botPresets: [], plugins: [], modules: [], enabledModules: [],
        } as unknown as Database)
        const character = db.characters[0]
        const chat = character.chats[0]
        attachHistoryWindow(chat, entry.historyStart)
        const read = () => risuChatParser(entry.source, { db, chara: character, selectedCharID: 0, chatID: entry.chatIndex })
        const outputs = [read()]
        for (const edit of entry.edits) {
            editHistory(chat, edit)
            outputs.push(read())
        }
        return { outputs }
    })
    expect(settleOracle(set, results, { generator: import.meta.url,
        tsSources: ['src/ts/cbs.ts', 'src/ts/parser/parser.svelte.ts', 'src/ts/process/historyWindowIndex.ts', 'src/ts/util.ts'] }))
        .toMatch(/written|matched/)
})

it('records the model record the CBS model readers see for Ollama', () => {
    const set = readOracleCases<OracleCase>('cbs', 'model-info')
    const results = set.cases.map(entry => {
        setDatabaseLite(normalizeDatabaseDefaults({
            aiModel: entry.id, characters: [], botPresets: [], plugins: [], modules: [], enabledModules: [],
        } as unknown as Database))
        return { json: JSON.stringify(getModelInfo(entry.id)) }
    })
    expect(settleOracle(set, results, { generator: import.meta.url, tsSources: ['src/ts/model/modellist.ts'] })).toMatch(/written|matched/)
})

type CalculatorCase = OracleCase & {
    chat: Record<string, string>
    defaults: string
    globals: Record<string, string>
    localGlobals: Record<string, string>
    source: string
}

it('records arithmetic through the main parser and the hostless display compiler', () => {
    const set = readOracleCases<CalculatorCase>('cbs', 'calculator')
    const selected = get(selectedCharID)
    const previousDatabase = DBState.db
    try {
        const results = set.cases.map(entry => {
            const db = normalizeDatabaseDefaults({
                characters: [{ chaId: 'calculator-character', name: 'Aria', type: 'character', chatPage: 0,
                    defaultVariables: entry.defaults, chats: [{ id: 'calculator-chat', name: 'Chat', note: '',
                        message: [], localLore: [], scriptstate: Object.fromEntries(Object.entries(entry.chat).map(([key, value]) => ['$' + key, value])),
                        GLGlobalVariables: entry.localGlobals }] }],
                globalChatVariables: entry.globals, botPresets: [], plugins: [], modules: [], enabledModules: [],
            } as unknown as Database)
            setDatabaseLite(db)
            selectedCharID.set(0)
            const main = risuChatParser(entry.source, { db, chara: db.characters[0], selectedCharID: 0 })
            const plan = createDisplayCbsPlan([entry.source])
            const display = plan ? new DisplayCbsExecutor(plan).evaluate(entry.source, { variables: entry.chat })?.data ?? null : null
            return { main, display }
        })
        expect(settleOracle(set, results, { generator: import.meta.url,
            tsSources: ['src/ts/cbs.ts', 'src/ts/cbsPure.ts', 'src/ts/parser/chatVar.svelte.ts',
                'src/ts/parser/parser.svelte.ts', 'src/ts/process/cbsArithmetic.ts',
                'src/ts/process/displayCbsCompiler.ts', 'src/ts/process/infunctions.ts'] })).toMatch(/written|matched/)
    } finally {
        setDatabaseLite(previousDatabase)
        selectedCharID.set(selected)
    }
})
