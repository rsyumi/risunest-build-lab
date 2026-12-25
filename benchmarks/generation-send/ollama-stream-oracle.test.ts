import { afterAll, beforeAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { get } from 'svelte/store'

const startup = vi.hoisted(() => ({ roots: [] as (() => void)[], disposers: [] as (() => void)[], ready: false }))
vi.mock('svelte/internal/client', async original => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (start: () => void) => {
        if (startup.ready) return actual.effect_root(start)
        let dispose: (() => void) | undefined
        startup.roots.push(() => { dispose = actual.effect_root(start); startup.disposers.push(dispose) })
        return () => dispose?.()
    } }
})

vi.mock('../../src/ts/process/luaRuntime', async (original) => (await import('./happyDomLuaRuntime')).luaRuntimeWithNodeLoader(original))

import { luaAssetResponse } from './happyDomLuaRuntime'
import { pluginV2 } from '../../src/ts/plugins/plugins.svelte'
import { getDatabase, type Chat } from '../../src/ts/storage/database.svelte'
import { generateResponseCandidate, moveResponseCandidate } from '../../src/ts/durableReroll'
import { precomputedResponseVariants, recoverRerollMessages } from '../../src/ts/responseVariants'
import type { ActiveConversationMutationEvent, ActiveConversationSession } from '../../src/ts/storage/activeConversationSession'
import { sendChat } from '../../src/ts/process/index.svelte'
import { generationCancellation, reserveGeneration } from '../../src/ts/process/generationState'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { CharEmotion } from '../../src/ts/stores.svelte'
import { allowTestLoopbackOrigin } from '../../tests/support/testNetwork'
import { startOllamaFixture } from '../../tests/native/ollamaFixture.mjs'
import { databaseFor, installCase, outputObservation, storedConversation, writeFreshCapture, type Base } from './openaiOracleSupport'

type Fixture = Awaited<ReturnType<typeof startOllamaFixture>>
type Step = Parameters<Fixture['setStream']>[0][number]
type Rule = { type: 'editoutput'; in: string; out: string }
type Scenario = {
    id: string
    steps: Step[]
    visible: string[]
    stored: string
    stopBefore?: number
    error?: string
    rules?: Rule[]
    character?: Record<string, unknown>
    buffered?: string
    // Stored settings beside the streaming ones.
    root?: Record<string, unknown>
    trackCounter?: boolean
    // At a held terminal write, wait for this many row states before releasing it.
    // The producer can error a JS ReadableStream before a queued update is consumed.
    terminalAfterStates?: number
}

const baseFile = 'tests/fixtures/native-generation/ollama-text.json'
const base = JSON.parse(readFileSync(baseFile, 'utf8')) as Base
const frame = (content: string, done = false) => ({ message: { role: 'assistant', content }, done })
const line = (content: string, done = false): Step => ({ lines: [frame(content, done)] })
const held = (step: Step): Step => ({ ...step, hold: true })
const utf8 = Buffer.from(JSON.stringify(frame('한글 🦊.', true)) + '\n')
const split = utf8.indexOf(Buffer.from('🦊'))
const prematureEof = 'Did not receive done or success response in stream.'
const stopSteps = [held(line('First')), held(line(' second')), held(line(' third.', true))]
const scenarios: Scenario[] = [
    { id: 'plain', steps: [line(' First'), line(' second'), line(' third. ', true)],
        visible: ['', 'First', 'First second', 'First second third.'], stored: 'First second third.' },
    { id: 'thinking', steps: [{ lines: [{ message: { thinking: 'A thought.' }, done: false }] }, line('Reply.', true)],
        visible: ['', '<Thoughts>\nA thought.\n</Thoughts>', '<Thoughts>\nA thought.\n</Thoughts>\n\nReply.'],
        stored: '<Thoughts>\nA thought.\n</Thoughts>\n\nReply.' },
    { id: 'multiple-lines-and-split-utf8', steps: [
        { lines: [frame('First '), frame('second ')] },
        { bytes: [...utf8.subarray(0, split - 2)], hold: true },
        { bytes: [...utf8.subarray(split - 2, split + 1)], hold: true },
        { bytes: [...utf8.subarray(split + 1)], hold: true },
    ], visible: ['', 'First', 'First second', 'First second 한글 🦊.'], stored: 'First second 한글 🦊.' },
    { id: 'output-regex', steps: [line('cat'), line('alog'), line(' END.', true)], rules: [
        { type: 'editoutput', in: '^cat\\b', out: 'dog' },
        { type: 'editoutput', in: ' END\\.$', out: ' closed.' },
    ], visible: ['', 'dog', 'catalog', 'catalog closed.'], stored: 'catalog closed.' },
    { id: 'output-emotion', steps: [line('smile'), held(line(' cry.', true))], terminalAfterStates: 2,
        character: { emotionImages: [['Happy', 'assets/happy.png'], ['Sad', 'assets/sad.png']] },
        rules: [
            { type: 'editoutput', in: 'smile', out: '@@emo Happy' },
            { type: 'editoutput', in: 'cry', out: '@@emo Sad' },
            { type: 'editoutput', in: 'smile', out: '@@emo Missing' },
        ], visible: ['', 'smile', 'smile cry.'], stored: 'smile cry.' },
    { id: 'provider-cbs', steps: [line('Hello '), line('{{user}}.{{addvar::n::1}}', true)], trackCounter: true,
        visible: ['', 'Hello', 'Hello Synthetic user.{{addvar::n::1}}'], stored: 'Hello Synthetic user.' },
    ...[0, 1, 2].map(stopBefore => ({ id: 'stop-before-' + stopBefore, steps: stopSteps, stopBefore,
        visible: ['', 'First', 'First second'].slice(0, stopBefore + 1),
        stored: ['', 'First', 'First second'][stopBefore] })),
    { id: 'error-before-text', steps: [held({ lines: [{ error: 'Synthetic early failure' }] })],
        terminalAfterStates: 1, visible: [''], stored: '', error: 'Synthetic early failure' },
    { id: 'provider-error', steps: [line('Kept.'), held({ lines: [{ error: 'Synthetic stream failure' }] })],
        terminalAfterStates: 2, visible: ['', 'Kept.'], stored: 'Kept.', error: 'Synthetic stream failure' },
    { id: 'eof-without-done', steps: [line('Kept.'), held({ bytes: [10] })],
        terminalAfterStates: 2, visible: ['', 'Kept.'], stored: 'Kept.', error: prematureEof },
    { id: 'eof-mid-line', steps: [line('Kept.'), held({ bytes: [...Buffer.from('{"message":{"content":"unfinished')] })],
        terminalAfterStates: 2, visible: ['', 'Kept.'], stored: 'Kept.', error: prematureEof },
    { id: 'escape-output', steps: [line('Unexpected stream.', true)], buffered: 'Hello {{user}}.',
        visible: [], stored: 'Hello \uE9B8\uE9B8user\uE9B9\uE9B9.' },
    // Each snapshot is trimmed before the scripts run, so `Sec` never gains the rule's period.
    { id: 'remove-incomplete', root: { removeIncompleteResponse: true },
        steps: [held(line('No stop yet')), held(line('. Sec')), held(line('ond')), held(line(' part! Tail', true))],
        rules: [{ type: 'editoutput', in: 'Sec$', out: 'Sec.' }],
        visible: ['', '', 'No stop yet.', 'No stop yet.', 'No stop yet. Second part!'], stored: 'No stop yet. Second part!' },
    { id: 'remove-incomplete-thinking', root: { removeIncompleteResponse: true },
        steps: [held({ lines: [{ message: { thinking: 'A thought.' }, done: false }] }), held(line('Reply ends. Then')), held(line(' more', true))],
        visible: ['', '<Thoughts>\nA thought.\n</Thoughts>', '<Thoughts>\nA thought.\n</Thoughts>\n\nReply ends.',
            '<Thoughts>\nA thought.\n</Thoughts>\n\nReply ends.'],
        stored: '<Thoughts>\nA thought.\n</Thoughts>\n\nReply ends.' },
]

const activateRoots = () => {
    startup.ready = true
    for (const activate of startup.roots.splice(0)) activate()
}

async function observe(entry: Scenario) {
    const fixture = await startOllamaFixture({ corsOrigin: globalThis.location.origin })
    const revoke = allowTestLoopbackOrigin(fixture.origin)
    const controller = new AbortController()
    let sendFinished: Promise<unknown> | undefined
    let detach: (() => void) | undefined
    try {
        fixture.setStream(entry.steps)
        const streaming = entry.buffered === undefined
        if (!streaming) fixture.setReply({ content: entry.buffered })
        const runtime = await installCase(databaseFor(base, {
            root: { ...entry.root, ollamaURL: fixture.origin, useStreaming: true, streamingDisplayOptimizationMode: 'off' },
            preset: { useStreaming: true },
            character: { ...entry.character, escapeOutput: !streaming, customscript: entry.rules ?? [] },
            ...(entry.trackCounter ? { conversation: { scriptstate: { preserve: 'value', $n: '0' } } } : {}),
        }), 'stream-oracle-' + entry.id, activateRoots)
        expect(getDatabase().useStreaming).toBe(true)
        expect(getDatabase().streamingDisplayOptimizationMode).toBe('off')
        const before = await storedConversation()
        const visibleStates: string[] = []
        const streamingCounters: unknown[] = []
        let streamedCount = 0
        let opened = false
        let closed = false
        const recordCommit = (event: ActiveConversationMutationEvent | null) => {
            if (!event) return
            if (event.conversation.isStreaming === true) opened = true
            if (opened && event.conversation.isStreaming === false) closed = true
            for (const mutation of event.mutations) {
                for (const message of mutation.messages) {
                    if (message.role === 'char' && message.generationInfo?.generationId === message.chatId && message.chatId) {
                        visibleStates.push(message.data)
                        if (streaming && !closed) {
                            streamedCount += 1
                            if (entry.trackCounter) {
                                const variables = event.conversation.scriptstate as Record<string, unknown>
                                streamingCounters.push(variables?.$n)
                            }
                        }
                    }
                }
            }
        }
        resetScriptCache()
        CharEmotion.set({})
        const emotionImages = entry.character?.emotionImages
        const emotionNames = () => (get(CharEmotion).character ?? []).map(emotion => emotion[0])
        let heldEmotions: string[] = []
        const reservation = reserveGeneration(() => controller.abort())
        if (!reservation) throw new Error('Could not reserve Send')
        let session: ActiveConversationSession | null = null
        let unsubscribeSession: (() => void) | undefined
        // Send promotes the selected conversation before writing rows.
        const bindSession = () => {
            const next = runtime.getActiveConversationSession()
            if (next === session) return
            unsubscribeSession?.()
            session = next
            unsubscribeSession = session?.subscribe(recordCommit)
        }
        const unsubscribeSource = runtime.subscribeActiveConversationViewportSource(bindSession)
        detach = () => {
            unsubscribeSource()
            unsubscribeSession?.()
            reservation.release()
        }
        bindSession()
        const started = Date.now()
        const pending = sendChat({ historyLimit: false, signal: controller.signal }, reservation).then(
            returned => ({ returned, error: null }),
            (error: unknown) => ({ returned: null, error: error instanceof Error ? error.message : String(error) }),
        )
        sendFinished = pending
        const waitBeforeSettlement = (check: () => void) => Promise.race([
            vi.waitFor(check, { timeout: 3_000 }),
            pending.then(result => { throw new Error('Send settled before its fixture gate: ' + JSON.stringify(result)) }),
        ])
        for (const [index, step] of entry.steps.entries()) {
            if (!step.hold) continue
            const stopHere = entry.stopBefore === index
            const statesBeforeWrite = stopHere ? entry.visible.length
                : index === entry.steps.length - 1 ? entry.terminalAfterStates : undefined
            await waitBeforeSettlement(() => {
                expect(fixture.heldStreamSteps).toEqual([index])
                if (statesBeforeWrite !== undefined) {
                    expect(opened).toBe(true)
                    expect(visibleStates).toEqual(entry.visible.slice(0, statesBeforeWrite))
                }
            })
            if (emotionImages) {
                heldEmotions = emotionNames()
                expect(heldEmotions).toEqual(['Happy'])
            }
            if (stopHere) {
                const stop = get(generationCancellation)
                if (!stop) throw new Error('Stop action unavailable during Send')
                stop()
                await vi.waitFor(() => expect(fixture.abortedCount).toBe(1))
                break
            }
            fixture.releaseStep(index)
        }
        const outcome = await pending
        const ended = Date.now()
        const settledEmotions = emotionNames()
        if (emotionImages) expect(settledEmotions).toEqual(['Happy', 'Happy', 'Sad'])
        const settled = await storedConversation()
        await runtime.flushPendingDataLocally('stream-oracle-' + entry.id + '-result')
        const durable = await storedConversation()
        const settledReply = settled.message.length > before.message.length ? settled.message.at(-1)! : null
        const streamingStates = visibleStates.slice(0, streamedCount)
        expect(streamingStates).toEqual(entry.visible)
        expect(visibleStates.at(-1)).toBe(entry.stored)
        if (!streaming) expect(visibleStates.every(text => text === entry.stored)).toBe(true)
        expect(opened).toBe(streaming)
        expect(closed).toBe(streaming)
        if (entry.trackCounter) {
            expect(before.scriptstate?.$n).toBe('0')
            expect(streamingCounters).toEqual(['0', '0', '0'])
            expect(settled.scriptstate?.$n).toBe('1')
            expect(durable.scriptstate?.$n).toBe('1')
            expect(visibleStates.slice(streamedCount)).toContain(entry.stored)
        }
        expect(outcome).toEqual({ returned: entry.error ? null : entry.stopBefore === undefined, error: entry.error ?? null })
        expect(durable.message.slice(0, before.message.length)).toEqual(before.message)
        expect(durable.message).toHaveLength(before.message.length + 1)
        expect(settled.message.slice(0, before.message.length)).toEqual(before.message)
        // Before any text is applied, the empty row can reach the store via the background save.
        if (settledReply === null) {
            expect(entry.visible).toEqual([''])
            expect(settled.message).toHaveLength(before.message.length)
        } else {
            expect(settled.message).toHaveLength(before.message.length + 1)
            expect(settledReply).toEqual(durable.message.at(-1))
        }
        const durableReply = durable.message.at(-1)!
        const storedRow = outputObservation(durableReply, started, ended)
        expect(storedRow).toMatchObject({
            text: entry.stored, role: 'char', saying: 'character', timeWithinSend: true, chatIdIsGenerationId: true,
        })
        expect(fixture.requestCount).toBe(1)
        const request = fixture.requests[0]
        expect(request).toMatchObject({ method: 'POST', url: '/api/chat', json: { model: 'synthetic-model', stream: streaming } })
        expect(fixture.heldCount).toBe(0)
        return {
            id: entry.id, steps: entry.steps, stopBefore: entry.stopBefore ?? null, buffered: entry.buffered ?? null,
            rules: entry.rules ?? [], root: entry.root ?? {}, terminalAfterStates: entry.terminalAfterStates ?? null,
            request: { method: request.method, path: request.url, body: request.text },
            visibleStates, streamingStates, outcome,
            ...(emotionImages ? { emotionImages, heldEmotions, settledEmotions } : {}),
            ...(entry.trackCounter ? { counter: {
                name: 'n', initial: before.scriptstate?.$n, streaming: streamingCounters, stored: durable.scriptstate?.$n,
            } } : {}),
            storedAtSettlement: settledReply ? { ...storedRow, messageTime: settledReply.time } : null,
            storedRow: { ...storedRow, messageTime: durableReply.time },
        }
    } finally {
        controller.abort()
        try {
            await fixture.close()
            await sendFinished
        } finally {
            detach?.()
            revoke()
        }
    }
}

const cases: Awaited<ReturnType<typeof observe>>[] = []

beforeAll(() => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
})

for (const entry of scenarios) {
    it('captures real Ollama Send: ' + entry.id, async () => {
        cases.push(await observe(entry))
    }, 30_000)
}

it('feeds the previous visible reply to streamed Lua before plugin and regex edits, then runs onOutput after parsing', async () => {
    const fetch = globalThis.fetch
    const edit = (text: string) => text + ' MARK'
    const code = `listenEdit("editOutput", function(id, value, meta)
    local previous = getChat(id, meta.index)
    if previous.role ~= "char" then error("Missing reply") end
    return value .. "[" .. previous.data .. "]"
end)
function onOutput(id)
    setChatVar(id, "seen", getChatData(id, getChatLength(id) - 1))
end`
    const wasm = createRequire(import.meta.url).resolve('wasmoon/dist/glue.wasm')
    vi.stubGlobal('fetch', async (input: RequestInfo | URL, init?: RequestInit) => {
        if (input === wasm && init?.credentials === 'same-origin' && !init.method) {
            return new Response(new Uint8Array(readFileSync(wasm)), { headers: { 'Content-Type': 'application/wasm' } })
        }
        return luaAssetResponse(input) ?? fetch(input, init)
    })
    pluginV2.editoutput.add(edit)
    try {
        await observe({
            id: 'lua-visible-history', steps: [line('A'), held(line('B', true))], terminalAfterStates: 2,
            character: { triggerscript: [{ type: 'start', comment: '', conditions: [], effect: [{ type: 'triggerlua', code }] }] },
            rules: [
                { type: 'editoutput', in: 'MARK$', out: 'RULE' },
                { type: 'editoutput', in: '^AB', out: '{{setvar::parsed::yes}}AB' },
            ],
            visible: ['', 'A[] RULE', '{{setvar::parsed::yes}}AB[A[] RULE] RULE'],
            stored: 'AB[A[] RULE] RULE',
        })
        expect((await storedConversation()).scriptstate).toMatchObject({ $parsed: 'yes', $seen: 'AB[A[] RULE] RULE' })
    } finally {
        pluginV2.editoutput.delete(edit)
        vi.unstubAllGlobals()
    }
}, 30_000)

it('persists a buffered reroll that auto-continues through two replacements', async () => {
    const fixture = await startOllamaFixture({ corsOrigin: globalThis.location.origin })
    const revoke = allowTestLoopbackOrigin(fixture.origin)
    const controller = new AbortController()
    let pending: Promise<boolean> | undefined
    let releaseReservation: (() => void) | undefined
    let releaseConversation: (() => void) | undefined
    const alternative = 'Earlier alternative.'
    const original = precomputedResponseVariants(
        { role: 'char', chatId: 'original-reply', data: 'Original reply.', saying: 'character' },
        ['Original reply.', alternative],
    )
    const expected = ['New reply', 'New reply goes on', 'New reply goes on and ends.']
    const replies = ['New reply', ' goes on', ' and ends.']
    try {
        const runtime = await installCase(databaseFor(base, {
            root: { ollamaURL: fixture.origin, autoContinueChat: true, autoContinueMinTokens: 0, useStreaming: false },
            preset: { useStreaming: false },
            messages: [...base.messages, original],
        }), 'reroll-auto-continue', activateRoots)
        expect(getDatabase().autoContinueChat).toBe(true)
        expect(getDatabase().useStreaming).toBe(false)
        const acquireConversation = async () => {
            const lease = await runtime.acquireCompleteConversation('reroll-auto-continue')
            releaseConversation = () => lease.release()
        }
        await acquireConversation()
        const currentChat = () => getDatabase().characters[0].chats[0]
        const session = () => runtime.getActiveConversationSession()
        const createId = () => crypto.randomUUID()
        const flush = () => runtime.flushPendingDataLocally('reroll-auto-continue')
        const rows = (chat: Chat) => chat.message.slice(base.messages.length).map(row => row.data)
        const inspect = async () => {
            const chat = (await storedConversation()) as Chat
            const last = chat.message.at(-1)!
            return {
                rows: rows(chat),
                latestId: last.chatId,
                recoveryAnchor: chat.rerollRecovery?.firstOutput?.id ?? null,
                phase: chat.rerollRecovery?.phase ?? null,
                recoveredRows: rows({ ...chat, message: recoverRerollMessages(chat) }),
                variantTexts: last.responseVariants?.candidates.map(candidate => candidate.messages.map(row => row.data)) ?? [],
                selectedText: last.responseVariants?.candidates.find(candidate => candidate.id === last.responseVariants?.selectedId)
                    ?.messages.at(-1)?.data ?? null,
            }
        }
        const rounds: Awaited<ReturnType<typeof inspect>>[] = []
        const reservation = reserveGeneration(() => controller.abort())
        if (!reservation) throw new Error('Could not reserve reroll')
        releaseReservation = () => reservation.release()
        fixture.hold()
        pending = generateResponseCandidate({
            chat: currentChat(), currentChat, session, isCurrent: () => currentChat().id === 'conversation',
            createId, flush, aborted: () => controller.signal.aborted,
            generate: async () => {
                const completed = await sendChat({ historyLimit: false, signal: controller.signal }, reservation)
                rounds.push(await inspect())
                return completed
            },
        })
        for (const [round, reply] of replies.entries()) {
            await Promise.race([
                fixture.waitForRequests(round + 1),
                pending.then(completed => { throw new Error('Reroll settled before the next request: ' + completed) }),
            ])
            if (round > 0) rounds.push(await inspect())
            fixture.setReply({ content: reply })
            fixture.release()
            if (round < replies.length - 1) fixture.hold()
        }
        const completed = await pending
        const final = await inspect()
        writeFreshCapture('RISUNEST_REROLL_AUTO_CONTINUE', { rounds, final, completed,
            requests: fixture.requests.map(request => ({ method: request.method, path: request.url, json: request.json })),
        })
        expect(fixture.requests.map(request => ({ method: request.method, stream: request.json.stream }))).toEqual(
            replies.map(() => ({ method: 'POST', stream: false })),
        )
        expect(rounds.map(round => round.rows)).toEqual(expected.map(text => [text]))
        expect(rounds.map(round => round.phase)).toEqual(replies.map(() => 'generating'))
        expect(rounds.map(round => round.recoveredRows)).toEqual(replies.map(() => [original.data]))
        expect(completed).toBe(true)
        expect(final).toMatchObject({ rows: [expected[2]], phase: null,
            variantTexts: [[original.data], [alternative], [expected[2]]], selectedText: expected[2] })
        releaseConversation?.()
        expect(await runtime.refreshActiveWorkingSetFromStore(runtime.revision)).toMatchObject({ kind: 'committed', projection: 'applied' })
        await acquireConversation()
        expect(rows(currentChat())).toEqual([expected[2]])
        for (const [direction, text] of [[-1, alternative], [-1, original.data], [1, alternative], [1, expected[2]]] as const) {
            expect(moveResponseCandidate(currentChat(), session(), direction, createId)).toBe(true)
            await flush()
            expect(await inspect()).toMatchObject({ rows: [text], selectedText: text })
        }
        expect(fixture.requestCount).toBe(3)
    } finally {
        controller.abort()
        try {
            await fixture.close()
            await pending
        } finally {
            releaseConversation?.()
            releaseReservation?.()
            revoke()
        }
    }
}, 30_000)

afterAll(() => {
    for (const dispose of startup.disposers.splice(0)) dispose()
    vi.restoreAllMocks()
    const output = process.env.RISUNEST_OLLAMA_STREAM_ORACLE
    if (output && cases.length === scenarios.length) {
        writeFileSync(output, JSON.stringify({
            schema: 1, complete: true, baseFile, displayMode: 'off', cases,
        }, null, 2) + '\n', { flag: 'wx' })
    }
})
