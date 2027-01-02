import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { get } from 'svelte/store'

const boundary = vi.hoisted(() => ({ native: false, invoke: vi.fn(), send: vi.fn() }))
vi.mock('./index.svelte', async original => ({
    ...await original<typeof import('./index.svelte')>(), sendChat: boundary.send,
}))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() => ({
    runtime: boundary.native ? 'tauri' : 'web', os: 'windows',
})))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), invoke: boundary.invoke,
}))
import { language } from '../../lang'
import { configurePluginStartup, pluginStartupState } from '../plugins/pluginStartupGate'
import { configurePluginStartWait } from '../plugins/pluginStartWait'
import { alertStore, CurrentTriggerIdStore, ReloadChatPointer, ScriptDisplayRebuildPointer, selectedCharID } from '../stores.svelte'
import { createSelectedConversationOperations } from '../selectedConversationOperations'
import { getDatabase, normalizeDatabaseDefaults, setDatabase, type Database, type Message } from '../storage/database.svelte'
import { ConversationSessionInactiveError } from '../storage/activeConversationSession'
import { holdTakeovers } from '../storage/commitTakeover.testSupport'
import type { NativeGenerationPort, NativeGenerationProof, NativeGenerationRouteStatus } from '../storage/nativeGenerationPort'
import type { WorkingSetCommit } from '../storage/persistentDataStore'
import { submitNativeInput } from '../storage/nativeInput'
import { runNativeScriptCommand } from '../storage/nativeScriptCommit'
import { getPersistentDataStore } from '../storage/persistentDataStoreFactory'
import { configurePersistentDataRuntime, getPersistentDataRuntime } from '../storage/persistentDataRuntime.svelte'
import { deferred } from '../storage/saveCoordinator.testSupport'
import { projectCompleteScalableWorkingSet } from '../storage/workingSetCatalog'
import { processMultiCommand } from './command'
import { doingChat, generationCancellation, isGenerationReserved, noteNativeSend, reserveGeneration, watchForSend, type GenerationReservation } from './generationState'
import { heldFollowUps } from './leftFollowUps'
import { runChatInteraction, runInputInteraction, runTriggerCommand, type NativeInteractionReply } from './nativeInteraction'

// Module-level effects read the database, so they start once the store graph is initialized.
vi.hoisted(() => vi.useFakeTimers({ toFake: ['queueMicrotask'] }))
vi.runAllTicks()
vi.useRealTimers()

const TARGET = { characterId: 'char-b', conversationId: 'b-chat' }
const MESSAGES = JSON.stringify(['messages', 'char-b', 'b-chat'])
const VARIABLES = JSON.stringify(['conversation', 'char-b', 'b-chat', 'scriptstate'])
const ticket = { epoch: '7', sequence: '1' }
const sendEnded: NativeGenerationRouteStatus = { ticket, phase: 'cancelled', pendingCommit: false, streaming: false, output: 'none', ...TARGET, committedRevision: null }
const NOTE = JSON.stringify(['conversation', 'char-b', 'b-chat', 'note'])
const NOTE_PRESET = JSON.stringify(['conversation', 'char-b', 'b-chat', 'authorNotePreset'])
const press = { kind: 'trigger', name: 'press', id: 'row-1' } as const
const refusal = (part: string) => language.risuNest.nativeGeneration.interaction.replace('{0}', part)
const row = (chatId: string, data = `${chatId} row`): Message => ({ role: 'char', data, chatId })

type End = NonNullable<Extract<NativeInteractionReply, { kind: 'done' }>['end']>
/** What a synthetic run does next: wait, then hand over a part or end. */
interface Part { readonly wait?: Promise<unknown>; readonly refused?: string; readonly variables?: Record<string, string>; readonly edit?: string; readonly note?: string; readonly end?: Partial<End> }
interface Request { operation: string; expectedRevision: number; step: { kind: string; segment?: number; [field: string]: unknown }; [field: string]: unknown }

let sendAt: NativeGenerationProof['at'] = 'cancelled'
const sendCancels: string[] = []
const store = getPersistentDataStore()
configurePersistentDataRuntime({ nativeGeneration: {
    active: async () => [],
    proof: async ticket => ({ ticket, revision: (await store.readRoot()).revision, at: sendAt, affectedUnitKeys: sendAt === 'cancelled' ? [] : [MESSAGES] }),
    cancel: async (_ticket, reason) => { sendCancels.push(reason); return sendEnded },
} as Partial<NativeGenerationPort> as NativeGenerationPort })
const runtime = getPersistentDataRuntime()
const takeovers = holdTakeovers(store)
const live = () => getDatabase().characters[1].chats[0]
const stored = async () => (await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value
/** Opens a character the way the character list does. */
const open = async (id: string) => {
    expect(await runtime.activateCharacter(id)).toBe(true)
    selectedCharID.set(getDatabase().characters.findIndex(character => character.chaId === id))
}
const operations = () => createSelectedConversationOperations({
    captureSelectedConversationTarget: () => runtime.captureSelectedConversationTarget(),
    acquireCompleteConversation: (reason, target) => runtime.acquireCompleteConversation(reason, target),
    captureCurrent: () => ({ character: getDatabase().characters[1], conversation: live() } as never),
    getCurrentSession: () => runtime.getActiveConversationSession(),
    getCurrentViewportSource: () => runtime.getActiveConversationViewportSource(),
})

/** Native's side of one run after another. `lose` drops the first reply of every call. */
function native(runs: readonly (readonly Part[] | NativeInteractionReply)[], lose = false) {
    const requests: Request[] = []
    const halts: string[] = []
    const next = [...runs]
    const active = new Map<string, { parts: readonly Part[]; at: number; left: boolean; replies: Map<number, NativeInteractionReply> }>()
    const lost = new Set<string>()
    const refused = new Set<Part>()
    const end = (part: Partial<End>): End => ({ ran: true, stopped: false, timedOut: false, ...part })
    const answer = async (command: string, args: Record<string, unknown>): Promise<unknown> => {
        if (command === 'native_script_input_host_exchange') return { state: 'closed' }
        if (command === 'native_script_interaction_status') {
            const run = active.get(args.operation as string)
            if (!run) return { kind: 'stale', reason: 'operation' }
            if (args.halt) halts.push(args.halt as string)
            if (args.halt === 'leave') run.left = true
            if (args.halt) return { kind: 'pending' }
            const part = run.parts[run.at]
            await part.wait
            if (run.left) return { kind: 'done', end: end({ stopped: true }) }
            return part.variables || part.edit !== undefined || part.note !== undefined ? { kind: 'ready', segment: run.at + 1 } : { kind: 'done', end: end(part.end!) }
        }
        expect(command).toBe('native_script_interaction')
        const request = args.request as Request
        requests.push(request)
        if (request.step.kind === 'start') {
            if (active.has(request.operation)) return { kind: 'pending' }
            if ((await store.readRoot()).revision !== request.expectedRevision) return { kind: 'stale', reason: 'revision' }
            const run = next.shift()!
            if ('kind' in run) return run
            active.set(request.operation, { parts: run as readonly Part[], at: 0, left: false, replies: new Map() })
            return { kind: 'pending' }
        }
        const run = active.get(request.operation)!
        const segment = request.step.segment!
        const before = run.replies.get(segment)
        if (before) return before
        if ((await store.readRoot()).revision !== request.expectedRevision) return { kind: 'ready', segment, reason: 'revision' }
        const part = run.parts[segment - 1]
        if (part.refused && !refused.has(part)) {
            refused.add(part)
            return { kind: 'ready', segment, reason: part.refused }
        }
        const units: NonNullable<WorkingSetCommit['unitMutations']>[number][] = [
            ...(part.variables ? [{ type: 'set' as const, key: VARIABLES, value: { ...(await stored()).scriptstate, ...part.variables } }] : []),
            ...(part.note === undefined ? [] : [{ type: 'set' as const, key: NOTE, value: part.note }, { type: 'delete' as const, key: NOTE_PRESET }]),
        ]
        const commit: WorkingSetCommit = {
            expectedRevision: request.expectedRevision,
            ...(units.length > 0 && { unitMutations: units }),
            ...(part.edit !== undefined && { conversations: [{ type: 'replace-range', ...TARGET, start: 1, deleteCount: 1, messages: [row('m2', part.edit)] }] }),
        }
        const { revision } = await store.commit(commit)
        run.at = segment
        const reply = { kind: 'committed' as const, revision, affectedUnitKeys: [...part.edit === undefined ? [] : [MESSAGES], ...units.map(unit => unit.key)],
            ...(part.end && { end: end(part.end) }) }
        run.replies.set(segment, reply)
        return reply
    }
    boundary.invoke.mockImplementation(async (command: string, args: Record<string, unknown>) => {
        const reply = await takeovers.invoke(rest => answer(command, rest), args)
        const key = JSON.stringify([command, { ...args, takeover: undefined }])
        if (lose && command !== 'native_script_input_host_exchange' && !lost.has(key)) {
            lost.add(key)
            throw new Error('Synthetic lost reply')
        }
        return reply
    })
    return { requests, halts, steps: () => requests.map(request => request.step.segment ?? request.step.kind) }
}

/** Loses the first calls that end a run, so that only one after a pause arrives. */
function loseEnds() {
    const invoke = boundary.invoke.getMockImplementation()!
    let count = 3
    boundary.invoke.mockImplementation(async (command: string, args: Record<string, unknown>) => {
        if ((args.halt || args.end) && count-- > 0) throw new Error('Synthetic lost end')
        return invoke(command, args)
    })
}

beforeEach(async () => {
    boundary.native = false
    const initial = normalizeDatabaseDefaults({} as Database)
    initial.botPresets[0].id = 'preset'
    const character = (id: string, chat: string, message: Message[]) => ({ type: 'character', chaId: id, name: id, chatPage: 0, chatFolders: [],
        globalLore: [], defaultVariables: '', triggerscript: [{ comment: 'press', type: 'manual', conditions: [], effect: [
            { type: 'setvar', operator: '=', var: 'typescript', value: '1' }] }],
        chats: [{ id: chat, name: chat, note: 'Copy.', authorNotePreset: { id: 'shared', fingerprint: 'synthetic' }, localLore: [], message }] })
    initial.characters = [character('char-a', 'a-chat', [row('a1')]), character('char-b', 'b-chat', [row('m1'), row('m2')])] as unknown as Database['characters']
    await store.open()
    const { revision } = await store.replaceFromDatabase(initial)
    store.readLibraryIdentity ??= async () => 'synthetic-library'
    store.lwwBindingState ??= async () => ({ targetAuthority: 'synthetic-target' }) as never
    setDatabase(projectCompleteScalableWorkingSet(initial, 'char-b', revision, new Set(['char-b'])))
    selectedCharID.set(1)
    await runtime.initializeActiveWorkingSet(getDatabase())
    await runtime.flushPendingDataLocally('native-interaction')
    ReloadChatPointer.set({})
    CurrentTriggerIdStore.set(null)
    sendAt = 'cancelled'
    sendCancels.length = 0
    boundary.native = true
})

afterEach(async () => {
    boundary.native = false
    await runtime.retryCommittedWorkingSetRefresh()
    // Whatever became of an answer, its lease ends.
    await vi.waitFor(() => expect(takeovers.open.size).toBe(0))
    boundary.invoke.mockReset()
    boundary.send.mockReset()
    alertStore.set({ type: 'none', msg: '' })
    vi.restoreAllMocks()
})

describe('runChatInteraction', () => {
    it.each([false, true])('adopts each part before the run goes on and redraws at the end (lost replies: %s)', async lose => {
        const dialog = deferred<void>()
        const run = native([[
            { variables: { $a: '1' } },
            { wait: dialog.promise, variables: { $b: '2' }, edit: 'Edited.', note: 'Own note.', end: { redraw: [null, '0'] } },
        ]], lose)
        const before = { revision: runtime.revision, all: get(ScriptDisplayRebuildPointer) }
        let index = 0
        const running = runChatInteraction(press, () => index, operations())
        await vi.waitFor(() => expect(live().scriptstate).toEqual({ $a: '1' }))
        expect((await stored()).message[1].data).toBe('m2 row')
        // The page saves its own changes while the dialog is open.
        getDatabase().username = 'Renamed meanwhile'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('renamed')
        // Its own message is another row by the end.
        index = 1
        dialog.resolve()
        await running
        expect(live()).toMatchObject({ scriptstate: { $a: '1', $b: '2' }, note: 'Own note.' })
        expect(live()).not.toHaveProperty('authorNotePreset')
        expect((await stored()).message[1].data).toBe('Edited.')
        expect(runtime.getActiveConversationViewportSource()!.snapshot().storeRevision).toBe((await store.readRoot()).revision)
        expect((await store.readRoot()).value.username).toBe('Renamed meanwhile')
        // The run never loads the messages outside the window into the page.
        expect(runtime.getSelectedConversationMode()).toBe('windowed')
        expect(get(ReloadChatPointer)).toMatchObject({ 0: expect.any(Number), 1: expect.any(Number) })
        await vi.waitFor(() => expect(get(ScriptDisplayRebuildPointer)).toBe(before.all + 1))
        const starts = run.requests.filter(request => request.step.kind === 'start')
        expect(starts[0]).toMatchObject({ ...TARGET, expectedRevision: before.revision, step: {
            action: press, effectivePresetId: 'preset', host: { pageCalls: true, localMiniLM: true, cbs: { triggerId: 'row-1' },
                bannedText: { text: language.bannedCharacterset('{0}'), names: { Hang: 'Hangul' } } } } })
        expect(run.steps()).toEqual(lose ? ['start', 'start', 1, 1, 2, 2] : ['start', 1, 2])
    })

    it('draws what a button changed once it is stored, while the cursor and the end of its lease still wait', async () => {
        const bookkeeping = deferred<void>()
        const answer = deferred<void>()
        const waits: string[] = []
        const slow = async (name: string) => { waits.push(name); await bookkeeping.promise }
        const leases = store.heldRevisions!.open
        vi.spyOn(store.heldRevisions!, 'open').mockImplementation(held => {
            const lease = leases(held)
            return { ...lease, release: async () => { await slow('lease'); await lease.release() } }
        })
        store.commitWorkingSetChangeCursor = () => slow('cursor')
        const run = native([[{ variables: { $a: '1' }, end: {} }], [{ variables: { $b: '2' }, end: {} }]])
        const invoke = boundary.invoke.getMockImplementation()!
        boundary.invoke.mockImplementation(async (command: string, args: { request?: Request }) => {
            const reply = await invoke(command, args)
            if (args.request?.step.segment) await answer.promise
            return reply
        })
        const pressed = runChatInteraction({ kind: 'button', data: 'go' }, () => 1, operations())
        await vi.waitFor(async () => expect((await stored()).scriptstate).toEqual({ $a: '1' }))
        expect(live().scriptstate ?? {}).toEqual({})
        expect(get(ReloadChatPointer)).toEqual({})
        answer.resolve()
        await vi.waitFor(() => expect(get(ReloadChatPointer)).toEqual({ 1: 1 }))
        expect(live().scriptstate).toEqual({ $a: '1' })
        await pressed
        await runChatInteraction(press, () => 0, operations())
        expect(live().scriptstate).toEqual({ $a: '1', $b: '2' })
        expect(run.steps()).toEqual(['start', 1, 'start', 1])
        expect(waits).toEqual(['cursor'])
        delete store.commitWorkingSetChangeCursor
        bookkeeping.resolve()
        await vi.waitFor(() => expect(waits).toEqual(['cursor', 'lease', 'lease']))
    })

    it('waits for starting plugins, and runs while plugins wait for the first sync', async () => {
        const run = native([[{ end: {} }], [{ end: {} }]])
        let starting = true
        configurePluginStartWait(() => starting)
        const settled = () => run.requests.map(request => (request.step.host as { plugins: { settled: boolean } }).plugins.settled)
        try {
            const pressed = runChatInteraction(press, () => 0, operations())
            await new Promise(resolve => setTimeout(resolve, 80))
            expect(run.requests).toEqual([])
            starting = false
            await pressed
            expect(settled()).toEqual([true])
            configurePluginStartup(() => true, async () => {})
            pluginStartupState.set({ phase: 'waiting', since: Date.now() })
            await runChatInteraction(press, () => 0, operations())
            expect(settled()).toEqual([true, false])
        } finally {
            configurePluginStartWait(() => false)
            configurePluginStartup(() => false, async () => {})
            pluginStartupState.set({ phase: 'released', since: 0 })
        }
    })

    it('sends a Lua form its data as TypeScript hands it over', async () => {
        const run = native([[{ end: {} }], [{ end: {} }]])
        await runChatInteraction({ kind: 'form', data: 'order', meta: { data: Object.assign(Object.create(null), { item: 'tea', extra: ['milk', 'sugar'] }) } }, () => 0, operations())
        await runChatInteraction({ kind: 'button', data: 'go' }, () => 0, operations())
        expect(run.requests.map(request => request.step.action)).toEqual([
            { kind: 'form', data: 'order', meta: '{"data":{"item":"tea","extra":["milk","sugar"]}}' }, { kind: 'button', data: 'go' }])
    })

    it('waits for the press before it', async () => {
        const dialog = deferred<void>()
        const run = native([[{ wait: dialog.promise, end: {} }], [{ end: {} }]])
        const first = runChatInteraction(press, () => 0, operations())
        const second = runChatInteraction({ kind: 'button', data: 'second' }, () => 0, operations())
        await vi.waitFor(() => expect(run.steps()).toEqual(['start']))
        await new Promise(resolve => setTimeout(resolve, 20))
        expect(run.steps()).toEqual(['start'])
        dialog.resolve()
        await Promise.all([first, second])
        expect(run.requests.map(request => (request.step.action as { kind: string }).kind)).toEqual(['trigger', 'button'])
    })

    it.each(['preparing', 'issued'] as const)('stores a button at once beside a native send that is %s and wrote before each part', async at => {
        const dialog = deferred<void>()
        sendAt = at
        const run = native([[{ variables: { $a: '1' } }, { wait: dialog.promise, variables: { $b: '2' }, edit: 'Edited.', end: {} }]])
        runtime.installNativeGenerationGuard(ticket, TARGET)
        const sendStores = async (id: string) => store.commit({ expectedRevision: (await store.readRoot()).revision,
            conversations: [{ type: 'replace-range', ...TARGET, start: (await stored()).message.length, deleteCount: 0, messages: [row(id)] }] })
        await sendStores('sent-1')
        const running = runChatInteraction(press, () => 0, operations())
        await vi.waitFor(() => expect(live().scriptstate).toEqual({ $a: '1' }))
        await sendStores('sent-2')
        dialog.resolve()
        await running
        // Each step names the send's newest commit, so none is refused.
        expect(run.steps()).toEqual(['start', 1, 2])
        expect(sendCancels).toEqual([])
        expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])
        const { scriptstate, message } = await stored()
        expect(scriptstate).toEqual({ $a: '1', $b: '2' })
        expect(message.map(({ chatId, data }) => [chatId, data])).toEqual([
            ['m1', 'm1 row'], ['m2', 'Edited.'], ['sent-1', 'sent-1 row'], ['sent-2', 'sent-2 row']])
        sendAt = 'cancelled'
        await expect(runtime.settleNativeGeneration(sendEnded)).resolves.toBe('released')
    })

    it('tries a start and a part again that another writer kept from the store', async () => {
        const dialog = deferred<void>()
        const run = native([[{ wait: dialog.promise, refused: 'protected-target', variables: { $a: '1' }, end: {} }]])
        const storeElsewhere = async (id: string) => store.commit({ expectedRevision: (await store.readRoot()).revision,
            conversations: [{ type: 'replace-range', characterId: 'char-a', conversationId: 'a-chat', start: 1, deleteCount: 0, messages: [row(id)] }] })
        await storeElsewhere('a2')
        const running = runChatInteraction(press, () => 0, operations())
        await vi.waitFor(() => expect(run.steps()).toEqual(['start', 'start']))
        await storeElsewhere('a3')
        dialog.resolve()
        await running
        expect(run.steps()).toEqual(['start', 'start', 1, 1, 1])
        expect(run.requests[1].operation).not.toBe(run.requests[0].operation)
        expect(live().scriptstate).toEqual({ $a: '1' })
    })

    it.each(['during a dialog', 'with a part to store'])('leaves a run without an error when another chat opens %s', async when => {
        const dialog = deferred<void>()
        const run = native([[{ wait: dialog.promise, variables: { $a: 'late' }, end: {} }], [{ variables: { $b: 'back' }, end: {} }]])
        const running = runChatInteraction(press, () => 0, operations())
        await vi.waitFor(() => expect(run.steps()).toEqual(['start']))
        if (when === 'during a dialog') await open('char-a')
        else {
            const wait = runtime.adoptNativeTargetCommits
            vi.spyOn(runtime, 'adoptNativeTargetCommits').mockImplementationOnce(async target => {
                const outcome = await wait(target)
                await open('char-a')
                return outcome
            })
        }
        dialog.resolve()
        await running
        expect(run.halts).toEqual(['leave'])
        expect((await stored()).scriptstate ?? {}).toEqual({})
        expect(get(ReloadChatPointer)).toEqual({})
        await open('char-b')
        await runChatInteraction(press, () => 0, operations())
        expect(live().scriptstate).toEqual({ $b: 'back' })
    })

    it.each([
        ['the text a script threw', { error: 'Synthetic boom' }, 'Synthetic boom'],
        ['a failure of the native engine', { failed: 'lua-host:thread' }, language.risuNest.nativeGeneration.interaction.replace('{0}', 'Lua')],
        ['a chat past the limit', { failed: 'history-limit' }, language.risuNest.nativeGeneration.longChat],
    ])('keeps what was stored and reports %s', async (_name, end, message) => {
        vi.spyOn(console, 'error').mockImplementation(() => {})
        native([[{ variables: { $a: '1' }, end }]])
        await expect(runChatInteraction(press, () => 0, operations())).rejects.toThrow(message)
        expect(live().scriptstate).toEqual({ $a: '1' })
    })

    it('shows a script and a regex that ran too long and ends a stopped one silently', async () => {
        native([[{ end: { timedOut: true } }], [{ end: { regexTimedOut: true } }], [{ end: { stopped: true } }]])
        await runChatInteraction(press, () => 0, operations())
        expect(get(alertStore)).toMatchObject({ type: 'toast', msg: language.risuNest.scriptTimeout })
        await runChatInteraction(press, () => 0, operations())
        expect(get(alertStore)).toMatchObject({ type: 'toast', msg: language.regexScriptTimeout })
        await expect(runChatInteraction(press, () => 1, operations())).resolves.toBeUndefined()
        expect(get(ReloadChatPointer)).toEqual({ 0: 2 })
    })

    it.each(['another chat opened before the end', 'its last part waits for a refresh'])('shows a regex that ran too long when %s', async when => {
        vi.spyOn(console, 'error').mockImplementation(() => {})
        const dialog = deferred<void>()
        const left = when === 'another chat opened before the end'
        const run = native([[{ wait: dialog.promise, ...(!left && { variables: { $a: '1' } }), end: { regexTimedOut: true } }]])
        if (!left) vi.spyOn(runtime, 'adoptNativeScriptCommitInQueue').mockRejectedValue(new Error('Synthetic refusal'))
        const running = runChatInteraction(press, () => 0, operations())
        await vi.waitFor(() => expect(run.steps()).toEqual(['start']))
        if (left) await open('char-a')
        dialog.resolve()
        await running
        expect(get(alertStore)).toMatchObject({ type: 'toast', msg: language.regexScriptTimeout })
    })

    it('runs a button whose text is no valid Unicode as the store keeps it', async () => {
        const run = native([[{ end: {} }], [{ end: {} }]])
        await runChatInteraction({ ...press, name: 'press \ud800' }, () => 0, operations())
        await runChatInteraction({ kind: 'button', data: 'go \udc00' }, () => 0, operations())
        expect(run.requests.map(({ step }) => step.action)).toEqual([{ ...press, name: 'press \ufffd' }, { kind: 'button', data: 'go \ufffd' }])
    })

    it('asks for a refresh and ends the run when it is unknown whether a part was stored', async () => {
        vi.spyOn(console, 'error').mockImplementation(() => {})
        const run = native([[{ variables: { $a: '1' }, end: {} }]])
        const invoke = boundary.invoke.getMockImplementation()!
        boundary.invoke.mockImplementation(async (command: string, args: { request?: Request }) => {
            if (args.request?.step.segment) throw { code: 'store-error', message: 'native interaction worker stopped' }
            return invoke(command, args)
        })
        loseEnds()
        const { revision } = runtime
        await expect(runChatInteraction(press, () => 0, operations())).rejects.toThrow(refusal(language.risuNest.nativeGeneration.anyPart))
        expect(runtime.pendingWorkingSetRefreshRevision).toBe(revision)
        expect(run.halts).toEqual(['leave'])
    })

    it('ends a run whose page can no longer serve it', async () => {
        const dialog = deferred<void>()
        native([[{ wait: dialog.promise, end: {} }]])
        const invoke = boundary.invoke.getMockImplementation()!
        boundary.invoke.mockImplementation(async (command: string, args: Record<string, unknown>) => {
            if (command !== 'native_script_input_host_exchange') return invoke(command, args)
            if (args.end !== 'close') throw new Error('Synthetic lost exchange')
            dialog.resolve()
            return { state: 'closed' }
        })
        loseEnds()
        await expect(runChatInteraction(press, () => 0, operations())).resolves.toBeUndefined()
    })

    it('ends with the name of what the native engine declines, and runs it nowhere else', async () => {
        const run = native([{ kind: 'declined', name: 'lua-std:collectgarbage' }])
        await expect(runChatInteraction(press, () => 1, operations())).rejects.toThrow(refusal('Lua'))
        expect(run.requests).toHaveLength(1)
        expect(live().scriptstate ?? {}).toEqual({})
        expect(get(ReloadChatPointer)).toEqual({})
    })
})

describe('the /multisend of a native run', () => {
    /** What the store holds at each request, which the native send reads. */
    const requests = () => {
        const sent: { rows: string[]; reserved: boolean; more: boolean }[] = []
        boundary.send.mockImplementation(async ({ nativeIntent }: { nativeIntent?: string }, reservation: GenerationReservation) => {
            expect(nativeIntent).toBe('ordinary')
            sent.push({ rows: (await stored()).message.map(({ data }) => data), reserved: reservation.isCurrent(),
                more: heldFollowUps().includes('multisend') })
            return true
        })
        return sent
    }

    it.each([
        ['ended', {}, undefined],
        ['failed after them', { error: 'Synthetic boom' }, 'Synthetic boom'],
    ])('sends each part over the stored chat after a press that %s', async (_name, end, message) => {
        const sent = requests()
        native([[{ variables: { $a: '1' }, end: { ...end, sends: ['one|||two', 'clear|||three'] } }]])
        const press = runChatInteraction({ kind: 'button', data: 'go' }, () => 0, operations())
        await (message ? expect(press).rejects.toThrow(message) : expect(press).resolves.toBeUndefined())
        // Each reply but the last knows that more waits for it.
        expect(sent).toEqual([['m1 row', 'm2 row', 'one'], ['m1 row', 'm2 row', 'one', 'two'], ['three']]
            .map((rows, index) => ({ rows, reserved: true, more: index < 2 })))
        expect(heldFollowUps()).toEqual([])
        expect(live().scriptstate).toEqual({ $a: '1' })
        expect(isGenerationReserved()).toBe(false)
    })

    it('sends nothing when a message cannot be stored', async () => {
        const sent = requests()
        native([[{ end: { sends: ['one|||two', 'three'] } }]])
        vi.spyOn(runtime, 'flushPendingDataLocally').mockRejectedValue(new Error('Synthetic full disk'))
        await expect(runChatInteraction(press, () => 0, operations())).rejects.toThrow(language.chatConversationActionFailed)
        expect(sent).toEqual([])
        expect(isGenerationReserved()).toBe(false)
    })

    it('leaves a chat to open that was asked for during the reply it waits for', async () => {
        const sent = requests()
        native([[{ end: { sends: ['one'] } }]])
        const reply = reserveGeneration()!
        noteNativeSend(TARGET)
        const waits = vi.spyOn(doingChat, 'subscribe')
        const pressed = runChatInteraction(press, () => 0, operations())
        await vi.waitFor(() => expect(waits).toHaveBeenCalled())
        const sendStarted = watchForSend()
        runtime.fenceNavigation()
        const ended: boolean[] = []
        const stop = doingChat.subscribe(() => { ended.push(sendStarted()) })
        reply.release()
        await pressed
        stop()
        expect(ended).not.toContain(true)
        expect(sent).toEqual([])
    })

    it('ends the rest on Stop', async () => {
        native([[{ end: { sends: ['one|||two', 'three'] } }]])
        boundary.send.mockImplementationOnce(async () => { get(generationCancellation)!(); return false })
        await runChatInteraction(press, () => 0, operations())
        expect(boundary.send).toHaveBeenCalledOnce()
        expect((await stored()).message.map(({ data }) => data)).toEqual(['m1 row', 'm2 row', 'one'])
    })

    it('uses the reservation of a composer send and returns its text after the last reply', async () => {
        const sent = requests()
        native([[{ end: { text: 'Edited', sends: ['one'] } }]])
        const reservation = reserveGeneration()!
        const { signal } = new AbortController()
        await expect(runInputInteraction('Hello', { signal, reservation })).resolves.toEqual({ kind: 'ended', text: 'Edited' })
        expect(sent).toEqual([{ rows: ['m1 row', 'm2 row', 'one'], reserved: true, more: false }])
        expect(boundary.send.mock.calls[0][1]).toBe(reservation)
        expect(reservation.isCurrent()).toBe(true)
        reservation.release()
    })

    it('stores the typed message once, after the replies to what its trigger sends', async () => {
        native([[{ variables: { $a: '1' }, end: { text: 'Typed', sends: ['one|||two'] } }]])
        const interaction = boundary.invoke.getMockImplementation()!
        const append = async (expectedRevision: number, message: Message) => {
            const { revision } = await store.commit({ expectedRevision, conversations: [{ type: 'replace-range', ...TARGET,
                start: (await stored()).message.length, deleteCount: 0, messages: [message] }] })
            return { kind: 'committed' as const, revision, affectedUnitKeys: [MESSAGES], emotions: [] }
        }
        boundary.invoke.mockImplementation(async (command, args) => {
            if (command !== 'native_script_input') return interaction(command, args)
            const { phase, expectedRevision, text } = args.request
            return phase === 'chained' ? append(expectedRevision, { role: 'user', data: text, chatId: 'typed' }) : { kind: 'interactive', name: 'trigger-sends' }
        })
        let replies = 0
        boundary.send.mockImplementation(async () => {
            const reply = row(`reply-${++replies}`)
            await runNativeScriptCommand(runtime, TARGET, ({ expectedRevision }) => append(expectedRevision, reply))
            return true
        })
        const reservation = reserveGeneration()!
        const { signal } = new AbortController()
        const target = runtime.captureSelectedConversationTarget()!
        await expect(submitNativeInput(runtime, { target, character: getDatabase().characters[1], text: 'Hello', historyWindow: false,
            generation: { signal, reservation }, stopped: () => runtime.captureSelectedConversationTarget()?.navigationGeneration !== target.navigationGeneration })).resolves.toEqual({ kind: 'stored' })
        const rows = ['m1 row', 'm2 row', 'one', 'reply-1 row', 'two', 'reply-2 row', 'Typed']
        expect((await stored()).message.map(({ data }) => data)).toEqual(rows)
        expect(live().message.at(-1)!.data).toBe('Typed')
        expect(reservation.isCurrent()).toBe(true)
        reservation.release()
    })
})

describe('runInputInteraction', () => {
    it('stores what the input scripts wrote, reports every failed listener and returns their text', async () => {
        const run = native([[{ variables: { $a: '1' } }, { end: { text: 'Edited {{user}}', listenerNotice: { errors: [
            { script: 'Synthetic card', message: '[string "..."]:2: edit boom' }, { script: 'Synthetic module', message: '[string "..."]:3: edit boom' }] } } }], [{ end: {} }]])
        const reservation = reserveGeneration()!
        const generation = { signal: new AbortController().signal, reservation }
        await expect(runInputInteraction('Hello', generation, 'submitted')).resolves.toEqual({ kind: 'ended', text: 'Edited {{user}}' })
        expect(run.requests[0].step.effectivePresetId).toBe('submitted')
        expect(live().scriptstate).toEqual({ $a: '1' })
        expect(get(alertStore)).toMatchObject({ type: 'error', msg: [language.risuNest.luaInputError,
            'Synthetic card: [string "..."]:2: edit boom', 'Synthetic module: [string "..."]:3: edit boom'].join('\n\n') })
        expect(run.requests[0].step.action).toEqual({ kind: 'input', text: 'Hello' })
        await expect(runInputInteraction('Hello', generation)).resolves.toEqual({ kind: 'ended', text: 'Hello' })
        reservation.release()
    })

    it('runs beside a press that waits, and stores what a press writes while it waits itself', async () => {
        const [dialog, picked] = [deferred<void>(), deferred<void>()]
        const run = native([[{ wait: dialog.promise, end: {} }], [{ wait: picked.promise, end: { text: 'Edited' } }],
            [{ variables: { $picked: '1' }, end: {} }]])
        const earlier = runChatInteraction(press, () => 0, operations())
        await vi.waitFor(() => expect(run.steps()).toEqual(['start']))
        const reservation = reserveGeneration()!
        const sent = runInputInteraction('Hello', { signal: new AbortController().signal, reservation })
        await vi.waitFor(() => expect(run.steps()).toEqual(['start', 'start']))
        dialog.resolve()
        await earlier
        await runChatInteraction({ kind: 'button', data: 'pick' }, () => 0, operations())
        expect((await stored()).scriptstate).toEqual({ $picked: '1' })
        picked.resolve()
        await expect(sent).resolves.toEqual({ kind: 'ended', text: 'Edited' })
        expect(run.steps()).toEqual(['start', 'start', 'start', 1])
        reservation.release()
    })

    it('runs nothing when the native engine declines', async () => {
        native([{ kind: 'declined', name: 'lua-std:collectgarbage' }])
        await expect(runInputInteraction('Hello', undefined)).resolves.toEqual({ kind: 'declined', name: 'lua-std:collectgarbage' })
        expect(live().scriptstate ?? {}).toEqual({})
    })
})

describe('/trigger in the composer', () => {
    it('ends after the running effect on Stop and keeps what the run did', async () => {
        const dialog = deferred<void>()
        const run = native([[{ wait: dialog.promise, variables: { $a: '1' }, end: {} }]])
        const reservation = reserveGeneration()!
        const stop = new AbortController()
        const running = processMultiCommand('/trigger press', undefined, { signal: stop.signal, reservation }, undefined, 'composer')
        await vi.waitFor(() => expect(run.steps()).toEqual(['start']))
        loseEnds()
        stop.abort()
        await vi.waitFor(() => expect(run.halts).toEqual(['stop']), { timeout: 5_000 })
        dialog.resolve()
        await expect(running).resolves.toBe('')
        reservation.release()
        expect(live().scriptstate).toEqual({ $a: '1' })
        expect(run.requests[0].step.action).toEqual({ kind: 'trigger', name: 'press' })
    })

    it('starts nothing when Stop comes while an earlier run is open', async () => {
        const dialog = deferred<void>()
        const run = native([[{ wait: dialog.promise, end: {} }], [{ variables: { $a: '1' }, end: {} }]])
        const first = runChatInteraction(press, () => 0, operations())
        await vi.waitFor(() => expect(run.steps()).toEqual(['start']))
        const reservation = reserveGeneration()!
        const stop = new AbortController()
        const second = runTriggerCommand('press', { signal: stop.signal, reservation })
        stop.abort()
        dialog.resolve()
        await first
        await expect(second).rejects.toThrow(ConversationSessionInactiveError)
        expect(run.steps()).toEqual(['start'])
        reservation.release()
    })

    it('never loads the complete conversation, also when the native engine declines', async () => {
        const run = native([[{ variables: { $a: '1' }, end: {} }], { kind: 'declined', name: 'command' }])
        const reservation = reserveGeneration()!
        const complete = vi.spyOn(runtime, 'acquireCompleteConversation')
        const press = () => processMultiCommand('/trigger press', undefined, {
            signal: new AbortController().signal, reservation,
            withCompleteConversation: run => operations().withCompleteSelectedConversation('chat-command', run),
        }, undefined, 'composer')
        try {
            await press()
            await expect(press()).rejects.toThrow(refusal(language.risuNest.nativeGeneration.anyPart))
        } finally { reservation.release() }
        expect(run.requests.filter(request => request.step.kind === 'start')).toHaveLength(2)
        expect(complete).not.toHaveBeenCalled()
        expect(live().scriptstate).toEqual({ $a: '1' })
    })
})
