// @vitest-environment jsdom
import { readFileSync } from 'node:fs'
import { readFile } from 'node:fs/promises'
import { resolve } from 'node:path'
import { pathToFileURL } from 'node:url'
import { get } from 'svelte/store'
import { afterEach, beforeAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

// The display script pass of a live row with real Lua listeners: jsdom has no Worker, so scriptings.ts runs them in its
// main-thread Wasmoon engine. This oracle has no mounted UI, so application startup effects remain suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
})
const live = vi.hoisted(() => ({ session: null as unknown, timeouts: 0 }))
vi.mock('../../src/ts/storage/persistentDataRuntime.svelte', async (original) => ({
    ...await original<typeof import('../../src/ts/storage/persistentDataRuntime.svelte')>(),
    peekActiveConversationSession: () => live.session,
}))
vi.mock('../../src/ts/process/scriptTimeoutNotice', async (original) => {
    const actual = await original<typeof import('../../src/ts/process/scriptTimeoutNotice')>()
    return { ...actual, noticeScriptTimeout: () => { live.timeouts++ } }
})

import { deriveEffectivePresetMirrors, normalizeDatabaseDefaults, setDatabaseLite, type Chat, type Database, type Message } from '../../src/ts/storage/database.svelte'
import { deriveEffectivePersonaMirrors } from '../../src/ts/storage/effectiveIdentityState'
import { ActiveConversationSession } from '../../src/ts/storage/activeConversationSession'
import { characterFormatUpdate } from '../../src/ts/characters'
import { CharEmotion, CurrentTriggerIdStore, DBState, selectedCharID, selIdState } from '../../src/ts/stores.svelte'
import { processScriptFull, resetScriptCache } from '../../src/ts/process/scripts'
import { createStreamingDisplayController } from '../../src/ts/process/streamingDisplayScheduler'
import { pluginV2 } from '../../src/ts/plugins/plugins.svelte'
import { installDisplayRecovery } from '../../src/ts/displayRecovery.svelte'

type RecordValue = Record<string, unknown>
type ListenerCase = OracleCase & {
    index: number
    text: string
    lua?: string[]; moduleLua?: string[]
    root?: RecordValue; preset?: RecordValue; character?: RecordValue; conversation?: RecordValue; messages?: Message[]
    recovery?: boolean
    plugins?: number
    repeat?: number
    stream?: [at: number, text: string][]
}
type Base = { root: RecordValue & { modules: RecordValue[] }; preset: RecordValue; character: RecordValue; conversation: RecordValue; messages: Message[] }

const set = readOracleCases<ListenerCase>('render', 'display-listeners')
const file = JSON.parse(readFileSync(set.casesPath, 'utf8')) as { base: Base; now: number }
const tsSources = [
    'src/ts/process/scripts.ts', 'src/ts/process/scriptings.ts', 'src/ts/process/luaCodeWrapper.ts', 'src/ts/process/luaRuntime.ts',
    'src/ts/process/luaExecutionBudget.ts', 'src/ts/process/luaDisplayTimeouts.ts', 'public/lua/json.lua',
    'src/ts/process/scriptConversationAccess.ts', 'src/ts/storage/activeConversationSession.ts', 'src/ts/process/triggers.ts',
    'src/ts/process/regexExecutionPlan.ts', 'src/ts/process/regexExecutor.ts', 'src/ts/process/modules.ts',
    'src/ts/displayRecovery.svelte.ts', 'src/ts/parser/parser.svelte.ts', 'src/ts/parser/chatVar.svelte.ts', 'src/ts/cbs.ts',
    'src/ts/process/streamingDisplayScheduler.ts', 'src/ts/parser/cbsSyntax.ts', 'src/ts/toggleDefinitions.ts',
]

const listener = (code: string) => ({ comment: 'lua', type: 'start', conditions: [], lowLevelAccess: false, effect: [{ type: 'triggerlua', code }] })

function databaseFor(entry: ListenerCase): Database {
    const message = structuredClone(entry.messages ?? file.base.messages)
    if (entry.index >= 0) message[entry.index].data = entry.text
    const character: RecordValue = { ...file.base.character, ...entry.character }
    character.triggerscript = [...(entry.lua ?? []).map(listener), ...(character.triggerscript as unknown[])]
    character.chats = [{ ...file.base.conversation, ...entry.conversation, message }]
    const root = { ...file.base.root, ...entry.root }
    root.modules = root.modules.map(module => ({ ...module, trigger: (entry.moduleLua ?? []).map(listener) }))
    return structuredClone({ ...root, botPresets: [{ ...file.base.preset, ...entry.preset }], characters: [character] }) as unknown as Database
}

// The database once loaded, as the prompt oracle prepares it.
function prepared(database: Database) {
    const result = normalizeDatabaseDefaults(database)
    characterFormatUpdate(result.characters[0])
    deriveEffectivePresetMirrors(result)
    deriveEffectivePersonaMirrors(result)
    return result
}

function markRecovery() {
    const record = JSON.stringify({ marked: [{ characterId: 'character', conversationId: 'conversation' }] })
    return installDisplayRecovery({ getItem: () => record, setItem() {}, removeItem() {}, flush: async () => {}, settled: async () => {} })
}

beforeAll(async () => {
    const [json, wasm] = await Promise.all([
        readFile(resolve(process.cwd(), 'public/lua/json.lua'), 'utf8'), readFile(resolve(process.cwd(), 'node_modules/wasmoon/dist/glue.wasm')),
    ])
    // Wasmoon takes a document for a browser and resolves its files against the running script.
    Object.defineProperty(document, 'currentScript', { configurable: true,
        value: { src: pathToFileURL(resolve(process.cwd(), 'node_modules/wasmoon/dist/index.js')).href } })
    vi.stubGlobal('fetch', async (url: unknown) => new Response(String(url).endsWith('glue.wasm') ? new Uint8Array(wasm) : json, { status: 200 }))
})

afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
})

/** Shows the texts as a streamed reply's display does. Only the stream moves its clock, so the times are the interval's. */
async function streamTexts(texts: [at: number, text: string][], show: (text: string, at: number) => Promise<void>) {
    let now = 0
    let timer: { at: number, run(): void } | null = null
    const controller = createStreamingDisplayController<string>({
        mode: 'balanced',
        clock: {
            now: () => now,
            setTimeout: (run, delay) => {
                timer = { at: now + delay, run }
                return 0 as never
            },
            clearTimeout: () => { timer = null },
        },
        processSemantic: ({ value }) => show(value, now),
        processPreview: async () => { throw new Error('Unexpected preview') },
    })
    const shown = async () => { while (controller.inspect().activeCount) await new Promise(resolve => setTimeout(resolve)) }
    for (const [at, text] of texts) {
        for (await shown(); timer && timer.at <= at; await shown()) {
            const { at: due, run }: { at: number, run(): void } = timer
            timer = null
            now = due
            run()
        }
        now = at
        await controller.submit(text)
    }
    await shown()
    await controller.finish()
}

async function display(entry: ListenerCase) {
    setDatabaseLite(prepared(databaseFor(entry)))
    selectedCharID.set(0)
    // The subscription that sets it is one of the suspended effects.
    selIdState.selId = 0
    const character = DBState.db.characters[0]
    const chat = character.chats[0]
    const session = new ActiveConversationSession({ characterId: character.chaId, conversationId: chat.id!, conversation: chat as Chat, storeRevision: 1 })
    live.session = session
    const plugins: string[] = []
    const hooks = Array.from({ length: entry.plugins ?? 0 }, (_, index) => async (data: string) => {
        plugins.push(data)
        return `${data}|plugin${index}`
    })
    for (const hook of hooks) pluginV2.editdisplay.add(hook)
    if (entry.recovery) await markRecovery()
    const pass = async (text: string) => {
        live.timeouts = 0
        CharEmotion.set({})
        const role = entry.index < 0 ? 'char' : chat.message[entry.index].role
        const result = await processScriptFull(character, text, 'editdisplay', entry.index, { firstmsg: entry.index < 0, chatRole: role })
        return {
            ...result, plugins: plugins.splice(0), timedOut: live.timeouts > 0,
            state: Object.fromEntries(Object.entries(chat.scriptstate ?? {}).sort(([left], [right]) => left < right ? -1 : 1)),
            // The rows the display changed. A streamed reply is listed apart.
            rows: (entry.messages ?? file.base.messages).flatMap((row, index) => {
                if (entry.stream && index === entry.index) return []
                const before = index === entry.index ? text : row.data
                return chat.message[index].data === before && chat.message[index].role === row.role ? [] : [[index, chat.message[index].data]]
            }),
            length: chat.message.length,
            emotions: (get(CharEmotion)[character.chaId] ?? []).map(([name, image]) => [name, image]),
        }
    }
    const runs: unknown[] = []
    try {
        if (entry.stream) {
            await streamTexts(entry.stream, async (text, at) => {
                session.edit(session.locate(entry.index), { ...chat.message[entry.index], data: text })
                runs.push({ at, text, ...await pass(text), row: chat.message[entry.index].data })
            })
        } else for (let run = 0; run < (entry.repeat ?? 1); run++) runs.push(await pass(entry.text))
    } finally {
        for (const hook of hooks) pluginV2.editdisplay.delete(hook)
        await installDisplayRecovery(null)
        live.session = null
    }
    return { runs }
}

it('records the display script pass of rows with Lua listeners', async () => {
    const previous = DBState.db
    const previousTriggerId = get(CurrentTriggerIdStore)
    vi.useFakeTimers({ toFake: ['Date'], now: file.now })
    const results: unknown[] = []
    try {
        for (const entry of set.cases) {
            vi.spyOn(console, 'log').mockImplementation(() => {})
            // A listener or rule that fails logs and keeps its input.
            vi.spyOn(console, 'error').mockImplementation(() => {})
            resetScriptCache()
            CurrentTriggerIdStore.set(null)
            results.push(await display(entry))
            vi.restoreAllMocks()
        }
    } finally {
        resetScriptCache()
        CurrentTriggerIdStore.set(previousTriggerId)
        setDatabaseLite(previous)
        selectedCharID.set(0)
    }
    expect(settleOracle(set, results, { generator: import.meta.url, tsSources })).toMatch(/written|matched/)
}, 120_000)
