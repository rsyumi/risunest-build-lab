import { readFileSync } from 'node:fs'
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { get } from 'svelte/store'

const native = vi.hoisted(() => ({ invoke: vi.fn(), scripts: vi.fn(), usesTypeScript: vi.fn<(declined?: boolean) => boolean>(), runtime: 'web' as 'web' | 'tauri',
    takeovers: undefined as ReturnType<typeof import('./commitTakeover.testSupport').holdTakeovers> | undefined }))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() => ({ runtime: native.runtime, os: 'windows' })))
vi.mock('../process/inputFallback', () => ({ usesTypeScript: native.usesTypeScript } satisfies Partial<typeof import('../process/inputFallback')>))
vi.mock('@tauri-apps/api/core', async original => ({ ...await original<typeof import('@tauri-apps/api/core')>(),
    invoke: (command: string, args?: Record<string, unknown>) => native.takeovers ? native.takeovers.invoke(rest => native.invoke(command, rest), args) : native.invoke(command, args),
} as typeof import('@tauri-apps/api/core')))
vi.mock('../process/nativeInteraction', () => ({ runInputInteraction: native.scripts } satisfies Partial<typeof import('../process/nativeInteraction')>))
vi.mock('../parser/parser.svelte', async () => (await import('../parser/parser.testSupport')).parserStubModule())
import { language } from '../../lang'
import { beginDisplayWork, installDisplayRecovery } from '../displayRecovery.svelte'
import { manualTimers, recoveryStore } from '../displayRecovery.testSupport'
import { alertStore, CharEmotion, CurrentTriggerIdStore, ReloadChatPointer, selectedCharID } from '../stores.svelte'
import { loadPlugins, pluginV2, type RisuPlugin } from '../plugins/plugins.svelte'
import { pluginStartupGate } from '../plugins/pluginStartupGate'
import type { Database, Message } from './database.svelte'
import { appVer, getDatabase, normalizeDatabaseDefaults, setDatabaseLite } from './database.svelte'
import { captureNativeInputHost, hasPendingNativeInput, runNativeInput, submitNativeInput, type NativeInputHost, type NativeInputReply, type NativeInputSubmit } from './nativeInput'
import type { CommandGeneration } from '../process/command'
import { ConversationSessionInactiveError } from './activeConversationSession'
import { holdTakeovers } from './commitTakeover.testSupport'
import type { PersistentDataStore } from './persistentDataStore'
import { getPersistentDataStore } from './persistentDataStoreFactory'
import { createPersistentDataRuntime, type PersistentDataRuntime } from './persistentDataRuntime'
import { createProductionStateAdapter } from './persistentDataRuntime.svelte'
import { deferred } from './saveCoordinator.testSupport'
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

afterEach(async () => {
    vi.restoreAllMocks()
    // Whatever became of an answer, its lease ends.
    await vi.waitFor(() => expect(native.takeovers?.open.size ?? 0).toBe(0))
    native.takeovers = undefined
    native.invoke.mockReset()
    native.scripts.mockReset()
    native.usesTypeScript.mockReset()
    native.runtime = 'web'
    workingSetResidency.clear()
    CharEmotion.set({})
    alertStore.set({ type: 'none', msg: '' })
})
beforeEach(() => { workingSetResidency.setEvictionAllowed(false) })

async function inputRuntime(windowed = false) {
    workingSetResidency.setEvictionAllowed(windowed)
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
    native.takeovers = holdTakeovers(persistent)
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

/** What another writer stores without the page: a setting and the name of the open chat. */
const storeElsewhere = async (store: PersistentDataStore, name: string) => store.commit({ expectedRevision: (await store.readRoot()).revision,
    unitMutations: [['root', 'customBackground'], ['conversation', TARGET.characterId, TARGET.conversationId, 'name']]
        .map(key => ({ type: 'set', key: JSON.stringify(key), value: name })) })

/** Native's answer to a request that names an older revision than the newest. */
const passed = async (store: PersistentDataStore, request: InputRequest): Promise<NativeInputReply | null> =>
    (await store.readRoot()).revision === request.expectedRevision ? null : { kind: 'stale', reason: 'revision' }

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

    it('has the record stored that the display of the message waits for by the time the message is stored', async () => {
        const { store, runtime } = await inputRuntime()
        const device = recoveryStore(), clock = manualTimers()
        await installDisplayRecovery(device.store, { timers: clock.timers })
        onTestFinished(() => installDisplayRecovery(null))
        native.invoke.mockImplementation(async (_command, { request }) => {
            const reply = await commitInput(store, request)
            device.commitAll()
            return reply
        })
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'stored' })
        const display = beginDisplayWork(TARGET)
        expect(display.ready).toBeNull()
        expect(device.record).toEqual({ working: [TARGET], marked: [] })
        display.release()
        // It names the chat no longer than the display works.
        clock.runAll()
        expect(device.record).toBeNull()
    })

    it('publishes the saved row with its resident neighbours on the first window notification', async () => {
        const { store, runtime } = await inputRuntime(true)
        expect(runtime.getSelectedConversationMode()).toBe('windowed')
        const source = runtime.getActiveConversationViewportSource()!
        await source.ensureRange({ startIndex: 0, limit: 2, reason: 'viewport' })
        const visible: unknown[] = []
        const unsubscribe = source.subscribe(() => {
            const view = source.snapshot()
            if (view.totalMessages === 3) visible.push([view.storeRevision, ...[0, 1, 2].map(index => view.rowAt(index)?.message.data)])
        })
        native.invoke.mockImplementation(async (_command, { request }) => {
            const reply = await commitInput(store, request)
            const stored = await store.readConversation(TARGET.characterId, TARGET.conversationId)
            expect(visible).toEqual([])
            return { ...reply, appended: { index: 2, message: stored!.value.message[2] } }
        })
        try {
            await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'stored' })
            expect(visible[0]).toEqual([runtime.revision, 'm1 row', 'm2 row', 'hello User'])
        } finally { unsubscribe() }
    })

    it('uses the input rules of the captured preset if the active one changed while waiting', async () => {
        const { runtime } = await inputRuntime(true)
        native.invoke.mockResolvedValue({ kind: 'unchanged', revision: runtime.revision })
        const press = { ...SUBMIT, text: 'plain', effectivePresetId: 'before-switch', canAppend: () => true }
        await expect(runNativeInput(runtime, press)).resolves.toEqual({ kind: 'stored' })
        const [request] = requests()
        expect([request.effectivePresetId, request.phase ?? 'whole']).toEqual(['before-switch', 'whole'])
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
            message: language.risuNest.nativeGeneration.interrupted.replace('{0}', 'native script input worker stopped') })
        expect(requests()).toHaveLength(2)
        expect(runtime.pendingWorkingSetRefreshRevision).toBe(before)
    })

    it.each([
        ['unchanged', { kind: 'unchanged', revision: 0 }, { kind: 'stored' }],
        ['failed', { kind: 'failed', name: 'cbs.lorebook' }, { kind: 'ended', stored: false, message: language.risuNest.nativeGeneration.interrupted.replace('{0}', 'cbs.lorebook') }],
        ['too long chat', { kind: 'failed', name: 'history-limit' }, { kind: 'ended', stored: false, message: language.errors.chatTooLong }],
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
        native.invoke.mockResolvedValue({ kind: 'stale', reason: 'revision-after-lua', luaInputNotice: { timedOut: true } })
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'ended', stored: false,
            message: language.chatConversationActionFailed })
        expect(requests()).toHaveLength(1)
        expect(get(alertStore)).toMatchObject({ type: 'toast', msg: language.risuNest.scriptTimeout })
    })

    it.each(['goes on', 'was stopped meanwhile'])('tells the user that a limit left an input rule out of the stored row when the send %s', async send => {
        const { store, runtime } = await inputRuntime()
        const stop = new AbortController()
        native.invoke.mockImplementation(async (_command, { request }) => {
            if (send === 'was stopped meanwhile') stop.abort()
            return { ...await commitInput(store, request), regexTimeoutNotice: true }
        })
        await expect(runNativeInput(runtime, { ...SUBMIT, generation: generation(stop.signal) })).resolves.toEqual({ kind: 'stored' })
        expect(get(alertStore)).toMatchObject({ type: 'toast', msg: language.regexScriptTimeout })
    })

    it('runs again under a new request ID while other revisions land first, up to a limit', async () => {
        const { store, runtime } = await inputRuntime()
        const others = ['First', 'Second']
        native.invoke.mockImplementation(async (_command, { request }) => {
            const name = others.shift()
            if (name) await storeElsewhere(store, name)
            return await passed(store, request) ?? commitInput(store, request)
        })
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'stored' })
        expect(new Set(requests().map(request => request.requestId)).size).toBe(3)
        expect(liveRows()).toEqual(['m1', 'm2', 'native-row'])

        native.invoke.mockReset()
        native.invoke.mockResolvedValue({ kind: 'stale', reason: 'revision' })
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'ended', stored: false,
            message: language.chatConversationActionFailed })
        expect(requests()).toHaveLength(8)
    })

    it.each(['windowed', 'complete'] as const)('shows what others stored while an input script ran beside its message (%s chat)', async mode => {
        const { store, runtime } = await inputRuntime(mode === 'windowed')
        expect(runtime.getSelectedConversationMode()).toBe(mode)
        const before = runtime.revision
        native.invoke.mockImplementation(async (_command, { request }) => {
            for (const name of ['First', 'Second']) await storeElsewhere(store, name)
            return commitInput(store, { ...request, expectedRevision: request.expectedRevision + 2 })
        })
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'stored' })
        expect(requests()).toHaveLength(1)
        expect(runtime.revision).toBe(before + 3)
        expect([getDatabase().customBackground, getDatabase().characters[1].chats[0].name]).toEqual(['Second', 'Second'])
        expect(runtime.getActiveConversationViewportSource()!.snapshot().totalMessages).toBe(3)
    })

    it('waits for the reply of a native generation that holds the conversation, until Stop', async () => {
        const { store, runtime } = await inputRuntime()
        native.invoke.mockImplementation(async (_command, { request }) => commitInput(store, request))
        let release!: (outcome: 'released' | 'fenced') => void
        const wait = vi.spyOn(runtime, 'waitForNativeGenerationTarget').mockImplementation(() => new Promise(resolve => { release = resolve }))
        const stop = new AbortController()
        const stoppedInput = runNativeInput(runtime, { ...SUBMIT, generation: generation(stop.signal) })
        stop.abort()
        await expect(stoppedInput).resolves.toEqual({ kind: 'ended', stored: false, message: null })
        const lost = runNativeInput(runtime, SUBMIT)
        release('fenced')
        await expect(lost).resolves.toEqual({ kind: 'ended', stored: false, message: language.chatConversationActionFailed })
        const stored = runNativeInput(runtime, SUBMIT)
        expect(wait).toHaveBeenLastCalledWith(TARGET)
        expect(native.invoke).not.toHaveBeenCalled()
        release('released')
        await expect(stored).resolves.toEqual({ kind: 'stored' })
    })

    it.each(['stalled', 'stalled-reply'] as const)('keeps the input and says why while a send of an ended process cannot be settled (%s)', async outcome => {
        const { runtime } = await inputRuntime()
        vi.spyOn(runtime, 'waitForNativeGenerationTarget').mockReturnValue(new Promise(() => {}))
        let report!: (reported: typeof outcome) => void
        vi.spyOn(runtime, 'waitForStalledNativeRecovery').mockReturnValue(new Promise(resolve => { report = resolve }))
        const input = runNativeInput(runtime, SUBMIT)
        report(outcome)
        const { title, codeIntentQuarantinedHelp } = language.risuNest.dataHealth
        const message = outcome === 'stalled' ? `${title}: ${codeIntentQuarantinedHelp}` : language.risuNest.nativeGeneration.replyNotStored
        await expect(input).resolves.toEqual({ kind: 'ended', stored: false, message })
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

const generation = (signal: AbortSignal): CommandGeneration => ({ signal, reservation: { isCurrent: () => true, release() {} } })

describe('runNativeInput with scripts that need the page', () => {
    const interactive = { kind: 'interactive', name: 'trigger-effect-showAlert' }

    it('runs the scripts as an interaction, then the rest of the stage over their text', async () => {
        const { store, runtime } = await inputRuntime()
        native.invoke.mockResolvedValueOnce(interactive).mockImplementation(async (_command, { request }) => commitInput(store, request))
        native.scripts.mockResolvedValue({ kind: 'ended', text: '' })
        const send = generation(new AbortController().signal)
        await expect(runNativeInput(runtime, { ...SUBMIT, generation: send })).resolves.toEqual({ kind: 'stored' })
        expect(native.scripts).toHaveBeenCalledExactlyOnceWith('hello {{user}}', send, SUBMIT.effectivePresetId)
        expect(requests().map(request => [request.phase, request.text])).toEqual([[undefined, 'hello {{user}}'], ['chained', '']])
        expect(liveRows()).toEqual(['m1', 'm2', 'native-row'])
    })

    it.each([
        ['a script throws', async () => { throw new Error('Synthetic boom') }, { kind: 'ended', stored: false, message: 'Synthetic boom' }],
        ['the conversation was left', async () => { throw new ConversationSessionInactiveError() }, { kind: 'ended', stored: false, message: null }],
    ])('does not store the input when %s', async (_name, scripts, outcome) => {
        const { runtime } = await inputRuntime()
        native.invoke.mockResolvedValueOnce(interactive)
        native.scripts.mockImplementation(scripts)
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual(outcome)
        expect(requests()).toHaveLength(1)
    })

    it('pays for the scripts once when another writer lands before the rest of the stage', async () => {
        const { store, runtime } = await inputRuntime()
        native.invoke.mockResolvedValueOnce(interactive).mockResolvedValueOnce({ kind: 'stale', reason: 'revision' })
            .mockResolvedValueOnce({ kind: 'stale', reason: 'revision' })
            .mockImplementation(async (_command, { request }) => commitInput(store, request))
        native.scripts.mockResolvedValue({ kind: 'ended', text: 'scripted' })
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'stored' })
        expect(native.scripts).toHaveBeenCalledExactlyOnceWith(SUBMIT.text, undefined, SUBMIT.effectivePresetId)
        expect(requests().map(request => request.text)).toEqual(['hello {{user}}', 'scripted', 'scripted', 'scripted'])
    })

    it('leaves scripts the native engine declines to TypeScript, and keeps the text where there is none', async () => {
        const { runtime } = await inputRuntime()
        native.invoke.mockResolvedValue(interactive)
        const declined = { kind: 'declined', name: 'lua-std:collectgarbage' } as const
        native.scripts.mockResolvedValue(declined)
        native.usesTypeScript.mockImplementation(scripts => !!scripts)
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual(declined)
        native.usesTypeScript.mockReturnValue(false)
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'ended', stored: false,
            message: language.risuNest.nativeGeneration.interaction.replace('{0}', 'Lua') })
    })

    it('stores the input only once the messages its scripts sent have their replies', async () => {
        const { store, runtime } = await inputRuntime()
        native.invoke.mockResolvedValueOnce(interactive).mockImplementation(async (_command, { request }) => commitInput(store, request))
        const hold = vi.spyOn(runtime, 'waitForNativeGenerationTarget')
        native.scripts.mockImplementation(async () => { hold.mockResolvedValueOnce('fenced'); return { kind: 'ended', text: 'scripted' } })
        await expect(runNativeInput(runtime, SUBMIT)).resolves.toEqual({ kind: 'ended', stored: false, message: language.chatConversationActionFailed })
        expect(liveRows()).toEqual(['m1', 'm2'])
    })

    it('ends without the input when the send stops during a script', async () => {
        const { runtime } = await inputRuntime()
        native.invoke.mockResolvedValueOnce(interactive)
        const stop = new AbortController()
        native.scripts.mockImplementation(async () => { stop.abort(); return { kind: 'ended', text: 'late' } })
        await expect(runNativeInput(runtime, { ...SUBMIT, generation: generation(stop.signal) })).resolves.toEqual({ kind: 'ended', stored: false, message: null })
        expect(requests()).toHaveLength(1)
    })
})

describe('submitNativeInput', () => {
    const submit = { target: TARGET, character: SUBMIT.character, text: 'hello', historyWindow: false }
    const start = async () => {
        const harness = await inputRuntime()
        // The plugin loader keeps the store of the web build.
        getPersistentDataStore()
        native.runtime = 'tauri'
        native.invoke.mockImplementation(async (_command, { request }) => commitInput(harness.store, request))
        return harness.runtime
    }

    it('runs text that starts with a slash natively, with an isolated surrogate as the store keeps it', async () => {
        const runtime = await start()
        await expect(submitNativeInput(runtime, { ...submit, text: '/shrug \ud83d' })).resolves.toEqual({ kind: 'stored' })
        expect(requests().map(request => request.text)).toEqual(['/shrug \ufffd'])
    })

    it('waits for plugins that start, and keeps the text while they wait for sync', async () => {
        const runtime = await start()
        getDatabase().plugins = []
        const loading = loadPlugins()
        expect(captureNativeInputHost().plugins.settled).toBe(false)
        await expect(submitNativeInput(runtime, submit)).resolves.toEqual({ kind: 'stored' })
        expect(requests()[0]).toMatchObject({ host: { plugins: { settled: true } } })
        await loading

        native.invoke.mockClear()
        getDatabase().plugins = [{ enabled: true, version: '3.0' } as RisuPlugin]
        pluginStartupGate.state.set({ phase: 'waiting', since: Date.now() })
        try {
            await expect(submitNativeInput(runtime, submit)).resolves.toEqual({ kind: 'ended', stored: false,
                message: language.risuNest.pluginStartup.requestRefused })
        } finally { pluginStartupGate.state.set({ phase: 'released', since: 0 }) }
        expect(native.invoke).not.toHaveBeenCalled()
    })

    it('leaves the stage to TypeScript only where the native send is off', async () => {
        const runtime = await start()
        native.usesTypeScript.mockReturnValue(true)
        await expect(submitNativeInput(runtime, submit)).resolves.toEqual({ kind: 'declined', name: 'unavailable' })
        native.usesTypeScript.mockReturnValue(false)
        getDatabase().botPresetsId = 99
        await expect(submitNativeInput(runtime, submit)).resolves.toMatchObject({ kind: 'ended', stored: false, message: expect.stringContaining('preset') })
        expect(native.invoke).not.toHaveBeenCalled()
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
                ? { ...await commitTrigger(store, request), text: 'Lua {{user}}', luaInputTriggerNotice: { errors: [{ message: '[string "..."]:3: input boom' }] }, redraw: { rows: [900] } }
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
        expect(seen).toEqual([['Edited.', '1', 'Lua {{user}}', `${language.risuNest.luaInputTriggerError}\n[string "..."]:3: input boom`]])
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

    it('runs the handlers once when others stored something before every part of the stage', async () => {
        const { store, runtime } = await inputRuntime()
        handlersNative(store)
        const invoke = native.invoke.getMockImplementation()!
        const met = new Set<unknown>()
        let refusal: Promise<NativeInputReply | null> = Promise.resolve(null)
        native.invoke.mockImplementation(async (command, args) => {
            const request = args.request as InputRequest | undefined
            if (request) refusal = (async () => {
                if (!met.has(request.phase)) await storeElsewhere(store, String(request.phase))
                met.add(request.phase)
                return passed(store, request)
            })()
            const refused = await refusal
            return request && refused || invoke(command, args)
        })
        const handler = vi.fn((text: string) => text)
        pluginV2.editinput.add(handler)
        await expect(runNativeInput(runtime, withHandlers(1))).resolves.toEqual({ kind: 'stored' })
        expect(handler).toHaveBeenCalledOnce()
        expect(inputRequests().map(request => request.phase)).toEqual(['trigger', 'trigger', 'handlers', 'handlers', 'chained', 'chained'])
        expect(liveRows()).toEqual(['m1', 'm2', 'native-row'])
    })

    it.each(['refused', 'open'] as const)('runs the trigger and the handlers of a press once beside a writer that outlasts several tries (%s commit)', async left => {
        const { store, runtime } = await inputRuntime()
        handlersNative(store)
        const invoke = native.invoke.getMockImplementation()!
        const refusals: Record<string, number> = { trigger: 3, chained: 3 }
        const settled = new Set<string>()
        const committed: string[] = []
        native.invoke.mockImplementation(async (command, args) => {
            const request = args.request as InputRequest | undefined
            const phase = request?.phase as string
            if (!request || !(phase in refusals)) return invoke(command, args)
            // The next call of a request settles that its refused commit stored nothing.
            if (settled.has(request.requestId)) return { kind: 'stale', reason: 'revision' }
            if (refusals[phase]-- > 0) {
                if (left === 'refused') settled.add(request.requestId)
                throw { code: 'commit-busy', message: 'previous commit is still finishing' }
            }
            committed.push(phase)
            return phase === 'trigger' ? commitTrigger(store, request) : commitInput(store, request)
        })
        // The save in front of the handlers is refused as well.
        const commit = store.commit.bind(store)
        let saves = 0
        vi.spyOn(store, 'commit').mockImplementation(async input => {
            if (saves-- > 0) throw Object.assign(new Error('database is locked'), { code: 'store-error' })
            return commit(input)
        })
        const adopt = runtime.adoptNativeScriptCommitInQueue.bind(runtime)
        vi.spyOn(runtime, 'adoptNativeScriptCommitInQueue').mockImplementationOnce(async (...commitArgs) => {
            const revision = await adopt(...commitArgs)
            getDatabase().globalNote = 'Edited beside the press'
            runtime.markPersistentDataDirty(1)
            saves = 2
            return revision
        })
        const handled: string[] = []
        pluginV2.editinput.add(text => { handled.push(text); return text })

        await expect(runNativeInput(runtime, withHandlers(1))).resolves.toEqual({ kind: 'stored' })
        expect(handled).toEqual(['hello {{user}}'])
        expect(committed).toEqual(['trigger', 'chained'])
        for (const phase of ['trigger', 'chained']) {
            expect(new Set(inputRequests().filter(request => request.phase === phase).map(request => request.requestId)).size).toBe(left === 'open' ? 1 : 4)
        }
        const saved = (await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value
        expect(saved.message.map(message => message.data)).toEqual(['m1 row', 'Edited.', 'hello User'])
        expect((await store.readRoot()).value.globalNote).toBe('Edited beside the press')
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
    })

    it.each((['refused', 'open'] as const).flatMap(left => (['Stop', 'the limit'] as const).map(end => ({ left, end }))),
    )('ends the wait of a question at $end and asks for a refresh only while its commit is $left', async ({ left, end }) => {
        const { store, runtime } = await inputRuntime()
        const before = runtime.revision
        const controller = new AbortController()
        const settled = new Set<string>()
        let refusals = 0
        native.invoke.mockImplementation(async (_command, { request }) => {
            if (settled.has(request.requestId)) return { kind: 'stale', reason: 'revision' }
            if (left === 'refused') settled.add(request.requestId)
            if (++refusals === 3) {
                if (end === 'Stop') controller.abort()
                else {
                    const late = performance.now() + 30_000
                    vi.spyOn(performance, 'now').mockReturnValue(late)
                }
            }
            throw { code: 'commit-busy', message: 'previous commit is still finishing' }
        })

        await expect(runNativeInput(runtime, { ...SUBMIT, stopped: () => controller.signal.aborted })).resolves.toEqual({
            kind: 'ended', stored: false, message: end === 'Stop' ? null : language.risuNest.nativeGeneration.storeBusy })
        expect(refusals).toBe(3)
        expect(runtime.pendingWorkingSetRefreshRevision).toBe(left === 'open' ? before : null)
        expect((await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value.message).toHaveLength(2)
    })

    it.each(['trigger', 'chained', 'expired'] as const)('resolves a lost %s commit without repeating the handler or swallowing a later identical send', async lostPhase => {
        const { store, runtime } = await inputRuntime()
        handlersNative(store)
        const invoke = native.invoke.getMockImplementation()!
        const seen: string[] = []
        pluginV2.editinput.add(text => { seen.push(text); return text })
        let lost: { id: string; reply: NativeInputReply } | undefined
        let losing = true
        native.invoke.mockImplementation(async (command, args) => {
            const request = args.request as InputRequest | undefined
            if (request?.phase !== (lostPhase === 'trigger' ? 'trigger' : 'chained')) return invoke(command, args)
            const reply = request.requestId === lost?.id ? lost.reply : lostPhase === 'trigger'
                ? await commitTrigger(store, request) : await commitInput(store, request)
            if (losing) {
                lost = { id: request.requestId, reply }
                throw new Error('Synthetic lost acknowledgement')
            }
            if (lostPhase === 'expired' && request.requestId === lost?.id) {
                return { kind: 'recovered', revision: request.expectedRevision + 1 }
            }
            return reply
        })
        const press = { ...withHandlers(1), draft: {} }
        await expect(runNativeInput(runtime, press)).resolves.toMatchObject({ kind: 'ended', stored: false })
        expect(hasPendingNativeInput(press.draft)).toBe(true)
        losing = false
        await runtime.retryCommittedWorkingSetRefresh()
        const retry = withHandlers(0, { draft: press.draft, effectivePresetId: 'different' })
        await expect(runNativeInput(runtime, retry)).resolves.toEqual({ kind: 'stored' })
        expect(hasPendingNativeInput(press.draft)).toBe(false)
        expect(seen).toEqual([SUBMIT.text])
        expect(inputRequests().at(-1)).toMatchObject({ effectivePresetId: press.effectivePresetId, host: { plugins: { editInput: 1 } } })
        const stored = async () => (await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value.message.map(message => message.data)
        const before = ['m1 row', lostPhase === 'trigger' ? 'Edited.' : 'm2 row']
        expect(await stored()).toEqual([...before, 'hello User'])
        await expect(runNativeInput(runtime, press)).resolves.toEqual({ kind: 'stored' })
        expect(seen).toEqual([SUBMIT.text, SUBMIT.text])
        expect(await stored()).toEqual([...before, 'hello User', 'hello User'])
    })

    it('keeps empty Lua text and reports the listener error before plugins without a trigger commit', async () => {
        const { store, runtime } = await inputRuntime()
        handlersNative(store)
        native.invoke.mockResolvedValueOnce({ kind: 'unchanged', revision: runtime.revision, text: '',
            luaInputNotice: { errors: [{ script: 'Synthetic card', message: '[string "..."]:5: edit boom' }] } })
        const seen: unknown[] = []
        pluginV2.editinput.add(text => {
            seen.push([text, get(alertStore).msg])
            return text + 'hello {{user}}'
        })
        await expect(runNativeInput(runtime, withHandlers(1))).resolves.toEqual({ kind: 'stored' })
        expect(seen).toEqual([['', `${language.risuNest.luaInputError}\nSynthetic card: [string "..."]:5: edit boom`]])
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

    it('ends when the page can no longer serve the handlers, also when the first calls that say so are lost', async () => {
        const { store, runtime } = await inputRuntime()
        handlersNative(store)
        const invoke = native.invoke.getMockImplementation()!
        const handlers = deferred<NativeInputReply>()
        let lostCloses = 3
        native.invoke.mockImplementation(async (command, args) => {
            if ((args.request as InputRequest | undefined)?.phase === 'handlers') return handlers.promise
            if (command !== 'native_script_input_host_exchange') return invoke(command, args)
            if (args.end !== 'close' || lostCloses-- > 0) throw new Error('Synthetic lost exchange')
            handlers.resolve({ kind: 'failed', name: 'plugin-lost', message: 'Synthetic lost page.' })
            return { state: 'closed' }
        })
        await expect(runNativeInput(runtime, withHandlers(1))).resolves.toEqual({ kind: 'ended', stored: false, message: 'Synthetic lost page.' })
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
        await expect(runNativeInput(runtime, withHandlers(1, { generation: generation(early.signal), stopped: () => early.signal.aborted })))
            .resolves.toEqual({ kind: 'ended', stored: false, message: null })
        expect(handler).not.toHaveBeenCalled()
        stopDuringPause.mockRestore()

        native.invoke.mockClear()
        native.invoke.mockImplementationOnce((_command, { request }) => commitTrigger(store, request))
        const late = new AbortController()
        handler.mockImplementation((text) => { late.abort(); return `${text} [handled]` })
        await expect(runNativeInput(runtime, withHandlers(1, { generation: generation(late.signal), stopped: () => late.signal.aborted })))
            .resolves.toEqual({ kind: 'ended', stored: false, message: null })
        expect(inputRequests().map(request => [request.phase, request.text])).toEqual([['trigger', 'hello {{user}}'],
            ['handlers', 'hello {{user}}'], ['stopped', 'hello {{user}} [handled]']])
        expect(chat().scriptstate).toEqual({ $a: '1' })
        expect(chat().message.at(-1)?.data).toBe('Edited.')
        expect(get(CharEmotion)['char-b']).toEqual([['happy', 'happy.png', expect.any(Number)]])
        expect(liveRows()).toEqual(['m1', 'm2'])
    })
})
