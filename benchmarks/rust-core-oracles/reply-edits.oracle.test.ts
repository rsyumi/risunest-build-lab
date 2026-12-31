import { afterEach, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { resolve } from 'node:path'
import { setImmediate as immediate, setTimeout as sleep } from 'node:timers/promises'
import { readOracleCases, settleOracle } from './oracleFile'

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
const alerts = vi.hoisted(() => ({ errors: [] as string[], input: async () => '' }))
vi.mock('../../src/ts/alert', async (original) => {
    const actual = await original<typeof import('../../src/ts/alert')>()
    return { ...actual, alertError: (message: string | Error) => { alerts.errors.push(message instanceof Error ? message.message : message) },
        alertInput: () => alerts.input() }
})
vi.mock('../../src/ts/process/luaRuntime', async (original) => (await import('../generation-send/happyDomLuaRuntime')).luaRuntimeWithNodeLoader(original))

import { normalizeDatabaseDefaults, deriveEffectivePresetMirrors, setDatabase, getCurrentChat, getDatabase, type Database, type Message } from '../../src/ts/storage/database.svelte'
import { deriveEffectivePersonaMirrors } from '../../src/ts/storage/effectiveIdentityState'
import { selectedCharID } from '../../src/ts/stores.svelte'
import { characterFormatUpdate } from '../../src/ts/characters'
import { getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { getPersistentDataRuntime } from '../../src/ts/storage/persistentDataRuntime.svelte'
import { projectCompleteScalableWorkingSet } from '../../src/ts/storage/workingSetCatalog'
import { sendChat } from '../../src/ts/process/index.svelte'
import { generateResponseCandidate } from '../../src/ts/durableReroll'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { reserveGeneration } from '../../src/ts/process/generationState'
import { pluginV2 } from '../../src/ts/plugins/plugins.svelte'
import { runInteractionInTypeScript } from '../../src/ts/process/interactionFallback'
import { setToggleValue } from '../../src/ts/sidebarToggles'
import luaRuntimeWasmUrl from 'wasmoon/dist/glue.wasm?url'
import { luaAssetResponse } from '../generation-send/happyDomLuaRuntime'

type RecordValue = Record<string, unknown>
/** Fields of the chat, the character and the selected persona, and chat variables. */
type Fields = { chat?: RecordValue; character?: RecordValue; persona?: string; variables?: Record<string, string> }
type During = 'wait' | 'twice' | 'toggle' | 'stop' | Fields
type Reply = { content: string } | { stream: string[] } | { multiline: string[] }
type Case = {
    id: string
    root?: RecordValue; preset?: RecordValue; character?: RecordValue; conversation?: RecordValue; messages: Message[]
    continue?: boolean
    /** Generates another candidate for the last answer. */
    reroll?: true
    effects?: RecordValue[]
    start?: RecordValue[]
    lua?: string
    pressed?: RecordValue[]
    during?: During
    /** `during` happens in the first call of a plugin that edits the output, or while the first dialog of a script is open. */
    within?: 'plugin' | 'dialog'
    records?: true
    replies: Reply[]
}
type Base = { root: RecordValue; preset: RecordValue; character: RecordValue; conversation: RecordValue }

const set = readOracleCases<Case>('reply-edits', 'send')
const base = JSON.parse(readFileSync(resolve(set.root, 'tests/fixtures/native-generation/ollama-text.json'), 'utf8')) as Base
const tsSources = ['src/ts/process/index.svelte.ts', 'src/ts/process/generationResponseApplication.ts', 'src/ts/process/generationOutputPhase.ts',
    'src/ts/process/generationConversationOperation.ts', 'src/ts/process/triggers.ts', 'src/ts/process/scriptings.ts',
    'src/ts/process/scripts.ts', 'src/ts/parser/cbsSyntax.ts', 'src/ts/parser/chatVar.svelte.ts', 'src/ts/toggleDefinitions.ts']
const fallbackModels = { model: [], memory: [], emotion: [], translate: [], otherAx: [] }

function databaseFor(entry: Case): Database {
    const choices = entry.replies.some(reply => 'multiline' in reply)
    const stream = entry.replies.some(reply => 'stream' in reply)
    const triggerscript = [
        ...(entry.lua ? [{ comment: '', type: 'manual', conditions: [], effect: [{ type: 'triggerlua', code: entry.lua }] }] : []),
        ...(entry.start ? [{ comment: '', type: 'start', conditions: [], effect: entry.start }] : []),
        ...(entry.effects ? [{ comment: '', type: 'output', conditions: [], effect: entry.effects }] : []),
        ...(entry.pressed ? [{ comment: 'Synthetic button', type: 'manual', conditions: [], effect: entry.pressed }] : []),
    ]
    return structuredClone({
        ...base.root,
        requestRetrys: 0, useStreaming: stream, fallbackWhenBlankResponse: false, fallbackModels, streamingDisplayOptimizationMode: 'off',
        removeIncompleteResponse: false, ttsAutoSpeech: false, autoContinueChat: false, autoContinueMinTokens: 0,
        igpPrompt: '', inlayErrorResponse: false, genTime: choices ? 2 : 1, ...(choices && { usePlainFetch: true }),
        ...entry.root,
        botPresets: [{ ...base.preset, useStreaming: stream, fallbackModels, fallbackWhenBlankResponse: false,
            ...(choices && { aiModel: 'gpt-5.4' }), ...entry.preset }],
        characters: [{ ...base.character, ...(triggerscript.length && { triggerscript }), ...entry.character,
            chats: [{ ...base.conversation, ...entry.conversation, message: entry.messages }] }],
    }) as unknown as Database
}

function answer(reply: Reply) {
    if ('multiline' in reply) {
        return new Response(JSON.stringify({ choices: reply.multiline.map((content, index) => ({ index, message: { role: 'assistant', content }, finish_reason: 'stop' })) }),
            { status: 200, headers: { 'Content-Type': 'application/json' } })
    }
    const line = (content: string, done: boolean) => JSON.stringify({ model: 'synthetic-model', done, message: { role: 'assistant', content } })
    if ('stream' in reply) {
        return new Response(reply.stream.map((content, index) => line(content, index === reply.stream.length - 1) + '\n').join(''),
            { status: 200, headers: { 'Content-Type': 'application/x-ndjson' } })
    }
    return new Response(line(reply.content, true), { status: 200, headers: { 'Content-Type': 'application/json' } })
}

/** Presses the button or Stop, switches the toggle or edits fields of the page once a trigger of the send waits. */
async function changeDuringWait(during: During, stop: AbortController, waits: () => boolean = () => getCurrentChat().scriptstate?.$waiting === 'yes') {
    while (!waits()) await sleep(1)
    if (during === 'stop') return stop.abort()
    if (during === 'toggle') return void setToggleValue('toggle_go', '1')
    if (typeof during === 'object') {
        // As the editors of the page assign them.
        const database = getDatabase()
        const { chat, character, persona, variables } = JSON.parse(JSON.stringify(during)) as Fields
        Object.assign(getCurrentChat(), chat)
        Object.assign(database.characters[0], character)
        if (persona !== undefined) database.personaPrompt = database.personas[0].personaPrompt = persona
        getPersistentDataRuntime().getActiveConversationSession()!.updateChatVariables(new Map(Object.entries(variables ?? {})))
        return
    }
    const press = async () => expect(await runInteractionInTypeScript({ kind: 'trigger', name: 'Synthetic button' }, undefined)).toBe(true)
    await press()
    if (during !== 'twice') return
    while (getCurrentChat().scriptstate?.$waiting !== 'again') await sleep(1)
    await press()
}

afterEach(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
})

it('records the stored conversation after output triggers that move messages', async () => {
    for (const method of ['log', 'debug', 'error', 'warn'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    let answers: Reply[] = []
    let bodies: RecordValue[] = []
    let pressed = false
    vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const asset = luaAssetResponse(input)
        if (asset) return asset
        if (String(input) === luaRuntimeWasmUrl) {
            const wasm = readFileSync(createRequire(import.meta.url).resolve('wasmoon/dist/glue.wasm'))
            return new Response(new Uint8Array(wasm), { headers: { 'Content-Type': 'application/wasm' } })
        }
        const reply = answers.shift()
        if (!reply) throw new Error(`Unexpected request to ${String(input)}`)
        bodies.push(JSON.parse(init!.body as string))
        if (pressed) {
            pressed = false
            expect(await runInteractionInTypeScript({ kind: 'trigger', name: 'Synthetic button' }, undefined)).toBe(true)
        }
        return answer(reply)
    }))
    const store = getPersistentDataStore()
    await store.open()
    const results: unknown[] = []
    for (const entry of set.cases) {
        resetScriptCache()
        const database = normalizeDatabaseDefaults(databaseFor(entry))
        characterFormatUpdate(database.characters[0])
        deriveEffectivePresetMirrors(database)
        deriveEffectivePersonaMirrors(database)
        const { revision } = await store.replaceFromDatabase(database)
        setDatabase(projectCompleteScalableWorkingSet(database, 'character', revision, new Set(['character'])))
        selectedCharID.set(0)
        startup.ready = true
        for (const start of startup.roots.splice(0)) start()
        const runtime = getPersistentDataRuntime()
        await runtime.initializeActiveWorkingSet(getDatabase())
        await runtime.flushPendingDataLocally(`reply-edits-${entry.id}`)
        await immediate()
        answers = [...entry.replies]
        bodies = []
        pressed = entry.pressed !== undefined && !entry.during
        alerts.errors.length = 0
        const reservation = reserveGeneration()
        if (!reservation) throw new Error(`${entry.id}: generation already reserved`)
        let returned: boolean | { error: string }
        const stop = new AbortController()
        const press = entry.during && !entry.within && changeDuringWait(entry.during, stop)
        let calls = 0
        const within = async () => {
            if (calls++ === 0) await changeDuringWait(entry.during!, stop, () => true)
            return 'Edited.'
        }
        alerts.input = within
        const plugin = async (text: string) => `${text} ${await within()}`
        if (entry.within === 'plugin') pluginV2.editoutput.add(plugin)
        const lease = entry.reroll && await runtime.acquireCompleteConversation(entry.id)
        const send = () => sendChat({ historyLimit: false, continue: entry.continue === true, signal: stop.signal }, reservation)
        // The messages that a Stop would take back at the end of the send.
        let outputs: string[] | undefined
        const reroll = async () => {
            const sent = await send()
            const { message, rerollRecovery } = getCurrentChat()
            outputs = message.filter(row => rerollRecovery?.outputs[row.chatId ?? '']).map(row => row.data)
            return sent
        }
        try {
            returned = await (entry.reroll ? generateResponseCandidate({ chat: getCurrentChat(), currentChat: getCurrentChat,
                session: () => runtime.getActiveConversationSession(), isCurrent: () => true, createId: () => crypto.randomUUID(),
                flush: () => runtime.flushPendingDataLocally('reroll'), generate: reroll, aborted: () => false }) : send())
        }
        catch (error) { returned = { error: error instanceof Error ? error.message : String(error) } }
        finally {
            pluginV2.editoutput.delete(plugin)
            reservation.release()
            if (lease) lease.release()
        }
        await press
        await runtime.flushPendingDataLocally(`reply-edits-${entry.id}-after`)
        const chat = (await store.readConversation('character', 'conversation'))!.value
        const known = new Set(entry.messages.map(row => row.chatId))
        const messages = chat.message.map(row => {
            // Only the send that wrote a reply gives it generation data.
            const { responseVariants, ...own } = row
            const variants = responseVariants?.candidates.map(candidate => candidate.messages.map(({ role, data }) => ({ role, data })))
            const seen = row.generationInfo ? { reply: true, role: row.role, data: row.data } : known.has(row.chatId) ? own : { ...own, chatId: 'new' }
            return variants ? { ...seen, variants } : seen
        })
        const variables = { ...chat.scriptstate }
        const { name, desc, firstMessage, replaceGlobalNote, backgroundHTML, globalLore } = (await store.readCharacter('character'))!.value as unknown as RecordValue
        const records = entry.records && { localLore: chat.localLore, character: { name, desc, firstMessage, replaceGlobalNote, backgroundHTML, globalLore },
            persona: getDatabase().personas[0]?.personaPrompt, prompt: bodies.at(-1)?.messages }
        results.push(JSON.parse(JSON.stringify({ returned, outputs, alerts: [...alerts.errors], requests: bodies.length, unanswered: answers.length,
            lastPrompt: (bodies.at(-1)?.messages as RecordValue[] | undefined)?.slice(-3) ?? null,
            messages, note: chat.note ?? null, scriptstate: variables, records })))
    }
    expect(settleOracle(set, results, { generator: import.meta.url, tsSources })).toMatch(/written|matched/)
}, 600000)
