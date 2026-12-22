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
// A display run opens no conversation session. Host boundaries (Lua, slash commands, model and image requests,
// embeddings, dialogs) are recorded, not executed: a display run must reach none of them.
const runtime = vi.hoisted(() => ({ hosts: [] as unknown[] }))
vi.mock('../../src/ts/storage/persistentDataRuntime.svelte', async (original) => ({
    ...await original<typeof import('../../src/ts/storage/persistentDataRuntime.svelte')>(),
    ...(await import('../../src/ts/process/tests/scriptingsTestHarness')).persistentRuntimeModule(),
}))
vi.mock('../../src/ts/alert', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).alertModule())
vi.mock('../../src/ts/process/request/request', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).requestModule())
vi.mock('../../src/ts/process/stableDiff', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).stableDiffModule())
vi.mock('../../src/ts/process/files/inlays', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).inlaysModule())
vi.mock('../../src/ts/process/memory/hypamemory', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).hypamemoryModule())
vi.mock('../../src/ts/process/command', async () => (await import('../../src/ts/process/tests/scriptingsTestHarness')).commandModule())
vi.mock('../../src/ts/process/scriptings', async (original) => ({
    ...await original<typeof import('../../src/ts/process/scriptings')>(),
    runScripted: vi.fn(async (code: string, options: { chat: unknown }) => {
        runtime.hosts.push(['lua', code])
        return { stopSending: false, chat: options.chat }
    }),
}))
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'
import { setDatabase, type Database } from '../../src/ts/storage/database.svelte'
import { CurrentTriggerIdStore, selectedCharID } from '../../src/ts/stores.svelte'
import { attachHistoryWindow } from '../../src/ts/process/historyWindowIndex'
import { processMultiCommand } from '../../src/ts/process/command'
import { requestChatData } from '../../src/ts/process/request/request'
import { HypaProcesser } from '../../src/ts/process/memory/hypamemory'
import { alertNormal } from '../../src/ts/alert'
import { runTrigger } from '../../src/ts/process/triggers'
import { parseKeyValue } from '../../src/ts/util'
import type { ProcessScriptCaptureContext } from '../../src/ts/process/scripts'

type Fields = { [key: string]: unknown }
type DisplayCase = OracleCase & {
    // A request passes the formatted messages as JSON over the selected chat. Only the streaming row is detached.
    variant: 'live' | 'transient' | 'request'
    // The `displayData` the caller passes; absent is undefined.
    display?: string
    // The `tempVars` object the caller passes; absent passes none.
    tempVars?: Fields
    previousTriggerId?: string
    root?: Fields
    character?: Fields
    chat?: Fields
    random?: number[]
    historyStart?: number
    // The reply row a transient case projects, after the stored messages or, with `fullHistory: false`, alone.
    reply?: Fields
    fullHistory?: boolean
    // The decline the native runner gives instead of TS's result.
    native?: `unsupported-${string}`
}
type Base = { root: Fields; character: Fields; chat: Fields }
type Message = { role: string; data: string; chatId: string }

const set = readOracleCases<DisplayCase>('triggers', 'display')
// The base records live beside the cases so the Rust replay merges them the same way.
const base = (JSON.parse(readFileSync(set.casesPath, 'utf8')) as { base: Base }).base

/** The database a case describes: base records shallowly overridden by the case's records. */
function databaseFor(entry: DisplayCase): Fields {
    const chat = { ...base.chat, ...entry.chat }
    const character = { ...base.character, ...entry.character, chats: [chat] }
    return structuredClone({ ...base.root, ...entry.root, characters: [character] })
}

/**
 * The parser context of the live streaming row as the live display projection leaves it: a detached copy of the
 * character whose chat holds the projected messages, and the chat variable snapshot taken from the stored chat. The
 * seed is `createBoundedLiveParserContext` (`src/lib/ChatScreens/DefaultChatScreen.svelte:1242-1256`, `:1292`) through
 * `createCaptureParserContext` and `captureVariables` (`:1122-1181`), `snapshotChatScreenshotCharacter`
 * (`src/ts/chatScreenshotRange.ts:142-190`) and `captureChatParserContextSeed` (`src/ts/chatParserContextSeed.svelte.ts`);
 * the projection then replaces the messages (`src/ts/selectedConversationLiveParserProjection.ts:196-205`). The
 * snapshot's character lacks `lowLevelAccess`, which no effect a display run executes reads.
 */
function previewContext(database: Fields, entry: DisplayCase): ProcessScriptCaptureContext['parserContext'] {
    const original = (database.characters as Fields[])[0]
    const stored = (original.chats as Fields[])[original.chatPage as number]
    const { message: storedMessages, ...metadata } = structuredClone(stored)
    const messages = entry.fullHistory ? [...storedMessages as Fields[], structuredClone(entry.reply)] : [structuredClone(entry.reply)]
    const character = structuredClone({ ...original, chats: [{ ...metadata, message: messages }], chatPage: 0 }) as Fields
    const parserDatabase = structuredClone({ ...database, characters: [character] }) as Fields
    ;(parserDatabase.characters as Fields[])[0] = character
    const chatVariables: Record<string, string> = Object.fromEntries([
        ...parseKeyValue(String(parserDatabase.templateDefaultVariables ?? '')),
        ...parseKeyValue(String(character.defaultVariables ?? '')),
    ])
    for (const [key, value] of Object.entries((stored.scriptstate ?? {}) as Fields)) chatVariables[key.replace(/^\$/, '')] = String(value)
    return {
        database: parserDatabase as unknown as Database, character: character as never, selectedCharID: 0, chatVariables,
        globalChatVariables: {}, userName: String(database.username), personaPrompt: '', modules: [], moduleLorebooks: [],
        currentTime: 1_700_000_000_000,
    }
}

afterEach(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

it('records real display and request trigger runs over synthetic characters and chats', async () => {
    // Regex operations run on the main thread, as on a host without Worker support.
    vi.stubGlobal('Worker', undefined)
    vi.mocked(processMultiCommand).mockImplementation(async (command: string) => { runtime.hosts.push(['command', command]); return '' })
    vi.mocked(requestChatData).mockImplementation(async (_arg, model) => { runtime.hosts.push(['llm', model]); throw new Error('no model in a display run') })
    vi.mocked(HypaProcesser).mockImplementation(function () {
        return { addText: async () => {}, similaritySearch: async (query: string) => { runtime.hosts.push(['similarity', query]); return [] } } as never
    })
    vi.mocked(alertNormal).mockImplementation((text: string) => { runtime.hosts.push(['alert', text]) })
    const results: unknown[] = []
    for (const entry of set.cases) {
        const database = databaseFor(entry)
        const char = (database.characters as Fields[])[0] as never as Parameters<typeof runTrigger>[0]
        const chat = char.chats[0]
        if (entry.historyStart !== undefined) attachHistoryWindow(chat, entry.historyStart)
        setDatabase(database as unknown as Database)
        selectedCharID.set(0)
        if (!startup.ready) {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        }
        // Let the store effects settle before the tape starts.
        await immediate()
        const preview = entry.variant === 'transient' ? previewContext(databaseFor(entry), entry) : undefined
        runtime.hosts.splice(0)
        CurrentTriggerIdStore.set(entry.previousTriggerId ?? null)
        const logged: unknown[] = []
        vi.spyOn(console, 'log').mockImplementation((...args: unknown[]) => { logged.push(args.map(String)) })
        const tape = entry.random ?? []
        let drawn = 0
        vi.spyOn(Math, 'random').mockImplementation(() => {
            if (drawn >= tape.length) throw new Error('rng-tape exhausted')
            return tape[drawn++]
        })
        const tempVars = entry.tempVars === undefined ? undefined : structuredClone(entry.tempVars) as Record<string, string>
        // `processScriptFull` passes the selected chat, or for the live streaming row the preview's chat and parser.
        const currentChar = preview?.character ?? char
        let result: Awaited<ReturnType<typeof runTrigger>> | undefined
        let error: { name: string; message: string } | undefined
        try {
            result = await runTrigger(currentChar, entry.variant === 'request' ? 'request' : 'display', {
                chat: preview ? currentChar.chats[currentChar.chatPage] : chat,
                displayMode: true,
                ...(entry.display !== undefined ? { displayData: entry.display } : {}),
                ...(tempVars ? { tempVars } : {}),
                ...(preview ? { transientDisplay: { parser: preview } } : {}),
            })
        } catch (thrown) {
            error = { name: (thrown as Error).name, message: (thrown as Error).message }
        }
        vi.mocked(Math.random).mockRestore()
        vi.mocked(console.log).mockRestore()
        results.push({
            returned: result === undefined ? 'undefined' : result === null ? 'null' : 'result',
            // The returned text (including the complete request JSON), or the caller's input on failure.
            shown: result?.displayData ?? entry.display ?? null,
            tempVars: tempVars ? Object.entries(tempVars) : null,
            scriptstate: Object.entries(chat.scriptstate ?? {}),
            messages: (chat.message as Message[]).map(message => [message.role, message.data, message.chatId]),
            triggerId: get(CurrentTriggerIdStore),
            random: drawn,
            console: logged,
            hosts: runtime.hosts.slice(),
            ...(error ? { error } : {}),
        })
    }
    expect(results.length).toBeGreaterThanOrEqual(60)
    settleOracle(set, results, {
        generator: import.meta.url,
        tsSources: ['src/ts/process/triggers.ts', 'src/ts/process/scripts.ts', 'src/ts/parser/chatVar.svelte.ts', 'src/ts/cbs.ts',
            'src/ts/selectedConversationLiveParserProjection.ts', 'src/ts/process/historyWindowIndex.ts', 'src/ts/util.ts',
            'src/lib/ChatScreens/DefaultChatScreen.svelte', 'src/ts/chatScreenshotRange.ts', 'src/ts/chatParserContextSeed.svelte.ts'],
    })
})
