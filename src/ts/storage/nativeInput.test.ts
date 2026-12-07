import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'

const native = vi.hoisted(() => ({ invoke: vi.fn() }))
vi.mock('@tauri-apps/api/core', async original => ({ ...await original<typeof import('@tauri-apps/api/core')>(), invoke: native.invoke } satisfies typeof import('@tauri-apps/api/core')))
vi.mock('../parser/parser.svelte', async () => (await import('../parser/parser.testSupport')).parserStubModule())
import { language } from '../../lang'
import { CharEmotion, selectedCharID } from '../stores.svelte'
import type { Database, Message } from './database.svelte'
import { getDatabase, normalizeDatabaseDefaults, setDatabaseLite } from './database.svelte'
import { runNativeInput, type NativeInputHost, type NativeInputReply, type NativeInputSubmit } from './nativeInput'
import type { PersistentDataStore } from './persistentDataStore'
import { createPersistentDataRuntime, type PersistentDataRuntime } from './persistentDataRuntime'
import { createProductionStateAdapter } from './persistentDataRuntime.svelte'
import { projectCompleteScalableWorkingSet } from './workingSetCatalog'
import { workingSetResidency } from './workingSetResidency'
import { createPersistentStoreHarness } from '../../../tests/support/persistentStoreHarness'

const TARGET = { characterId: 'char-b', conversationId: 'b-chat' }
const MESSAGES_KEY = JSON.stringify(['messages', 'char-b', 'b-chat'])
const HOST: NativeInputHost = { timeZone: { transitions: [[0, 0]], end: 1 }, regexExcluded: false, plugins: { settled: true, editInput: 0 } }
const SUBMIT: NativeInputSubmit = { target: TARGET, character: { chaId: 'char-b', type: 'character' }, text: 'hello {{user}}',
    effectivePresetId: 'preset', historyWindow: { multiplier: 2 }, host: HOST }
const row = (chatId: string, data = `${chatId} row`): Message => ({ role: 'char', data, chatId })

interface InputRequest { requestId: string; expectedRevision: number; [field: string]: unknown }

afterEach(() => {
    vi.restoreAllMocks()
    native.invoke.mockReset()
    workingSetResidency.clear()
    CharEmotion.set({})
})
beforeEach(() => { workingSetResidency.setEvictionAllowed(false) })

async function inputRuntime() {
    const initial = normalizeDatabaseDefaults({} as Database)
    initial.botPresets[0].id = 'preset'
    initial.characters = [
        { type: 'character', chaId: 'char-a', name: 'char-a', chatPage: 0, chatFolders: [], globalLore: [],
            chats: [{ id: 'a-chat', name: 'a', note: '', localLore: [], message: [row('a1')] }] },
        { type: 'character', chaId: 'char-b', name: 'char-b', chatPage: 0, chatFolders: [], globalLore: [], emotionImages: [['happy', 'happy.png']],
            chats: [{ id: 'b-chat', name: 'b', note: '', localLore: [], message: [row('m1'), row('m2')] }] },
    ] as unknown as Database['characters']
    const { store } = await createPersistentStoreHarness(initial)
    const persistent = store as PersistentDataStore
    persistent.readLibraryIdentity ??= async () => 'synthetic-library'
    persistent.lwwBindingState ??= async () => ({ targetAuthority: 'synthetic-target' })
    const { revision } = await store.readRoot()
    setDatabaseLite(projectCompleteScalableWorkingSet(initial, 'char-b', revision, new Set(['char-b'])))
    selectedCharID.set(1)
    const backgroundErrors: unknown[] = []
    const runtime: PersistentDataRuntime = createPersistentDataRuntime({
        store: persistent, state: createProductionStateAdapter(), prepareDatabase: async (value) => value,
        onBackgroundError: (error) => backgroundErrors.push(error),
    })
    await runtime.initializeActiveWorkingSet(getDatabase())
    await runtime.flushPendingDataLocally('native-input-settle')
    return { store: persistent, runtime, backgroundErrors }
}

/** Native's commit for a request: the processed row appended at the end of the stored conversation. */
async function commitInput(store: PersistentDataStore, request: InputRequest, emotions: [string, string][] = []): Promise<NativeInputReply> {
    const start = (await store.readConversationMetadata(TARGET.characterId, TARGET.conversationId))!.value.totalMessages
    const { revision } = await store.commit({ expectedRevision: request.expectedRevision, conversations: [{ type: 'replace-range',
        ...TARGET, start, deleteCount: 0, messages: [{ role: 'user', data: 'hello User', time: 7, name: null, chatId: 'native-row' } as Message] }] })
    return { kind: 'committed', revision, affectedUnitKeys: [MESSAGES_KEY], emotions }
}

const requests = () => native.invoke.mock.calls.map(([command, args]) => {
    expect(command).toBe('native_script_input')
    return (args as { request: InputRequest }).request
})
const liveRows = () => getDatabase().characters[1].chats[0].message.map((message) => message.chatId)

describe('runNativeInput', () => {
    it('adopts a committed input once and records its emotions after the adoption', async () => {
        const { store, runtime, backgroundErrors } = await inputRuntime()
        const before = runtime.revision
        native.invoke.mockImplementation(async (_command, { request }) => commitInput(store, request, [['happy', 'happy.png']]))
        const adopt = vi.spyOn(runtime, 'adoptNativeScriptCommitInQueue')
        const recordedAt: number[] = []
        const stop = CharEmotion.subscribe((value) => { if (value['char-b']) recordedAt.push(runtime.revision) })

        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'stored' })
        stop()
        expect(requests()).toEqual([{ requestId: expect.any(String), ...TARGET, expectedRevision: before, libraryIdentity: 'synthetic-library',
            bindingAuthority: 'synthetic-target', effectivePresetId: 'preset', text: 'hello {{user}}', historyWindow: { multiplier: 2 }, host: HOST }])
        expect(adopt).toHaveBeenCalledOnce()
        expect(adopt.mock.calls[0][1]).toMatchObject({ ...TARGET, expectedRevision: before, revision: before + 1, affectedUnitKeys: [MESSAGES_KEY] })
        expect(runtime.revision).toBe(before + 1)
        expect(liveRows()).toEqual(['m1', 'm2', 'native-row'])
        expect(recordedAt).toEqual([before + 1])
        expect(get(CharEmotion)['char-b']).toEqual([['happy', 'happy.png', expect.any(Number)]])
        expect(backgroundErrors).toEqual([])
    })

    it('asks again for a lost reply under the same request ID and adopts the one commit', async () => {
        const { store, runtime } = await inputRuntime()
        const replies = new Map<string, NativeInputReply>()
        let lost = true
        native.invoke.mockImplementation(async (_command, { request }) => {
            const reply = replies.get(request.requestId) ?? await commitInput(store, request)
            replies.set(request.requestId, reply)
            if (lost) {
                lost = false
                throw new Error('Synthetic lost reply')
            }
            return reply
        })
        const adopt = vi.spyOn(runtime, 'adoptNativeScriptCommitInQueue')

        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'stored' })
        const [first, second] = requests()
        expect(second).toEqual(first)
        expect(requests()).toHaveLength(2)
        expect(adopt).toHaveBeenCalledOnce()
        expect(liveRows()).toEqual(['m1', 'm2', 'native-row'])
    })

    it('requires a refresh and keeps the composer when the replay is lost as well', async () => {
        const { runtime } = await inputRuntime()
        const before = runtime.revision
        native.invoke.mockRejectedValue({ code: 'store-error', message: 'native script input worker stopped' })

        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'ended', stored: false,
            message: 'Native generation input: native script input worker stopped' })
        expect(requests()).toHaveLength(2)
        expect(runtime.pendingWorkingSetRefreshRevision).toBe(before)
    })

    it.each([
        ['unchanged', { kind: 'unchanged', revision: 0 }, { kind: 'stored' }],
        ['declined', { kind: 'declined', name: 'trigger' }, { kind: 'declined', name: 'trigger' }],
        ['failed', { kind: 'failed', name: 'cbs.lorebook' }, { kind: 'ended', stored: false, message: 'Native generation input: cbs.lorebook' }],
        ['stale', { kind: 'stale', reason: 'protected-target' }, { kind: 'ended', stored: false, message: language.chatConversationActionFailed }],
    ] as const)('maps a %s reply without adopting anything', async (_kind, reply, outcome) => {
        const { runtime } = await inputRuntime()
        const before = runtime.revision
        native.invoke.mockResolvedValue(reply)
        const adopt = vi.spyOn(runtime, 'adoptNativeScriptCommitInQueue')

        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual(outcome)
        expect(requests()).toHaveLength(1)
        expect(adopt).not.toHaveBeenCalled()
        expect(runtime.revision).toBe(before)
        expect(liveRows()).toEqual(['m1', 'm2'])
    })

    it('runs once more under a new request ID after another revision landed first', async () => {
        const { store, runtime } = await inputRuntime()
        native.invoke.mockResolvedValueOnce({ kind: 'stale', reason: 'revision' })
            .mockImplementationOnce(async (_command, { request }) => commitInput(store, request))
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'stored' })
        const [first, second] = requests()
        expect(second.requestId).not.toBe(first.requestId)
        expect(liveRows()).toEqual(['m1', 'm2', 'native-row'])

        native.invoke.mockReset()
        native.invoke.mockResolvedValue({ kind: 'stale', reason: 'revision' })
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'ended', stored: false,
            message: language.chatConversationActionFailed })
        expect(requests()).toHaveLength(2)
    })

    it('leaves a target a native generation holds to the TypeScript stage without calling native', async () => {
        const { runtime } = await inputRuntime()
        runtime.installNativeGenerationGuard({ epoch: '7', sequence: '1' }, TARGET)
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'declined', name: 'generation-guard' })
        expect(native.invoke).not.toHaveBeenCalled()
    })
})
