import { IDBFactory, IDBKeyRange } from 'fake-indexeddb'
import { afterEach, beforeEach, describe, expect, it, vi, type Mock } from 'vitest'

const fixture = vi.hoisted(() => ({
    store: null as any,
    replacers: new Set<(formated: unknown[], model: string) => Promise<unknown[]>>(),
    modelRequests: 0,
    historyLimit: false,
    replyGate: Promise.resolve(),
    onRequest: () => {},
    providerReturned: false,
    outputs: new Set<(event: any) => Promise<void>>(),
}))

// The synthetic database already supplies the generation fields; import migration is outside this fixture.
vi.mock('src/ts/storage/databasePreparation', async (importOriginal) => (await import('../process/tests/sendChatTestHarness')).copyingDatabasePreparationModule(importOriginal))
vi.mock('src/ts/storage/deviceSettings', async (importOriginal) => (await import('../process/tests/sendChatTestHarness')).historyWindowDeviceSettingsModule(importOriginal, () => fixture.historyLimit))
vi.mock('src/ts/storage/persistentDataStoreFactory', async () => (await import('../process/tests/sendChatTestHarness')).persistentDataStoreFactoryModule(() => fixture.store))
vi.mock('src/ts/parser/parser.svelte', async () => (await import('src/ts/parser/parser.testSupport')).parserStubModule())
vi.mock('src/ts/tokenizer', async () => (await import('../process/tests/sendChatTestHarness')).tokenizerModule({
    tokenize: vi.fn(async () => 10),
    encodeWithTokenizer: vi.fn(async () => new Array(10).fill(0)),
}))
vi.mock('src/ts/alert', async () => (await import('../process/tests/sendChatTestHarness')).alertModule())
vi.mock('src/ts/parser/chatML', async () => (await import('../process/tests/sendChatTestHarness')).chatMLModule())
vi.mock('src/ts/process/lorebook.svelte', async () => (await import('../process/tests/sendChatTestHarness')).lorebookModule())
// The provider request: `beforeRequest` replacers run where `requestChatData` runs them, then the reply.
vi.mock('src/ts/process/request/request', async () => (await import('../process/tests/sendChatTestHarness')).requestModule(vi.fn(async (request: { formated: unknown[] }, purpose: string) => {
    if (purpose === 'emotion') return '|igp'
    fixture.modelRequests += 1
    fixture.onRequest()
    for (const replacer of fixture.replacers) request.formated = await replacer(request.formated, purpose)
    await fixture.replyGate
    fixture.providerReturned = true
    return {
        type: 'streaming',
        result: new ReadableStream<Record<string, string>>({
            start(controller) {
                controller.enqueue({ response: 'answer' })
                controller.close()
            },
        }),
    }
})))
vi.mock('src/ts/process/stableDiff', async () => (await import('../process/tests/sendChatTestHarness')).stableDiffModule())
vi.mock('src/ts/process/scripts', async () => (await import('../process/tests/sendChatTestHarness')).scriptsModule())
vi.mock('src/ts/process/templates/templates', async () => (await import('../process/tests/sendChatTestHarness')).templatesModule())
vi.mock('src/ts/process/exampleMessages', async () => (await import('../process/tests/sendChatTestHarness')).exampleMessagesModule())
vi.mock('src/ts/process/tts', async () => (await import('../process/tests/sendChatTestHarness')).ttsModule())
vi.mock('src/ts/process/memory/supaMemory', async () => (await import('../process/tests/sendChatTestHarness')).supaMemoryModule())
vi.mock('src/ts/process/memory/hypamemory', async () => (await import('../process/tests/sendChatTestHarness')).hypamemoryModule())
vi.mock('src/ts/process/embedding/addinfo', async () => (await import('../process/tests/sendChatTestHarness')).addinfoModule())
vi.mock('src/ts/process/files/inlays', async () => (await import('../process/tests/sendChatTestHarness')).inlaysModule())
vi.mock('src/ts/process/models/modelString', async () => (await import('../process/tests/sendChatTestHarness')).modelStringModule())
vi.mock('src/ts/process/inlayScreen', async () => (await import('../process/tests/sendChatTestHarness')).inlayScreenModule())
vi.mock('src/ts/process/transformers', async () => (await import('../process/tests/sendChatTestHarness')).transformersModule())
vi.mock('src/ts/process/memory/hanuraiMemory', async () => (await import('../process/tests/sendChatTestHarness')).hanuraiMemoryModule())
vi.mock('src/ts/process/memory/hypav2', async () => (await import('../process/tests/sendChatTestHarness')).hypav2Module())
vi.mock('src/ts/process/memory/hypav3', () => ({
    createHypaV3Preset: (name: string, settings: Record<string, unknown>) => ({ name, settings }),
    getCurrentHypaV3Preset: () => ({ settings: {
        preserveOrphanedMemory: false, useExperimentalImpl: false,
        recentMemoryRatio: 0, similarMemoryRatio: 0, queryChatCount: 1,
    } }),
    hypaMemoryV3: vi.fn(async (chats: unknown[], currentTokens: number, _max: number, room: any) => ({
        chats, currentTokens, memory: room.hypaV3Data,
    })),
}))
vi.mock('src/ts/process/scriptings', async () => (await import('../process/tests/sendChatTestHarness')).scriptingsModule())
vi.mock('src/ts/model/modellist', async (importOriginal) => ({
    ...await importOriginal<typeof import('../model/modellist')>(),
    ...(await import('../process/tests/sendChatTestHarness')).modellistModule(),
}))
vi.mock('src/ts/process/modules', async () => (await import('../process/tests/sendChatTestHarness')).modulesModule())
vi.mock('src/ts/globalApi.svelte', async () => (await import('../process/tests/sendChatTestHarness')).globalApiModule({ forageStorage: {} }))
vi.mock('src/ts/plugins/plugins.svelte', async () => (await import('../process/tests/sendChatTestHarness')).pluginsModule({ chatOutput: fixture.outputs, replacerbeforeRequest: fixture.replacers }))
vi.mock('src/ts/process/presetChain', async () => (await import('../process/tests/sendChatTestHarness')).presetChainModule())

import type { Chat, Database, Message } from '../storage/database.svelte'
import { getDatabase, setDatabaseLite } from '../storage/database.svelte'
import { IndexedDbPersistentDataStore } from '../storage/indexedDbPersistentDataStore'
import { ConversationSessionInactiveError } from '../storage/activeConversationSession'
import {
    acquireCompleteConversation,
    activateCharacter,
    assertPersistentMutationAllowed,
    captureSelectedConversationAuthority,
    captureSelectedConversationTarget,
    commitPersistentUnitIntent,
    flushPendingDataLocally,
    getActiveConversationSession,
    getPersistentNavigationGeneration,
    getPersistentDataRuntime,
    getPersistentRevision,
    getPersistentStorageAuthorityEpoch,
    initializeActiveWorkingSet,
    invalidateActiveConversationSession,
    refreshSelectedConversationAfterReplacement,
    replacePersistentDatabase,
} from '../storage/persistentDataRuntime.svelte'
import { selectedCharID } from '../stores.svelte'
import { doingChat, getSelectedBoundedGenerationFallbackReason, sendChat } from '../process/index.svelte'
import { createProductionPluginDatabaseAccess, type PluginCompleteCharacter, type PluginDatabaseAccess } from './pluginDatabaseAccess'
import { checkOutputProcessing, checkRepeatedSaves, checkStreamingWrite, finalText, installOutputTrigger, repeatedSaveCases, setterCases, whileStreaming, type SetterCase } from '../process/tests/streamingPluginWrites'
import { findActiveHistoryWindow } from '../process/historyWindowIndex'
import { get } from 'svelte/store'
import { captureWindowedConversationMutationController, editWindowedChatList, getSelectedConversationMode } from '../storage/persistentDataRuntime.svelte'
import { isMetadataOnlySelectedConversation } from '../storage/selectedConversationLifecycle'
import { createProductionPluginChatOutputProjector } from './pluginDatabaseAccess'
import { appendFileSync } from 'node:fs'

const target = { characterId: 'character-a', conversationId: 'chat-a' }
const factory = new IDBFactory()
const storeName = `public-setter-generation-${crypto.randomUUID()}`
function database(): Database {
    const chat = {
        id: target.conversationId,
        name: 'Chat A',
        note: '',
        localLore: [],
        fmIndex: -1,
        message: [{ role: 'user', data: 'hello', chatId: 'user-message' }] as Message[],
        scriptstate: {},
    }
    return {
        characters: [{
            type: 'character', chaId: target.characterId, name: 'Character A', chatPage: 0, chats: [chat],
            firstMessage: '', alternateGreetings: [''], desc: '', personality: '', scenario: '', bias: [],
            additionalAssets: [], emotionImages: [], triggerscript: [], defaultVariables: '', reloadKeys: 0,
            viewScreen: 'none', inlayViewScreen: false, supaMemory: false,
        }],
        statics: { messages: 0 },
        botPresets: [],
        botPresetsId: 0,
        aiModel: 'test-model',
        maxContext: 8_192,
        maxResponse: 128,
        promptTemplate: [{ type: 'chat', rangeStart: 0, rangeEnd: 'end' }],
        promptSettings: { trimStartNewChat: true, sendName: false, sendChatAsSystem: false, postEndInnerFormat: '' },
        promptInfoInsideChat: false,
        promptTextInfoInsideChat: false,
        customPromptTemplateToggle: '',
        globalChatVariables: {},
        mainPrompt: '',
        additionalPrompt: '',
        globalNote: '',
        jailbreak: '',
        jailbreakToggle: false,
        chainOfThought: false,
        personaPrompt: false,
        promptPreprocess: false,
        descriptionPrefix: '',
        formatingOrder: [],
        bias: [],
        outputImageModal: false,
        rememberToolUsage: false,
        removeIncompleteResponse: false,
        streamingDisplayOptimizationMode: 'off',
        autoContinueMinTokens: 0,
        autoContinueChat: false,
        igpPrompt: '',
        notification: false,
        ttsAutoSpeech: false,
        supaModelType: 'none',
        hanuraiEnable: false,
        hypav2: false,
        hypaV3: false,
        inlayErrorResponse: false,
        plugins: [],
    } as unknown as Database
}

function deferred() {
    let resolve!: () => void
    const promise = new Promise<void>(done => { resolve = done })
    return { promise, resolve }
}

function createAccess(flushPendingData = flushPendingDataLocally): PluginDatabaseAccess {
    return createProductionPluginDatabaseAccess({
        owner: 'public-setter-fixture',
        getLiveRuntime: getPersistentDataRuntime,
        getPersistentRevision,
        commitPersistentUnitIntent,
        flushPendingData,
        assertPersistentMutationAllowed,
        getStorageAuthorityEpoch: getPersistentStorageAuthorityEpoch,
        getCompatibilityDatabase: getDatabase,
        getSelectedCharacterId: () => getDatabase().characters[get(selectedCharID)]?.chaId ?? null,
        captureSelectedConversationTarget,
        acquireCompleteConversation,
        refreshSelectedConversationAfterReplacement,
        invalidateActiveConversationSession,
        reportIdentityReplacementRejected: vi.fn(),
        getNavigationGeneration: getPersistentNavigationGeneration,
        readPluginStorageSnapshot: async () => ({}),
        snapshot: <T>(value: T) => $state.snapshot(value) as T,
    })
}

async function install(initial: Database) {
    if (!fixture.store) {
        fixture.store = new IndexedDbPersistentDataStore(storeName, factory, IDBKeyRange)
        await fixture.store.open()
        await fixture.store.replaceFromDatabase(initial)
    } else {
        selectedCharID.set(0)
        const lease = await acquireCompleteConversation('public-setter-reset', captureSelectedConversationTarget())
        try { await replacePersistentDatabase(initial, 'public-setter-reset') }
        finally { lease.release() }
    }
    setDatabaseLite(initial)
    selectedCharID.set(0)
    await initializeActiveWorkingSet(getDatabase())
}


const setters = ['setChatToIndex', 'setCharacterToIndex', 'setCurrentCharacter', 'setDatabase'] as const
type Setter = typeof setters[number]
const rows = () => [
    { role: 'user', data: 'one', chatId: 'a' },
    { role: 'char', data: 'two', chatId: 'b' },
    { role: 'user', data: 'three', chatId: 'c' },
] as Message[]
interface Case {
    name: string
    chats?: number
    group?: boolean
    before?: () => void | Promise<void>
    change: (chat: Chat, character: PluginCompleteCharacter) => void
    during?: () => void | Promise<void>
}
const editRow = (index: number, data: string) => {
    const at = captureSelectedConversationTarget()!
    const session = getActiveConversationSession()
    if (session) { session.edit(session.locate(index), { ...session.readMessage(session.locate(index)), data }); return 'session' }
    const shell = getDatabase().characters[0].chats.find(chat => chat.id === at.conversationId)!
    const local = { ...$state.snapshot(shell), message: rows() } as Chat
    const controller = captureWindowedConversationMutationController(at, local, 0)
    if (!controller) throw new Error('no controller')
    if (!controller.applyRange(index, 1, [{ ...local.message[index], data }], 'edit')) throw new Error('edit refused')
    return 'overlay'
}
const open = () => getDatabase().characters[0].chats.find(chat => chat.id === target.conversationId)!
const newChat = (data: string) => ({ id: 'new', name: 'NEW', note: '', localLore: [], fmIndex: -1, message: [{ role: 'user', data, chatId: 'n' }] }) as unknown as Chat
const addChat = () => { editWindowedChatList(captureSelectedConversationTarget()!, character => { character.chats.push(newChat('new row')); return null }) }
const cases: Case[] = [
    { name: 'name only', change: chat => { chat.name = 'Plugin' } },
    { name: 'nothing changed', change: () => {} },
    { name: 'name only, message edited during', change: chat => { chat.name = 'Plugin' }, during: () => { editRow(1, 'USER EDIT') } },
    { name: 'name only, message edited and unsaved before', before: () => { editRow(1, 'USER EDIT') }, change: chat => { chat.name = 'Plugin' } },
    { name: 'row changed', change: chat => { chat.message[0].data = 'PLUGIN ROW' } },
    { name: 'row changed, other row edited during', change: chat => { chat.message[0].data = 'PLUGIN ROW' }, during: () => { editRow(1, 'USER EDIT') } },
    { name: 'row added', change: chat => { chat.message.push({ role: 'char', data: 'PLUGIN ADD', chatId: 'p' }) } },
    { name: 'rows removed', change: chat => { chat.message = [] } },
    { name: 'row removed', change: chat => { chat.message.splice(1, 1) } },
    { name: 'row without id', change: chat => { delete chat.message[1].chatId } },
    { name: 'note unsaved before', before: () => { open().note = 'USER NOTE' }, change: chat => { chat.name = 'Plugin' } },
    { name: 'note removed', change: chat => { delete (chat as any).note } },
    { name: 'note edited during', change: chat => { chat.name = 'Plugin' }, during: () => { open().note = 'USER NOTE' } },
    { name: 'two chats, name only, edited during', chats: 2, change: chat => { chat.name = 'Plugin' }, during: () => { editRow(1, 'USER EDIT') } },
    { name: 'two chats, order changed during', chats: 2, change: chat => { chat.name = 'Plugin' }, during: () => {
        editWindowedChatList(captureSelectedConversationTarget()!, character => { character.chats.reverse(); return null }) } },
    { name: 'two chats, other chat deleted during', chats: 2, change: chat => { chat.name = 'Plugin' }, during: () => {
        editWindowedChatList(captureSelectedConversationTarget()!, character => { character.chats = character.chats.filter(chat => chat.id === target.conversationId); return null }) } },
    { name: 'two chats, other chat deleted and unsaved before', chats: 2, before: () => {
        editWindowedChatList(captureSelectedConversationTarget()!, character => { character.chats = character.chats.filter(chat => chat.id === target.conversationId); return null }) },
        change: (chat, character) => { chat.name = 'Plugin'; character.chats = character.chats.filter(value => value.id === target.conversationId) } },
    { name: 'two chats, new chat added and unsaved before', chats: 1, before: () => {
        editWindowedChatList(captureSelectedConversationTarget()!, character => { character.chats.push({ id: 'new', name: 'NEW', note: '', localLore: [], fmIndex: -1, message: [{ role: 'user', data: 'new row', chatId: 'n' }] } as unknown as Chat); return null }) },
        change: chat => { chat.name = 'Plugin' } },
    ...[1, 2].flatMap(count => [false, true].flatMap(changed => (['before', 'during'] as const).map((when): Case => ({
        name: `${count} chats, new chat ${changed ? 'changed' : 'returned'} by the plugin, added ${when}`, chats: count,
        [when]: addChat,
        change: (chat, character) => { chat.name = 'Plugin'; character.chats.push(newChat(changed ? 'PLUGIN ROW' : 'new row')) } })))),
    { name: '2 chats, new chat unknown to the plugin, added before', chats: 2, before: addChat, change: chat => { chat.name = 'Plugin' } },
    { name: '1 chats, new chat unknown to the plugin, added during', chats: 1, during: addChat, change: chat => { chat.name = 'Plugin' } },
    { name: '1 chats, plugin removes a saved chat', chats: 2, change: (chat, character) => { character.chats = character.chats.slice(0, 1) } },
    { name: '1 chats, plugin adds a chat', chats: 1, change: (chat, character) => { character.chats.push(newChat('PLUGIN CHAT')) } },
    { name: 'group, name only, edited during', group: true, change: chat => { chat.name = 'Plugin' }, during: () => { editRow(1, 'USER EDIT') } },
    { name: 'script state', change: chat => { chat.scriptstate = { $hp: '3' } }, during: () => { editRow(2, 'USER EDIT') } },
]

function initialLibrary(entry: Case): Database {
    const initial = database()
    const owner = initial.characters[0] as any
    owner.chats[0].message = rows()
    if (entry.group) Object.assign(owner, { type: 'group', characters: [], characterTalks: [], characterActive: [] })
    for (let index = 1; index < (entry.chats ?? 1); index++)
        owner.chats.push({ ...structuredClone(owner.chats[0]), id: `chat-${index}`, name: `Chat ${index}`, message: [{ role: 'user', data: `row of ${index}`, chatId: `x${index}` }] })
    initial.characters.push({ ...structuredClone(owner), type: 'character', chaId: 'character-b', name: 'Character B',
        chats: [{ ...structuredClone(owner.chats[0]), id: 'chat-b', message: [{ role: 'user', data: 'other', chatId: 'other' }] }] })
    return initial
}

const line = (value: unknown) => {
    const text = JSON.stringify(value)
    if (process.env.EXEC_OUT) appendFileSync(`${process.env.EXEC_OUT}/${process.env.ZZ ?? 'log'}.txt`, text + '\n')
    console.info(text)
}

describe('saves without an earlier read of the open chat', () => {
    beforeEach(() => { vi.spyOn(console, 'log').mockImplementation(() => undefined); vi.spyOn(console, 'debug').mockImplementation(() => undefined) })
    afterEach(() => { vi.restoreAllMocks(); selectedCharID.set(-1) })
    const all = cases.flatMap(entry => setters.map(setter => ({ entry, setter, title: `${entry.name} / ${setter}` })))
    it.each(all)('$title', async ({ entry, setter }) => {
        const initial = initialLibrary(entry)
        const submittedLibrary = structuredClone(initial)
        await install(initial)
        const mode = getSelectedConversationMode()
        const partial = isMetadataOnlySelectedConversation(open())
        expect(Object.hasOwn($state.snapshot(open()), 'message')).toBe(!partial)
        let entered!: () => void, release!: () => void
        const flushing = new Promise<void>(done => { entered = done }), held = new Promise<void>(done => { release = done })
        let first = true
        const access = createProductionPluginDatabaseAccess({
            owner: 'review', getLiveRuntime: getPersistentDataRuntime, getPersistentRevision,
            commitPersistentUnitIntent: async (...args) => {
                if (setter === 'setDatabase' && first) { first = false; entered(); await held }
                return commitPersistentUnitIntent(...args)
            },
            flushPendingData: async reason => { if (first) { first = false; entered(); await held } await flushPendingDataLocally(reason) },
            assertPersistentMutationAllowed, getStorageAuthorityEpoch: getPersistentStorageAuthorityEpoch,
            getCompatibilityDatabase: getDatabase,
            getSelectedCharacterId: () => getDatabase().characters[get(selectedCharID)]?.chaId ?? null,
            captureSelectedConversationTarget, acquireCompleteConversation, refreshSelectedConversationAfterReplacement,
            invalidateActiveConversationSession, reportIdentityReplacementRejected: vi.fn(),
            getNavigationGeneration: getPersistentNavigationGeneration, readPluginStorageSnapshot: async () => ({}),
            snapshot: <T>(value: T) => $state.snapshot(value) as T,
        })
        const commits: unknown[] = []
        const originalCommit = fixture.store.commit.bind(fixture.store)
        vi.spyOn(fixture.store, 'commit').mockImplementation(async (input: any) => {
            commits.push([(input.unitMutations ?? []).map((unit: any) => `${unit.type} ${unit.key}`), (input.conversations ?? []).map((value: any) => `${value.type}:${value.conversationId ?? value.conversation?.id}:${value.start}-${value.deleteCount}+${value.messages?.length}`)])
            return originalCommit(input)
        })
        await entry.before?.()
        const character = submittedLibrary.characters[0] as unknown as PluginCompleteCharacter
        entry.change(character.chats[0], character)
        const context = { pluginName: 'review', signal: new AbortController().signal }
        const writing = (setter === 'setChatToIndex' ? access.setChatToIndex(0, 0, character.chats[0], context)
            : setter === 'setCharacterToIndex' ? access.setCharacterToIndex(0, character, context)
            : setter === 'setCurrentCharacter' ? access.setCurrentCharacter(character, context)
            : access.setDatabase({ characters: submittedLibrary.characters } as any, ['characters']))
            .then(() => 'saved', (error: Error) => `${error.name}: ${error.message}`)
        await Promise.race([flushing, writing])
        let how: unknown
        try { how = await entry.during?.() } catch (error) { how = String(error) }
        release()
        const result = await writing
        await flushPendingDataLocally('review')
        const reopened = new IndexedDbPersistentDataStore(storeName, factory, IDBKeyRange)
        await reopened.open()
        const page = await reopened.queryConversations({ characterId: target.characterId, order: 'configured', limit: 100 })
        const stored = []
        for (const item of page.items) {
            const chat = (await reopened.readConversation(target.characterId, item.id))!.value
            stored.push([chat.id, chat.name, chat.note, chat.scriptstate, chat.message.map(message => `${message.chatId}=${message.data}`)])
        }
        const other = (await reopened.readConversation('character-b', 'chat-b'))!.value
        const live = getDatabase().characters[0].chats.map(chat => [chat.id, chat.name, chat.note])
        const again = await access.getCharacterFromIndex(0, context)
        line({ case: entry.name, setter, mode, partial, result, how, stored, live, other: other.message.length,
            seen: again?.chats.map(chat => [chat.id, chat.message.length]), commits })
        access.closeReadBaselines()
    }, 30_000)
})

describe('listener projection', () => {
    it.each(['full', 'current'] as const)('%s history of a chat beside the open one', async history => {
        const initial = initialLibrary({ name: '', chats: 3, change: () => {} })
        await install(initial)
        const live = getDatabase().characters[0]
        const projector = createProductionPluginChatOutputProjector(value => $state.snapshot(value) as any)
        const reply = { ...structuredClone(initialLibrary({ name: '', chats: 3, change: () => {} }).characters[0].chats[1]) }
        const result = await projector({ characterId: target.characterId, conversationId: 'chat-1', liveCharacter: live as any, liveConversation: reply, windowStart: 0, history })
            .then(value => value.char.chats.map(chat => [chat.id, (chat as any).message?.length ?? null, chat.name]), (error: Error) => `${error.name}: ${error.message}`)
        line({ case: 'projector', history, partial: isMetadataOnlySelectedConversation(live.chats[0]), result })
    })
})
