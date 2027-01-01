import { afterEach, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { setImmediate as immediate } from 'node:timers/promises'
import { luaAssetResponse } from '../generation-send/happyDomLuaRuntime'
import { readOracleCases, settleOracle } from './oracleFile'

// What a trigger button, a Lua button and a Lua form of a chat row do: the TS chat screen's run over the complete
// selected conversation, with the stored result, the dialogs and model requests in order, and what is stored while each
// of them waits. A composer send runs its input stage the same way, up to the user row.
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
const model = vi.hoisted(() => ({ answer: null as null | ((request: { formated: unknown }, mode: string) => unknown) }))
vi.mock('../../src/ts/process/request/request', () => ({
    requestChatData: async (request: { formated: unknown }, mode: string) => model.answer!(request, mode),
}))

import { get } from 'svelte/store'
import {
    deriveEffectivePresetMirrors, getCurrentChat, getDatabase, normalizeDatabaseDefaults, setCurrentChat, setDatabase,
    type Chat, type Database, type Message,
} from '../../src/ts/storage/database.svelte'
import { deriveEffectivePersonaMirrors } from '../../src/ts/storage/effectiveIdentityState'
import { alertStore } from '../../src/ts/alertQueue'
import { ReloadChatPointer, ScriptDisplayRebuildPointer, selectedCharID } from '../../src/ts/stores.svelte'
import { characterFormatUpdate } from '../../src/ts/characters'
import { preparePersistentRootForWorkingSet } from '../../src/ts/storage/databasePreparation'
import { getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { getPersistentDataRuntime } from '../../src/ts/storage/persistentDataRuntime.svelte'
import { projectCompleteScalableWorkingSet } from '../../src/ts/storage/workingSetCatalog'
import { isConversationStop } from '../../src/ts/process/conversationStop'
import { createSelectedConversationOperations } from '../../src/ts/selectedConversationOperations'
import { setToggleValue } from '../../src/ts/sidebarToggles'
import { processMultiCommand } from '../../src/ts/process/command'
import { runTrigger } from '../../src/ts/process/triggers'
import { runLuaInteractionTrigger } from '../../src/ts/process/scriptings'
import { processScript } from '../../src/ts/process/scripts'
import { captureConversationMutationTarget, isConversationMutationTargetCurrent } from '../../src/ts/conversationMutations'
import { getActiveConversationSession } from '../../src/ts/storage/persistentDataRuntime.svelte'
import { appendDefaultChatInput } from '../../src/lib/ChatScreens/defaultChatInput'

type RecordValue = Record<string, unknown>
type Base = { root: RecordValue; preset: RecordValue; character: RecordValue; conversation: RecordValue; messages: Message[] }
type Action =
    | { kind: 'trigger'; name: string; id?: string }
    | { kind: 'button'; data: string }
    | { kind: 'form'; data: string; meta: { data: RecordValue } }
    /** `/trigger name` typed in the composer. */
    | { kind: 'command'; name: string }
    /** An ordinary text sent from the composer. */
    | { kind: 'input'; text: string }
/** Fields of the chat, the character and the selected persona, and chat variables, and what changes a moment later. */
type Fields = { chat?: RecordValue; character?: RecordValue; persona?: string; variables?: Record<string, string>; then?: Fields }
type During = 'append' | 'edit-other' | 'edit-same' | 'insert-before' | 'remove-edited' | 'variable' | 'variable-twice' | 'toggle' | 'leave' | 'stop' | Fields
    /** The user starts another script or trigger of the card, which is the other writer. */
    | { press: Action }
type Case = {
    id: string
    action: Action
    root?: RecordValue; preset?: RecordValue; character?: RecordValue; conversation?: RecordValue; messages?: Message[]
    answers?: string[]; replies?: (string | null)[]; during?: During; later?: true
    /** The lorebooks are stored as the case gives them, as an import can leave them. */
    stored?: true
}

// The case file comes from interaction.cases.mjs.
const set = readOracleCases<Case>('interaction', 'run')
const base = (JSON.parse(readFileSync(set.casesPath, 'utf8')) as { base: Base }).base
const now = 1_765_000_000_123
const json = <T>(value: T): T => JSON.parse(JSON.stringify(value)) as T

function databaseFor(entry: Case): Database {
    const conversation = { ...base.conversation, ...entry.conversation, message: entry.messages ?? base.messages }
    const character = { ...base.character, ...entry.character, chats: [conversation] }
    return structuredClone({ ...base.root, ...entry.root, botPresets: [{ ...base.preset, ...entry.preset }], characters: [character] }) as unknown as Database
}

function prepared(entry: Case) {
    const database = databaseFor(entry)
    const result = normalizeDatabaseDefaults(database)
    characterFormatUpdate(result.characters[0])
    // characterFormatUpdate stamps these from the clock.
    result.characters[0].creation_date = 1767225600000
    result.characters[0].lastInteraction = 1767225600000
    deriveEffectivePresetMirrors(result)
    deriveEffectivePersonaMirrors(result)
    if (entry.stored) {
        const given = databaseFor(entry)
        result.characters[0].globalLore = given.characters[0].globalLore
        result.characters[0].chats[0].localLore = given.characters[0].chats[0].localLore
        result.modules = given.modules
    }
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

type Runtime = ReturnType<typeof getPersistentDataRuntime>

// `runMessageTrigger` and `sendMainComplete` of the chat screen. `null` is a run without a trigger or script to run.
async function press(runtime: Runtime, action: Action, signal: AbortSignal) {
    const operations = createSelectedConversationOperations({
        captureSelectedConversationTarget: () => runtime.captureSelectedConversationTarget(),
        acquireCompleteConversation: (reason, target) => runtime.acquireCompleteConversation(reason, target),
        captureWindowedMessageMutation: (target, index, evidence) => runtime.captureWindowedMessageMutation(target, index, evidence),
        getCurrentSession: () => runtime.getActiveConversationSession(),
        getCurrentViewportSource: () => runtime.getActiveConversationViewportSource(),
        acquirePersistentRevision: (revision) => runtime.store.acquireRevision(revision),
        captureCurrent: () => {
            const character = getDatabase().characters[get(selectedCharID)]
            const conversation = character?.chats[character.chatPage]
            return character && conversation ? { character, conversation } : null
        },
    })
    return operations.withCompleteSelectedConversation('manual-chat-trigger', async (context) => {
        const { character, conversation } = context.requireCurrent()
        if (action.kind === 'command') {
            await processMultiCommand(`/trigger ${action.name}`, undefined, { signal, reservation: { isCurrent: () => true, release() {} } },
                undefined, 'composer')
            return 'ran' as const
        }
        if (action.kind === 'input') {
            const target = () => {
                const authority = context.requireCurrent()
                return captureConversationMutationTarget(authority.character, authority.conversation, authority.session)
            }
            await appendDefaultChatInput({
                target: target(),
                recaptureTarget: target,
                runInputTrigger: onConversationCommit => runTrigger(character as never, 'input', { chat: conversation, onConversationCommit,
                    generation: { signal, reservation: { isCurrent: () => true, release() {} } } }),
                processInput: onConversationCommit => processScript(character as never, action.text, 'editinput', {}, { onConversationCommit }),
                isTargetCurrent: current => {
                    if (signal.aborted) return false
                    const authority = context.requireCurrent()
                    return isConversationMutationTargetCurrent(current, authority.character, authority.conversation, getActiveConversationSession())
                },
                createMessage: data => ({ role: 'user', data, time: Date.now(), name: null }),
            })
            return 'ran' as const
        }
        const result = action.kind === 'trigger'
            ? await runTrigger(character as never, 'manual', { chat: conversation, manualName: action.name, triggerId: action.id })
            : action.kind === 'button'
                ? await runLuaInteractionTrigger('button', character as never, action.data)
                : await runLuaInteractionTrigger('form', character as never, action.data, action.meta as never)
        context.requireCurrent()
        if (result) setCurrentChat(result.chat)
        return result ? 'ran' as const : 'nothing' as const
    })
}

// Another writer's change while the first waiting dialog is open, or while a script waits.
function change(runtime: Runtime, during: Exclude<During, { press: Action }>, stop: AbortController) {
    if (during === 'stop') return stop.abort()
    if (during === 'leave') return runtime.invalidateActiveConversationSession()
    if (during === 'toggle') return void setToggleValue('toggle_go', '1')
    const session = runtime.getActiveConversationSession()!
    if (typeof during === 'object') {
        // As the editors of the page assign them.
        const database = getDatabase()
        const { authorNotePreset, ...chat } = during.chat ?? {}
        Object.assign(getCurrentChat(), json(chat))
        if (authorNotePreset === null) delete getCurrentChat().authorNotePreset
        Object.assign(database.characters[0], json(during.character ?? {}))
        if (during.persona !== undefined) database.personaPrompt = database.personas[0].personaPrompt = during.persona
        if (during.variables) session.updateChatVariables(new Map(Object.entries(during.variables)))
        return
    }
    const rows = session.materializeCompatibilityArray()
    const edit = (index: number) => session.edit(session.locate(index), { ...json(rows[index]), data: 'Changed meanwhile.' })
    if (during === 'append') session.append({ role: 'user', data: 'Added meanwhile.', chatId: 'message-other' } as Message)
    else if (during === 'edit-other') edit(0)
    else if (during === 'edit-same') edit(1)
    else if (during === 'insert-before') {
        session.replaceRange(session.positionAt(0), 0, [{ role: 'user', data: 'Inserted meanwhile.', chatId: 'message-other' } as Message])
    } else if (during === 'remove-edited') session.delete(session.locate(1))
    else session.updateChatVariables(new Map([['shared', 'theirs'], ['other', '1']]))
}

type Stored = { scriptstate: RecordValue; rows: string[] }
type Event =
    | { kind: 'dialog'; type: string; msg: string; stored?: Stored }
    | { kind: 'request'; mode: string; messages: unknown; stored: Stored }

const current = (chat: Chat): Stored => json({ scriptstate: chat.scriptstate ?? {}, rows: chat.message.map(row => row.data) }) as Stored

// A stored row with its message ID as the case gave it, as `new` when the run gave it one, or absent.
function storedRow(row: Message, given: Set<unknown>) {
    const { chatId, ...rest } = row as Message & { chatId?: string }
    return { ...rest, ...(chatId === undefined ? {} : { chatId: given.has(chatId) ? chatId : { new: true } }) }
}

// Every case stores a full root of mostly identical defaults; later cases keep only their differences from the
// first case's root, and the replay applies them in place.
function compactRoots(results: { database: { root?: RecordValue; rootChanges?: unknown } }[]) {
    const first = results[0].database.root!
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

it('records what the TypeScript chat screen stores and shows for each synthetic press', async () => {
    for (const method of ['log', 'debug', 'error', 'warn'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    serveLuaAssets()
    const results: { database: { root?: RecordValue }; [field: string]: unknown }[] = []
    for (const entry of set.cases) {
        await activate(prepared(entry), `interaction-${entry.id}`)
        const view = await nativeView()
        const { store, runtime } = await activate(await getPersistentDataStore().materializeDatabase(), `interaction-${entry.id}-reload`)
        // The app loads the modules in their current form.
        if (entry.stored) getDatabase().modules = (await preparePersistentRootForWorkingSet((await store.readRoot()).value)).modules
        const given = new Set<unknown>(view.conversation.message.map((row: Message) => row.chatId))
        const events: Event[] = []
        const answers = [...entry.answers ?? []]
        const replies = [...entry.replies ?? []]
        let during = entry.during
        const stop = new AbortController()
        let pressed: Promise<unknown> | undefined
        const disturb = () => {
            if (typeof during === 'object' && 'press' in during) pressed = press(runtime, during.press, stop.signal)
            else if (during) change(runtime, during, stop)
            if (during === 'variable-twice') {
                setTimeout(() => runtime.getActiveConversationSession()!.updateChatVariables(new Map([['shared', 'again']])), 300)
            }
            const later = typeof during === 'object' && 'then' in during && during.then
            if (later) setTimeout(() => change(runtime, later, stop), 300)
            during = undefined
        }
        const waiting = entry.later && setInterval(() => {
            if (getCurrentChat().scriptstate?.$waiting !== '1') return
            clearInterval(waiting || undefined)
            setTimeout(disturb, 100)
        }, 5)
        const pointers = { all: get(ScriptDisplayRebuildPointer), rows: { ...get(ReloadChatPointer) } }
        const unsubscribe = alertStore.subscribe(alert => {
            if (!['normal', 'error', 'input', 'select', 'ask'].includes(alert.type)) return
            const waits = alert.type !== 'normal' && alert.type !== 'error'
            events.push({ kind: 'dialog', type: alert.type, msg: alert.msg, ...(waits ? { stored: current(getCurrentChat()) } : {}) })
            setTimeout(() => {
                if (waits && !entry.later) disturb()
                alertStore.set({ type: 'none', msg: waits ? answers.shift()! : '' })
            }, 0)
        })
        model.answer = (request, mode) => {
            events.push({ kind: 'request', mode, messages: json(request.formated), stored: current(getCurrentChat()) })
            const reply = replies.shift()
            // An Ollama error leaves requestChatData as a throw.
            if (reply == null) throw new Error('Synthetic failure.')
            return { type: 'success', result: reply }
        }
        const clock = vi.spyOn(Date, 'now').mockReturnValue(now)
        let outcome: unknown
        try {
            outcome = await press(runtime, entry.action, stop.signal)
            await pressed
        } catch (error) {
            outcome = isConversationStop(error) ? 'stopped' : { error: error instanceof Error ? error.message : String(error) }
        } finally {
            clock.mockRestore()
            clearInterval(waiting || undefined)
        }
        await alertStore.idle()
        unsubscribe()
        expect([answers, replies, during], entry.id).toEqual([[], [], undefined])
        await runtime.flushPendingDataLocally(`interaction-${entry.id}-after`)
        const saved = (await store.readConversation('character', 'conversation'))!.value
        const character = (await store.readCharacter('character'))!.value
        const redraw = {
            all: get(ScriptDisplayRebuildPointer) !== pointers.all,
            rows: Object.entries(get(ReloadChatPointer)).filter(([row, count]) => pointers.rows[row as never] !== count).map(([row]) => row),
        }
        results.push(json({
            database: view, outcome, events, redraw,
            rows: saved.message.map((row: Message) => storedRow(row, given)),
            scriptstate: saved.scriptstate ?? null, note: saved.note ?? null, notePreset: saved.authorNotePreset ?? null, localLore: saved.localLore ?? null,
            records: {
                name: character.name, desc: character.desc, firstMessage: character.firstMessage,
                backgroundHTML: character.backgroundHTML, replaceGlobalNote: character.replaceGlobalNote, globalLore: character.globalLore,
                personaPrompt: (await store.readRoot()).value.personas[0].personaPrompt,
            },
        }))
    }
    expect(settleOracle(set, compactRoots(results), {
        generator: import.meta.url,
        tsSources: [
            'src/ts/selectedConversationOperations.ts', 'src/ts/process/triggers.ts', 'src/ts/process/scriptings.ts',
            'src/ts/process/conversationUserTrigger.ts', 'src/ts/process/scriptConversationAccess.ts',
            'src/ts/storage/messageFollowEdits.ts', 'src/ts/storage/activeConversationSession.ts', 'src/ts/alertQueue.ts', 'src/ts/alert.ts',
            'src/lib/ChatScreens/defaultChatInput.ts', 'src/ts/process/scripts.ts',
            'src/ts/parser/parser.svelte.ts', 'src/ts/cbs.ts', 'src/ts/process/luaCodeWrapper.ts', 'src/ts/process/luaRuntime.ts',
            'public/lua/json.lua', 'src/ts/parser/cbsSyntax.ts', 'src/ts/parser/chatVar.svelte.ts', 'src/ts/toggleDefinitions.ts',
        ],
    })).toMatch(/written|matched/)
}, 600_000)
