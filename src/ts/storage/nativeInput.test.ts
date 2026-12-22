import { readFileSync } from 'node:fs'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'

const native = vi.hoisted(() => ({ invoke: vi.fn(), scripts: vi.fn() }))
vi.mock('@tauri-apps/api/core', async original => ({ ...await original<typeof import('@tauri-apps/api/core')>(), invoke: native.invoke } satisfies typeof import('@tauri-apps/api/core')))
vi.mock('../process/nativeInteraction', () => ({ runInputInteraction: native.scripts } satisfies Partial<typeof import('../process/nativeInteraction')>))
vi.mock('../parser/parser.svelte', async () => (await import('../parser/parser.testSupport')).parserStubModule())
import { language } from '../../lang'
import { alertStore, CharEmotion, CurrentTriggerIdStore, ReloadChatPointer, selectedCharID } from '../stores.svelte'
import { pluginV2 } from '../plugins/plugins.svelte'
import type { Database, Message } from './database.svelte'
import { appVer, getDatabase, normalizeDatabaseDefaults, setDatabaseLite } from './database.svelte'
import { captureNativeInputHost, runNativeInput, type NativeInputHost, type NativeInputReply, type NativeInputSubmit } from './nativeInput'
import { ConversationSessionInactiveError } from './activeConversationSession'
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
    native.scripts.mockReset()
    workingSetResidency.clear()
    CharEmotion.set({})
    alertStore.set({ type: 'none', msg: '' })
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

    it('shows the timeout and ends without replay when the revision changes after Lua', async () => {
        const { runtime } = await inputRuntime()
        native.invoke.mockResolvedValue({ kind: 'stale', reason: 'revision-after-lua', luaInputNotice: { kind: 'timeout' } })
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'ended', stored: false,
            message: language.chatConversationActionFailed })
        expect(requests()).toHaveLength(1)
        expect(get(alertStore)).toMatchObject({ type: 'toast', msg: language.risuNest.scriptTimeout })
    })

    it('tells the user that a limit left an input rule out of the stored row', async () => {
        const { store, runtime } = await inputRuntime()
        native.invoke.mockImplementation(async (_command, { request }) => ({ ...await commitInput(store, request), regexTimeoutNotice: true }))
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'stored' })
        expect(get(alertStore)).toMatchObject({ type: 'toast', msg: language.regexScriptTimeout })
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

    it('keeps the input and says why while a receive without its connection holds the library', async () => {
        const { runtime } = await inputRuntime()
        vi.spyOn(runtime, 'receiveInterrupted').mockResolvedValue(true)
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'ended', stored: false,
            message: language.risuNest.nativeGeneration.receiveInterrupted })
        expect(native.invoke).not.toHaveBeenCalled()
    })
})

describe('runNativeInput with scripts that need the page', () => {
    const interactive = { kind: 'interactive', name: 'trigger-effect-showAlert' }

    it('runs the scripts as an interaction, then the rest of the stage over their text', async () => {
        const { store, runtime } = await inputRuntime()
        native.invoke.mockResolvedValueOnce(interactive).mockImplementation(async (_command, { request }) => commitInput(store, request))
        native.scripts.mockResolvedValue({ kind: 'ended', text: '' })
        const generation = { signal: new AbortController().signal, reservation: { isCurrent: () => true, release: () => {} } }
        await expect(runNativeInput(runtime, { ...SUBMIT, ...generation })).resolves.toEqual({ kind: 'stored' })
        expect(native.scripts.mock.calls).toEqual([['hello {{user}}', generation]])
        expect(requests().map(request => [request.phase, request.text])).toEqual([[undefined, 'hello {{user}}'], ['chained', '']])
        expect(liveRows()).toEqual(['m1', 'm2', 'native-row'])
    })

    it.each([
        ['the interaction declines too', async () => ({ kind: 'declined', name: 'lua-std:collectgarbage' }), { kind: 'declined', name: 'lua-std:collectgarbage' }],
        ['a script throws', async () => { throw new Error('Synthetic boom') }, { kind: 'ended', stored: false, message: 'Synthetic boom' }],
        ['the conversation was left', async () => { throw new ConversationSessionInactiveError() }, { kind: 'ended', stored: false, message: null }],
    ])('does not store the input when %s', async (_name, scripts, outcome) => {
        const { runtime } = await inputRuntime()
        native.invoke.mockResolvedValueOnce(interactive)
        native.scripts.mockImplementation(scripts)
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual(outcome)
        expect(requests()).toHaveLength(1)
    })

    it('ends without the input when the send stops during a script', async () => {
        const { runtime } = await inputRuntime()
        native.invoke.mockResolvedValueOnce(interactive)
        const stop = new AbortController()
        native.scripts.mockImplementation(async () => { stop.abort(); return { kind: 'ended', text: 'late' } })
        await expect(runNativeInput(runtime, { ...SUBMIT, signal: stop.signal })).resolves.toEqual({ kind: 'ended', stored: false, message: null })
        expect(requests()).toHaveLength(1)
    })
})

describe('runNativeInput with editinput plugin handlers', () => {
    afterEach(() => { pluginV2.editinput.clear() })

    const withHandlers = (count: number, extra: Partial<NativeInputSubmit> = {}): NativeInputSubmit =>
        ({ ...SUBMIT, host: { ...HOST, plugins: { settled: true, editInput: count } }, ...extra })
    const inputRequests = () => native.invoke.mock.calls.filter(([command]) => command === 'native_script_input')
        .map(([, args]) => (args as { request: InputRequest }).request)

    const chat = () => getDatabase().characters[1].chats[0]

    async function commitTrigger(store: PersistentDataStore, request: InputRequest): Promise<Extract<NativeInputReply, { kind: 'committed' }>> {
        const key = JSON.stringify(['conversation', TARGET.characterId, TARGET.conversationId, 'scriptstate'])
        const { revision } = await store.commit({
            expectedRevision: request.expectedRevision,
            unitMutations: [{ type: 'set', key, value: { $a: '1' } }],
            conversations: [{ type: 'replace-range', ...TARGET, start: 1, deleteCount: 1, messages: [row('m2', 'Edited.')] }],
        })
        return { kind: 'committed', revision, affectedUnitKeys: [MESSAGES_KEY, key], emotions: [] }
    }

    /**
     * Native's side: the `handlers` call offers its text to this WebView's handlers once and replies with their answer,
     * a withdrawal before delivery cancels it, and a `stopped` call returns its emotions.
     */
    function handlersNative(store: PersistentDataStore, onDelivery?: () => void) {
        let offered: { text: string; delivered: boolean; reply: (reply: NativeInputReply) => void } | null = null
        native.invoke.mockImplementation(async (command: string, args: { request: InputRequest } & Record<string, unknown>) => {
            if (command === 'native_script_input') {
                const { request } = args
                if (request.phase === 'trigger') return { kind: 'unchanged', revision: request.expectedRevision }
                if (request.phase === 'handlers') {
                    return new Promise<NativeInputReply>(resolve => { offered = { text: request.text as string, delivered: false, reply: resolve } })
                }
                return request.phase === 'stopped' ? { kind: 'cancelled', emotions: [['happy', 'happy.png']] } : commitInput(store, request)
            }
            expect(command).toBe('native_script_input_host_exchange')
            const current = offered
            if (!current) return { state: 'closed' }
            if (args.end === 'withdraw' && !current.delivered) {
                offered = null
                current.reply({ kind: 'cancelled', emotions: [] })
                return { state: 'cancelled', id: '1' }
            }
            const answer = args.answer as { text: string } | null
            if (answer) {
                offered = null
                const { ok, value, message } = JSON.parse(answer.text)
                current.reply(ok ? { kind: 'chained', text: value ?? current.text } : { kind: 'failed', name: 'plugin', message })
                return { state: 'closed' }
            }
            if (args.serve && !current.delivered) {
                current.delivered = true
                onDelivery?.()
                return { state: 'call', id: '1', call: { kind: 'script', mode: 'editinput', text: current.text } }
            }
            return new Promise(resolve => setTimeout(() => resolve({ state: 'idle' }), 5))
        })
    }

    it('adopts the trigger before the handlers, then saves their edits before the last call even if a reply is lost', async () => {
        const { store, runtime } = await inputRuntime()
        const before = runtime.revision
        handlersNative(store)
        const invoke = native.invoke.getMockImplementation()!
        const replies = new Map<string, NativeInputReply>()
        native.invoke.mockImplementation(async (command, args) => {
            const request = args.request as InputRequest | undefined
            if (!request || (request.phase !== 'trigger' && request.phase !== 'chained')) return invoke(command, args)
            if (replies.has(request.requestId)) return replies.get(request.requestId)
            replies.set(request.requestId, request.phase === 'trigger'
                ? { ...await commitTrigger(store, request), text: 'Lua {{user}}', luaInputTriggerNotice: { kind: 'error' }, redraw: { rows: [900] } }
                : await commitInput(store, request))
            throw new Error('Lost commit reply')
        })
        const seen: unknown[] = []
        const drawnOver: unknown[] = []
        ReloadChatPointer.set({})
        const stopWatching = ReloadChatPointer.subscribe(rows => { if (rows[900]) drawnOver.push([rows[900], chat().scriptstate?.$a]) })
        pluginV2.editinput.add(text => {
            seen.push([chat().message.at(-1)?.data, chat().scriptstate?.$a, text, get(alertStore).msg])
            chat().scriptstate = { $a: 'h' }
            runtime.markPersistentDataDirty(1)
            return text.replace('Lua', 'hello')
        })

        await expect(runNativeInput(runtime, withHandlers(1))).resolves.toEqual({ kind: 'stored' })
        stopWatching()
        expect(seen).toEqual([['Edited.', '1', 'Lua {{user}}', language.risuNest.luaInputTriggerError]])
        expect(drawnOver[0]).toEqual([1, '1'])
        expect(get(ReloadChatPointer)[900]).toBe(1)
        alertStore.set({ type: 'none', msg: '' })
        expect(alertStore.hasDialogs()).toBe(false)
        const [trigger, retry, handlers, chained, last] = inputRequests()
        expect(retry).toEqual(trigger)
        expect(last).toEqual(chained)
        expect(new Set([trigger.requestId, handlers.requestId, chained.requestId]).size).toBe(3)
        expect([trigger.expectedRevision, handlers.expectedRevision, chained.expectedRevision]).toEqual([before, before + 1, before + 2])
        const saved = (await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value
        expect(saved.scriptstate).toEqual({ $a: 'h' })
        expect(saved.message.map(message => message.data)).toEqual(['m1 row', 'Edited.', 'hello User'])
    })

    it('keeps empty Lua text and reports the listener error before plugins without a trigger commit', async () => {
        const { store, runtime } = await inputRuntime()
        handlersNative(store)
        native.invoke.mockResolvedValueOnce({ kind: 'unchanged', revision: runtime.revision, text: '', luaInputNotice: { kind: 'error' } })
        const seen: unknown[] = []
        pluginV2.editinput.add(text => {
            seen.push([text, get(alertStore).msg])
            return text + 'hello {{user}}'
        })
        await expect(runNativeInput(runtime, withHandlers(1))).resolves.toEqual({ kind: 'stored' })
        expect(seen).toEqual([['', language.risuNest.luaInputError]])
        expect(inputRequests().at(-1)).toMatchObject({ phase: 'chained', text: 'hello {{user}}' })
    })

    // The Rust replay of these recorded cases holds the native reply to the same `text`.
    const recorded = (JSON.parse(readFileSync('tests/fixtures/rust-core/input/stage.expected.json', 'utf8')) as
        { cases: { id: string, result: { lua?: { text: string } } }[] }).cases.flatMap(({ id, result }) => result.lua ? [{ id, text: result.lua.text }] : [])
    it.each(recorded)('gives the plugin handlers the text the input listeners of $id returned', async ({ text }) => {
        const { store, runtime } = await inputRuntime()
        handlersNative(store)
        native.invoke.mockResolvedValueOnce({ kind: 'unchanged', revision: runtime.revision, text })
        const seen: string[] = []
        pluginV2.editinput.add(value => { seen.push(value); return `${value}:plugin` })
        await expect(runNativeInput(runtime, withHandlers(1))).resolves.toEqual({ kind: 'stored' })
        expect(seen).toEqual([text])
        expect(inputRequests().at(-1)).toMatchObject({ phase: 'chained', text: `${text}:plugin` })
    })

    it('runs the handlers outside the paused writes, then the stage over their text', async () => {
        const { store, runtime } = await inputRuntime()
        handlersNative(store)
        let paused = 0
        const pause = runtime.withPausedPersistentWrites.bind(runtime)
        vi.spyOn(runtime, 'withPausedPersistentWrites').mockImplementation((reason, operation) => pause(reason, async (token) => {
            paused++
            try { return await operation(token) } finally { paused-- }
        }))
        const seen: [string, number][] = []
        pluginV2.editinput.add(async (text) => { seen.push([text, paused]); return `${text} [first]` })
        pluginV2.editinput.add((text) => { seen.push([text, paused]); return `${text} [second]` })

        const width = vi.spyOn(window, 'innerWidth', 'get').mockReturnValue(390)
        const height = vi.spyOn(window, 'innerHeight', 'get').mockReturnValue(844)
        CurrentTriggerIdStore.set('clicked-input')
        const host = captureNativeInputHost()
        CurrentTriggerIdStore.set(null)
        width.mockReturnValue(844)
        height.mockReturnValue(390)
        await expect(runNativeInput(runtime, { ...SUBMIT, host })).resolves.toEqual({ kind: 'stored' })
        const cbs = { screenWidth: 390, screenHeight: 844, appVersion: appVer,
            language: getDatabase().language, browserLanguage: navigator.language }
        for (const request of inputRequests()) expect(request).toMatchObject({ host: { cbs: { ...cbs, triggerId: 'clicked-input' } } })
        expect(captureNativeInputHost().cbs).toStrictEqual({ ...cbs, screenWidth: 844, screenHeight: 390, localeFormats: host.cbs?.localeFormats })
        expect(seen).toEqual([['hello {{user}}', 0], ['hello {{user}} [first]', 0]])
        const [trigger, handlers, rest] = inputRequests()
        expect(trigger).toMatchObject({ phase: 'trigger', text: 'hello {{user}}' })
        expect(handlers).toMatchObject({ phase: 'handlers', text: 'hello {{user}}', host: { plugins: { editInput: 2 } } })
        expect(rest).toMatchObject({ phase: 'chained', text: 'hello {{user}} [first] [second]' })
        expect(inputRequests()).toHaveLength(3)
        expect(liveRows()).toEqual(['m1', 'm2', 'native-row'])
    })

    it('hands the text of scripts that ran as an interaction to the handlers', async () => {
        const { store, runtime } = await inputRuntime()
        handlersNative(store)
        native.invoke.mockResolvedValueOnce({ kind: 'interactive', name: 'trigger-effect-showAlert' })
        native.scripts.mockResolvedValue({ kind: 'ended', text: 'scripted' })
        pluginV2.editinput.add(text => `${text} [handled]`)
        await expect(runNativeInput(runtime, withHandlers(1))).resolves.toEqual({ kind: 'stored' })
        expect(inputRequests().map(request => [request.phase, request.text])).toEqual([['trigger', 'hello {{user}}'], ['handlers', 'scripted'],
            ['chained', 'scripted [handled]']])
    })

    it('allows only the initial static decline to return the submit to TypeScript', async () => {
        const { store, runtime } = await inputRuntime()
        const declined = { kind: 'declined', name: 'preset' }
        native.invoke.mockResolvedValueOnce(declined)
        await expect(runNativeInput(runtime, withHandlers(1))).resolves.toEqual(declined)
        expect(inputRequests().map(request => request.phase)).toEqual(['trigger'])

        let current = true
        native.invoke.mockImplementationOnce(async () => {
            current = false
            return declined
        })
        await expect(runNativeInput(runtime, withHandlers(1, { stopped: () => !current })))
            .resolves.toEqual({ kind: 'ended', stored: false, message: null })

        handlersNative(store)
        native.invoke.mockImplementationOnce((_command, { request }) => commitTrigger(store, request)).mockResolvedValueOnce(declined)
        await expect(runNativeInput(runtime, withHandlers(1))).resolves.toEqual({ kind: 'ended', stored: false, message: 'Native generation input: preset' })
        expect(chat().scriptstate).toEqual({ $a: '1' })
    })

    it('keeps the composer when a trigger commit requires a refresh', async () => {
        const { store, runtime } = await inputRuntime()
        native.invoke.mockImplementationOnce((_command, { request }) => commitTrigger(store, request))
        vi.spyOn(runtime, 'adoptNativeScriptCommitInQueue').mockRejectedValueOnce(new Error('Refresh required'))
        await expect(runNativeInput(runtime, withHandlers(1))).resolves.toEqual({ kind: 'ended', stored: false, message: null })
        expect(inputRequests().map(request => request.phase)).toEqual(['trigger'])
        expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
    })

    it('ends with the text of a handler that throws and keeps the trigger edits', async () => {
        const { store, runtime } = await inputRuntime()
        handlersNative(store)
        native.invoke.mockImplementationOnce((_command, { request }) => commitTrigger(store, request))
        pluginV2.editinput.add(() => { throw new Error('Synthetic handler failure.') })

        await expect(runNativeInput(runtime, withHandlers(1))).resolves.toEqual({ kind: 'ended', stored: false, message: 'Synthetic handler failure.' })
        expect(inputRequests().map(request => request.phase)).toEqual(['trigger', 'handlers'])
        expect(chat().scriptstate).toEqual({ $a: '1' })
        expect(liveRows()).toEqual(['m1', 'm2'])
    })

    it('ends after adopting the trigger if the conversation changed before delivery', async () => {
        const { store, runtime } = await inputRuntime()
        native.invoke.mockImplementationOnce(async (_command, { request }) => {
            const reply = await commitTrigger(store, request)
            selectedCharID.set(0)
            return reply
        })
        await expect(runNativeInput(runtime, withHandlers(1, { stopped: () => get(selectedCharID) !== 1 })))
            .resolves.toEqual({ kind: 'ended', stored: false, message: null })
        expect(inputRequests().map(request => request.phase)).toEqual(['trigger'])
        expect((await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value.scriptstate).toEqual({ $a: '1' })
    })

    it('skips the handler when the selection changes while waiting for the host call', async () => {
        const { store, runtime } = await inputRuntime()
        handlersNative(store, () => selectedCharID.set(0))
        const handler = vi.fn((text: string) => text)
        pluginV2.editinput.add(handler)
        await expect(runNativeInput(runtime, withHandlers(1, { stopped: () => get(selectedCharID) !== 1 })))
            .resolves.toEqual({ kind: 'ended', stored: false, message: null })
        expect(handler).not.toHaveBeenCalled()
        expect(inputRequests().map(request => request.phase)).toEqual(['trigger', 'handlers'])
        expect(get(CharEmotion)).toEqual({})
    })

    it('withdraws the call on Stop before delivery and keeps the trigger edits and emotions on Stop during a handler', async () => {
        const { store, runtime } = await inputRuntime()
        handlersNative(store)
        const early = new AbortController()
        const handler = vi.fn((text: string) => `${text} [handled]`)
        pluginV2.editinput.add(handler)
        const pause = runtime.withPausedPersistentWrites.bind(runtime)
        const stopDuringPause = vi.spyOn(runtime, 'withPausedPersistentWrites').mockImplementation((reason, operation) =>
            pause(reason, async (token) => { try { return await operation(token) } finally { if (inputRequests().at(-1)?.phase === 'handlers') early.abort() } }))
        await expect(runNativeInput(runtime, withHandlers(1, { signal: early.signal, stopped: () => early.signal.aborted })))
            .resolves.toEqual({ kind: 'ended', stored: false, message: null })
        expect(handler).not.toHaveBeenCalled()
        stopDuringPause.mockRestore()

        native.invoke.mockClear()
        native.invoke.mockImplementationOnce((_command, { request }) => commitTrigger(store, request))
        const late = new AbortController()
        handler.mockImplementation((text) => { late.abort(); return `${text} [handled]` })
        await expect(runNativeInput(runtime, withHandlers(1, { signal: late.signal, stopped: () => late.signal.aborted })))
            .resolves.toEqual({ kind: 'ended', stored: false, message: null })
        expect(inputRequests().map(request => [request.phase, request.text])).toEqual([['trigger', 'hello {{user}}'],
            ['handlers', 'hello {{user}}'], ['stopped', 'hello {{user}} [handled]']])
        expect(chat().scriptstate).toEqual({ $a: '1' })
        expect(chat().message.at(-1)?.data).toBe('Edited.')
        expect(get(CharEmotion)['char-b']).toEqual([['happy', 'happy.png', expect.any(Number)]])
        expect(liveRows()).toEqual(['m1', 'm2'])
    })
})
