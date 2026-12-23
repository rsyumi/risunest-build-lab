import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { Chat, Message, character, customscript } from '../storage/database.svelte'
import { selectSingleFile } from '../util'
import { exportRegex, importRegex } from './scripts'
import { invoke } from '@tauri-apps/api/core'
import { nativeDisplayContext, renderDisplayNatively, type NativeDisplayContext, type NativeDisplayRunner } from '../parser/nativeDisplayRender'
import { openDisplayHistory } from '../parser/displayHistory'
import { DeferredInlayMarkerRegistry } from './files/inlayRenderSource'
import { DisplayReadRecord } from './scriptVariableReads'
import { LLMFormat, LLMProvider, LLMTokenizer } from '../model/types'

vi.mock('@tauri-apps/api/core', async () => (await import('../globalApi.testSupport')).tauriCoreModule())
vi.mock('./files/inlays', () => ({}))

it('keeps the existing regex list when file selection is cancelled', async () => {
    const scripts: customscript[] = [{ comment: 'Existing', in: '', out: '', type: 'editinput' }]
    vi.mocked(selectSingleFile).mockResolvedValueOnce(null)
    await expect(importRegex(scripts)).resolves.toBe(scripts)
    vi.mocked(selectSingleFile).mockResolvedValueOnce(null)
    await expect(importRegex()).resolves.toEqual([])
})
import { setRuntimePerformanceProfile } from '../runtimePerformanceProfile'
import { registerActiveHistoryWindow } from './historyWindowIndex'
import { createStoreHistoryWindow, historyMessages } from './tests/historyWindowTestUtils'
import { createHistoryWindowController } from './historyWindowController'
import * as polyfill from '../polyfill'
import { InMemoryWorker, StallingWorker } from '../../../tests/support/regexWorker'
import { RegexWorkerClient } from './regexWorkerClient'
import { executeRegexPlanSync, getRegexExecutionPlan } from './regexExecutionPlan'
import { language } from '../../lang'
import { alertNormal, alertToast } from '../alert'
import { downloadFile } from '../globalApi.svelte'
import { bindGenerationRegexOwner, reserveGeneration } from './generationState'
import {
    ActiveConversationSession,
    cloneConversationMetadata,
    ConversationSessionStaleError,
} from '../storage/activeConversationSession'
import { createMetadataOnlySelectedConversation } from '../storage/selectedConversationLifecycle'
import type { PersistentDataRuntime } from '../storage/persistentDataRuntime'
import { ConversationSessionInactiveError } from '../storage/activeConversationSession'
import type { SelectedConversationTarget } from '../storage/activeWorkingSet.svelte'
import type { AnchoredChatMessageUiContext } from '../chatMessageUi'
import { editScriptMessage } from './scriptMessageEdit'

const mocks = vi.hoisted(() => {
    const state = {
        emotions: {} as Record<string, [string, string, number][]>,
        cbsPatternCalls: 0,
        replayParser: null as null | ((source: string) => string),
        cbsFirstPattern: 'x',
        cbsFirstError: null as Error | null,
        workerFailure: null as unknown,
        workerClient: null as RegexWorkerClient | null,
        workerFailures: [] as unknown[],
        workerCalls: 0,
        workerAvailable: false,
        workerData: 'worker-output',
        workerErrors: [] as Array<{ sourceIndex: number; error: Error }>,
        workerInput: null as string | null,
        nativeFailure: null as unknown,
        nativeCalls: 0,
        nativeData: undefined as string | undefined,
        nativeInput: null as string | null,
        currentChat: null as Chat | null,
        session: null as ActiveConversationSession | null,
        /** Stands in for the runtime while only some messages are loaded. */
        runtime: null as unknown,
        selectedCharIndex: 0,
        onHypaAddText: null as null | (() => void),
    }
    const charEmotionStore = {
        set(value: Record<string, [string, string, number][]>) {
            state.emotions = value
        },
    }
    return {
        state,
        charEmotionStore,
        selectedCharStore: {},
        triggerIdStore: {},
        pluginV2: {
            editinput: new Set<(data: string) => Promise<string | null>>(),
            editoutput: new Set<(data: string) => Promise<string | null>>(),
            editprocess: new Set<(data: string) => Promise<string | null>>(),
            editdisplay: new Set<(data: string) => Promise<string | null>>(),
        },
        database: {
            dynamicAssets: false,
            dynamicAssetsEditDisplay: false,
            presetRegex: [] as customscript[],
            characters: [] as never[],
        },
    }
})
const moduleMocks = vi.hoisted(() => ({
    getModuleAssets: vi.fn(() => []),
    getModuleRegexScripts: vi.fn(() => []),
}))
const scriptingsMocks = vi.hoisted(() => ({
    runLuaEditTrigger: vi.fn(async (_char: unknown, _mode: unknown, data: string) => data),
}))

vi.mock('svelte/store', async (importOriginal) => ({
    ...await importOriginal<typeof import('svelte/store')>(),
    get: (store: unknown) => {
        if (store === mocks.charEmotionStore) return mocks.state.emotions
        if (store === mocks.selectedCharStore) return mocks.state.selectedCharIndex
        if (store === mocks.triggerIdStore) return null
        return 0
    },
}))
vi.mock('src/ts/stores.svelte', () => ({
    CharEmotion: mocks.charEmotionStore,
    selectedCharID: mocks.selectedCharStore,
    CurrentTriggerIdStore: mocks.triggerIdStore,
}))
vi.mock('src/ts/storage/database.svelte', () => ({
    getDatabase: () => mocks.database,
    getCurrentCharacter: vi.fn(),
    getCurrentChat: vi.fn(() => mocks.state.currentChat),
}))
vi.mock('src/ts/storage/persistentDataRuntime.svelte', () => ({
    getPersistentDataRuntime: () => mocks.state.runtime ?? { getNativeGenerationGuards: () => [] },
    peekActiveConversationSession: () => mocks.state.session,
}))
vi.mock('src/ts/globalApi.svelte', () => ({ downloadFile: vi.fn() }))
vi.mock('src/ts/alert', () => ({ alertError: vi.fn(), alertNormal: vi.fn(), alertToast: vi.fn() }))
vi.mock('src/ts/util', () => ({ selectSingleFile: vi.fn() }))
vi.mock('src/ts/parser/parser.svelte', async () => (await import('src/ts/parser/parser.testSupport')).parserStubModule({
    assetRegex: /{{(img)::(.+?)}}/g,
    risuChatParser: (data: string, options?: { setChatVar?: (key: string, value: string) => void }) => {
        if (mocks.state.replayParser) return mocks.state.replayParser(data)
        if (data === '{{setvar::scratch::regex}}') {
            options?.setChatVar?.('scratch', 'regex')
            return 'written'
        }
        if(data === 'phase1-cbs-pattern'){
            mocks.state.cbsPatternCalls++
            if(mocks.state.cbsPatternCalls === 1){
                if(mocks.state.cbsFirstError){
                    throw mocks.state.cbsFirstError
                }
                return mocks.state.cbsFirstPattern
            }
            return 'x'
        }
        return data
    },
}))
vi.mock('src/ts/process/modules', () => moduleMocks)
vi.mock('src/ts/process/memory/hypamemory', () => ({
    HypaProcesser: class {
        private names: string[] = []
        async addText(names: string[]) {
            mocks.state.onHypaAddText?.()
            if (!mocks.database.dynamicAssetsEditDisplay) throw new Error('addText failed')
            this.names = names
        }
        async similaritySearch() {
            return this.names
        }
    },
}))
vi.mock('src/ts/process/scriptings', () => scriptingsMocks)
vi.mock('src/ts/plugins/plugins.svelte', () => ({
    pluginV2: mocks.pluginV2,
}))
vi.mock('src/ts/process/triggers', () => ({ runTrigger: vi.fn() }))
vi.mock('./regexWorkerClient', async (importOriginal) => {
    const original = await importOriginal<typeof import('./regexWorkerClient')>()
    return {
        ...original,
        isRegexWorkerAvailable: () => mocks.state.workerAvailable,
        getSharedRegexWorkerClient: () => mocks.state.workerClient ?? ({
            releaseContinuation() {},
            execute: async (_plan: unknown, input: string, options: { continuation: { start: number } }) => {
                mocks.state.workerCalls++
                mocks.state.workerInput = input
                if (mocks.state.workerFailures.length > 0) throw mocks.state.workerFailures.shift()
                if(mocks.state.workerFailure !== null){
                    throw mocks.state.workerFailure
                }
                return { data: mocks.state.workerData, errors: mocks.state.workerErrors,
                    steps: [{ index: options.continuation.start, matched: true }], nextIndex: options.continuation.start + 1 }
            },
        }),
    }
})
vi.mock('./nativeRegexBatch', () => ({
    tryExecuteNativeRegexBatch: async (_plan: unknown, input: string) => {
        mocks.state.nativeCalls++
        mocks.state.nativeInput = input
        if(mocks.state.nativeFailure !== null){
            throw mocks.state.nativeFailure
        }
        return mocks.state.nativeData === undefined
            ? undefined
            : { data: mocks.state.nativeData, errors: [] }
    },
}))

const {
    createPromptScriptOperationScope,
    editProcessHasEffects,
    processScriptFull,
    resetScriptCache,
} = await import('./scripts')
const { RegexExecutionTimeoutError, RegexWorkerResetError } = await import('./regexWorkerClient')
const { getCurrentCharacter, getCurrentChat } = await import('../storage/database.svelte')

function makeScript(input: string, output: string, flag = 'g'): customscript {
    return {
        comment: '',
        in: input,
        out: output,
        type: 'editoutput',
        flag,
        ableFlag: true,
    }
}

function makeCharacter(scripts: customscript[]): character {
    return {
        type: 'character',
        chaId: 'cache-character',
        customscript: scripts,
        emotionImages: [['happy', 'happy.png']],
    } as character
}

it('uses frozen capture script inputs without reading the live selected conversation or modules', async () => {
    const character = makeCharacter([])

    await processScriptFull(character, 'frozen', 'editdisplay', 0, { chatRole: 'char' }, {
        captureContext: {
            presetRegex: [],
            moduleRegexScripts: [],
            moduleAssets: [],
            dynamicAssets: false,
            dynamicAssetsEditDisplay: false,
            parserContext: {
                database: mocks.database as any,
                character,
                userName: 'Frozen User',
                personaPrompt: 'Frozen Persona',
                modules: [],
                moduleLorebooks: [],
                selectedCharID: 0,
                chatVariables: {},
                globalChatVariables: {},
                currentTime: 1,
            },
        },
    })

    expect(getCurrentCharacter).not.toHaveBeenCalled()
    expect(getCurrentChat).not.toHaveBeenCalled()
    expect(moduleMocks.getModuleAssets).not.toHaveBeenCalled()
    expect(moduleMocks.getModuleRegexScripts).not.toHaveBeenCalled()
})

describe('editprocess effects', () => {
    const editprocess = (output: string, flag = 'g'): customscript => ({ ...makeScript('x', output, flag), type: 'editprocess' })

    afterEach(() => {
        mocks.database.presetRegex = []
        mocks.pluginV2.editprocess.clear()
    })

    it('finds a plugin handler or a script that injects or sets an emotion', () => {
        expect(editProcessHasEffects(makeCharacter([editprocess('plain'), makeScript('x', '@@emo happy')]))).toBe(false)
        expect(editProcessHasEffects(makeCharacter([editprocess('@@emo happy')]))).toBe(true)
        expect(editProcessHasEffects(makeCharacter([editprocess('@@inject')]))).toBe(true)
        expect(editProcessHasEffects(makeCharacter([editprocess('note', 'g<inject>')]))).toBe(true)

        mocks.database.presetRegex = [editprocess('@@emo happy')]
        expect(editProcessHasEffects(makeCharacter([]))).toBe(true)
        mocks.database.presetRegex = []
        moduleMocks.getModuleRegexScripts.mockReturnValueOnce([editprocess('@@inject')] as never[])
        expect(editProcessHasEffects(makeCharacter([]))).toBe(true)

        mocks.pluginV2.editprocess.add(async (data) => data)
        expect(editProcessHasEffects(makeCharacter([]))).toBe(true)
    })
})

const emptyResultWithAction = [
    makeScript('x', ''),
    makeScript('^$', '@@emo happy'),
]

it.each([false, true])('reports a regex export only when the file is saved (%s)', async saved => {
    vi.mocked(alertNormal).mockClear()
    vi.mocked(downloadFile).mockResolvedValueOnce(saved)
    await exportRegex([])
    expect(vi.mocked(alertNormal).mock.calls).toEqual(saved ? [[language.successExport]] : [])
})

describe('processScriptFull result caching', () => {
    beforeEach(() => {
        setRuntimePerformanceProfile('normal')
        resetScriptCache()
        mocks.state.emotions = {}
        mocks.state.cbsPatternCalls = 0
        mocks.state.replayParser = null
        mocks.state.cbsFirstPattern = 'x'
        mocks.state.cbsFirstError = null
        mocks.state.workerFailure = null
        mocks.state.workerClient = null
        mocks.state.workerCalls = 0
        mocks.state.workerAvailable = false
        mocks.state.workerData = 'worker-output'
        mocks.state.workerErrors = []
        mocks.state.workerInput = null
        mocks.state.nativeFailure = null
        mocks.state.nativeCalls = 0
        mocks.state.nativeData = undefined
        mocks.state.nativeInput = null
        mocks.state.currentChat = null
        mocks.state.session = null
        mocks.state.selectedCharIndex = 0
        mocks.state.onHypaAddText = null
        mocks.database.dynamicAssets = false
        mocks.database.dynamicAssetsEditDisplay = false
        mocks.database.characters = [] as never[]
        scriptingsMocks.runLuaEditTrigger.mockClear()
        for (const callbacks of Object.values(mocks.pluginV2)) callbacks.clear()
    })

    it('renders queued display rows and later generation updates without waiting for a timed-out rule again', async () => {
        vi.useFakeTimers()
        try {
            mocks.state.workerClient = new RegexWorkerClient(() => new StallingWorker())
            mocks.state.workerAvailable = true
            vi.mocked(alertToast).mockClear()
            const char = makeCharacter([
                { ...makeScript('SLOW-display-integration|row', 'bad'), type: 'editdisplay' },
                { ...makeScript('row', 'rendered'), type: 'editdisplay' },
                makeScript('SLOW-output-integration|output', 'bad'), makeScript('output', 'saved'),
            ])
            const rows = Promise.all(Array.from({ length: 30 }, (_, i) => processScriptFull(char, `<row ${i}>`, 'editdisplay', i, {}, { cache: 'bypass' })))
            await vi.advanceTimersByTimeAsync(20_000)
            expect((await rows).map((result) => result.data)).toEqual(Array.from({ length: 30 }, (_, i) => `<rendered ${i}>`))
            expect(alertToast).toHaveBeenCalledExactlyOnceWith(language.regexScriptTimeout)
            expect((await processScriptFull(char, '<row 0>', 'editdisplay', 0, {}, { cache: 'bypass' })).data).toBe('<rendered 0>')
            // An edited row is a later display batch on other text.
            expect((await processScriptFull(char, '<row 0> edited', 'editdisplay', 0, {}, { cache: 'bypass' })).data).toBe('<rendered 0> edited')
            const generation = {}
            const first = processScriptFull(char, '<output>', 'editoutput', 0, {}, { cache: 'bypass', regexGeneration: generation })
            await vi.advanceTimersByTimeAsync(20_000)
            expect((await first).data).toBe('<saved>')
            expect((await processScriptFull(char, '<output> final', 'editoutput', 0, {}, {
                cache: 'bypass', regexGeneration: generation, signal: new AbortController().signal,
            })).data).toBe('<saved> final')
            expect(alertToast).toHaveBeenCalledTimes(2)
            // A stored message of a later generation still waits for the rule.
            let finished = false
            const next = processScriptFull(char, '<output> next', 'editoutput', 0, {}, { cache: 'bypass', regexGeneration: {} })
                .finally(() => { finished = true })
            await vi.advanceTimersByTimeAsync(9_999)
            expect(finished).toBe(false)
            await vi.advanceTimersByTimeAsync(1)
            expect((await next).data).toBe('<saved> next')
        } finally { mocks.state.workerClient = null; vi.useRealTimers() }
    })

    it('preserves dynamic patterns, move actions, and emotion changes through Worker operations', async () => {
        const char = makeCharacter([
            makeScript('x', 'dog', 'g<cbs>'),
            makeScript('dog', '@@move_top moved'),
            makeScript('moved', '@@emo happy'),
        ])
        const expected = await processScriptFull(char, 'x tail', 'editoutput', -1, {}, { cache: 'bypass', regexWorker: false })
        mocks.state.workerAvailable = true
        mocks.state.workerClient = new RegexWorkerClient(() => new InMemoryWorker())
        try {
            expect(await processScriptFull(char, 'x tail', 'editoutput', -1, {}, { cache: 'bypass' })).toEqual(expected)
            expect(expected).toEqual({ data: 'moved\n tail', emoChanged: true })
        } finally { mocks.state.workerClient = null }
    })

    it('shares display skips across changing snapshots only while their generation owns the conversation', async () => {
        vi.useFakeTimers()
        const reservation = reserveGeneration()!
        try {
            mocks.state.currentChat = { id: 'regex-generation-chat', message: [] } as unknown as Chat
            const char = makeCharacter([{ ...makeScript('SLOW-generation-display', 'bad'), type: 'editdisplay' }])
            bindGenerationRegexOwner(reservation, char.chaId, mocks.state.currentChat.id)
            mocks.state.workerClient = new RegexWorkerClient(() => new StallingWorker())
            mocks.state.workerAvailable = true
            const run = (text: string) => processScriptFull(char, text, 'editdisplay', -1, {}, { cache: 'bypass' })
            const first = run('SLOW-generation-display first')
            await vi.advanceTimersByTimeAsync(20_000)
            expect((await first).data).toBe('SLOW-generation-display first')
            expect((await run('SLOW-generation-display second')).data).toBe('SLOW-generation-display second')
            reservation.release()
            const next = run('SLOW-generation-display new generation')
            await vi.advanceTimersByTimeAsync(20_000)
            expect((await next).data).toBe('SLOW-generation-display new generation')
        } finally { reservation.release(); mocks.state.workerClient = null; vi.useRealTimers() }
    })

    it('treats a cached empty string as a hit', async () => {
        const character = makeCharacter(emptyResultWithAction)

        expect(await processScriptFull(character, 'x', 'editoutput')).toEqual({
            data: '',
            emoChanged: true,
        })
        expect(await processScriptFull(character, 'x', 'editoutput')).toEqual({
            data: '',
            emoChanged: false,
        })
    })

    it('bypass neither reads nor writes the completed result cache', async () => {
        const character = makeCharacter(emptyResultWithAction)

        await processScriptFull(character, 'x', 'editoutput')
        expect((await processScriptFull(character, 'x', 'editoutput', -1, {}, { cache: 'bypass' })).emoChanged).toBe(true)

        resetScriptCache()
        expect((await processScriptFull(character, 'x', 'editoutput', -1, {}, { cache: 'bypass' })).emoChanged).toBe(true)
        expect((await processScriptFull(character, 'x', 'editoutput')).emoChanged).toBe(true)
        expect((await processScriptFull(character, 'x', 'editoutput')).emoChanged).toBe(false)
    })

    it('preserves the cache-key CBS parse before bypass execution', async () => {
        const character = makeCharacter([
            makeScript('phase1-cbs-pattern', 'b', 'g<cbs>'),
        ])
        mocks.state.cbsFirstPattern = '['

        const result = await processScriptFull(character, 'x', 'editoutput', -1, {}, { cache: 'bypass' })

        expect(result.data).toBe('b')
        expect(mocks.state.cbsPatternCalls).toBe(2)
    })

    it('preserves cache-key CBS parser errors when bypassing', async () => {
        const character = makeCharacter([
            makeScript('phase1-cbs-pattern', 'b', 'g<cbs>'),
        ])
        const parserError = new Error('cache-key CBS parser failure')
        mocks.state.cbsFirstError = parserError
        const errorLog = vi.spyOn(console, 'error').mockImplementation(() => {})

        await expect(processScriptFull(
            character,
            'x',
            'editoutput',
            -1,
            {},
            { cache: 'bypass' },
        )).rejects.toThrow(parserError)
        errorLog.mockRestore()
    })

    it('still applies the ruleset when the regex Worker is unusable', async () => {
        const character = makeCharacter([makeScript('cat', 'dog')])
        mocks.state.workerFailure = new Error('Worker is not defined')
        const errorLog = vi.spyOn(console, 'error').mockImplementation(() => {})

        const result = await processScriptFull(
            character,
            'a cat here',
            'editoutput',
            -1,
            {},
            { cache: 'bypass', regexWorker: true },
        )

        expect(mocks.state.workerCalls).toBe(1)
        expect(result.data).toBe('a dog here')
        errorLog.mockRestore()
    })

    it('does not fall back to the UI thread when the regex Worker times out', async () => {
        const character = makeCharacter([makeScript('timeout-cat', 'dog')])
        const timeout = new RegexExecutionTimeoutError(1)
        mocks.state.workerFailure = timeout

        await expect(processScriptFull(
            character,
            'a timeout-cat here',
            'editoutput',
            -1,
            {},
            { cache: 'bypass', regexWorker: true },
        )).resolves.toMatchObject({ data: 'a timeout-cat here' })
    })

    it('offloads eligible editoutput plans without a caller flag when a Worker is available', async () => {
        const character = makeCharacter([makeScript('cat', 'dog')])
        mocks.state.workerAvailable = true

        const first = await processScriptFull(character, 'a cat here', 'editoutput')
        const second = await processScriptFull(character, 'a cat here', 'editoutput')

        expect(mocks.state.workerCalls).toBe(1)
        expect(first.data).toBe('worker-output')
        expect(second.data).toBe('worker-output')
    })

    it('publishes a complete eligible native batch before consulting the Worker', async () => {
        const character = makeCharacter([makeScript('cat', 'dog')])
        mocks.state.workerAvailable = true
        mocks.state.nativeData = 'native-output'

        const result = await processScriptFull(
            character,
            'a cat here',
            'editoutput',
            -1,
            {},
            { cache: 'bypass' },
        )

        expect(mocks.state.nativeCalls).toBe(1)
        expect(mocks.state.workerCalls).toBe(0)
        expect(result.data).toBe('native-output')
    })

    it('falls back on the untouched input and preserves ordered Worker errors', async () => {
        const character = makeCharacter([makeScript('cat', 'dog')])
        const firstError = new Error('first JavaScript regex error')
        const secondError = new Error('second JavaScript regex error')
        mocks.state.workerAvailable = true
        mocks.state.nativeFailure = Object.assign(new Error('native transport failed'), {
            partialData: 'must-not-be-published',
        })
        mocks.state.workerData = 'javascript-authority-output'
        mocks.state.workerErrors = [
            { sourceIndex: 7, error: firstError },
            { sourceIndex: 3, error: secondError },
        ]
        const errorLog = vi.spyOn(console, 'error').mockImplementation(() => {})

        const result = await processScriptFull(
            character,
            'a cat here',
            'editoutput',
            -1,
            {},
            { cache: 'bypass' },
        )

        expect(mocks.state.nativeInput).toBe('a cat here')
        expect(mocks.state.workerInput).toBe('a cat here')
        expect(result.data).toBe('javascript-authority-output')
        expect(errorLog.mock.calls.slice(-2)).toEqual([[firstError], [secondError]])
        errorLog.mockRestore()
    })

    it('does not fall back after native cancellation', async () => {
        const character = makeCharacter([makeScript('cat', 'dog')])
        const controller = new AbortController()
        const cancelled = new Error('cancel native regex')
        controller.abort(cancelled)
        mocks.state.workerAvailable = true
        mocks.state.nativeFailure = cancelled

        await expect(processScriptFull(
            character,
            'a cat here',
            'editoutput',
            -1,
            {},
            { cache: 'bypass', signal: controller.signal },
        )).rejects.toBe(cancelled)
        expect(mocks.state.workerCalls).toBe(0)
    })

    it('keeps the UI thread when the caller opts out of the Worker', async () => {
        const character = makeCharacter([makeScript('cat', 'dog')])
        mocks.state.workerAvailable = true

        const result = await processScriptFull(
            character,
            'a cat here',
            'editoutput',
            -1,
            {},
            { cache: 'bypass', regexWorker: false },
        )

        expect(mocks.state.workerCalls).toBe(0)
        expect(mocks.state.nativeCalls).toBe(0)
        expect(result.data).toBe('a dog here')
    })

    it.each(['editinput', 'editoutput', 'editdisplay'] as const)('keeps completed rules when a later parser checkpoint throws in %s', async (mode) => {
        const scripts = [makeScript('a', 'b'), makeScript('b', 'c{{boom}}')].map(script => ({ ...script, type: mode }))
        const character = makeCharacter(scripts)
        const calls: string[] = []
        const parse = (source: string) => {
            calls.push(source)
            if (source.includes('{{boom}}')) throw new RangeError('synthetic parser checkpoint failure')
            return source
        }
        const error = vi.spyOn(console, 'error').mockImplementation(() => {})
        mocks.state.replayParser = parse
        try {
            const expected = executeRegexPlanSync(getRegexExecutionPlan(scripts, mode), 'a', parse)
            expect(expected.data).toBe('b')
            for (const regexWorker of [false, true]) {
                calls.length = 0
                mocks.state.workerClient = new RegexWorkerClient(() => new InMemoryWorker())
                const result = await processScriptFull(character, 'a', mode, -1, {}, { cache: 'bypass', regexWorker })
                expect(result.data).toBe(expected.data)
                expect(calls.filter(source => source.includes('{{boom}}'))).toEqual(['c{{boom}}'])
            }
        } finally { mocks.state.replayParser = null; mocks.state.workerClient = null; error.mockRestore() }
    })

    it('preserves editinput output through the Worker', async () => {
        const character = makeCharacter([{ ...makeScript('cat', 'dog'), type: 'editinput' }])
        mocks.state.workerAvailable = true
        mocks.state.workerClient = new RegexWorkerClient(() => new InMemoryWorker())
        const result = await processScriptFull(character, 'a cat here', 'editinput', -1, {}, { cache: 'bypass' })
        expect(result.data).toBe('a dog here')
    })

    it('replaces sticky-flag matches at position 0 on repeated executions', async () => {
        const character = makeCharacter([
            makeScript('foo', 'X', 'y<no_end_nl>'),
            makeScript('never-matches', '@@emo happy'),
        ])

        const first = await processScriptFull(character, 'foofoo', 'editoutput', -1, {}, { cache: 'bypass' })
        const second = await processScriptFull(character, 'foofoo', 'editoutput', -1, {}, { cache: 'bypass' })

        expect(first.data).toBe('Xfoo')
        expect(second.data).toBe('Xfoo')
    })

    it('keeps no more than 1,000 completed results', async () => {
        const character = makeCharacter([makeScript('^', '@@emo happy')])

        for (let index = 0; index <= 1_000; index++) {
            await processScriptFull(character, `result-${index}`, 'editoutput')
        }

        expect((await processScriptFull(character, 'result-0', 'editoutput')).emoChanged).toBe(true)
        expect((await processScriptFull(character, 'result-1000', 'editoutput')).emoChanged).toBe(false)
    })

    it('clears retained results when switching to the lower low-spec budget', async () => {
        const character = makeCharacter([makeScript('^', '@@emo happy')])

        await processScriptFull(character, 'retained-before-profile-change', 'editoutput')
        expect((await processScriptFull(character, 'retained-before-profile-change', 'editoutput')).emoChanged).toBe(false)

        setRuntimePerformanceProfile('low-spec')

        expect((await processScriptFull(character, 'retained-before-profile-change', 'editoutput')).emoChanged).toBe(true)
    })

    it('does not retain a completed result larger than the byte budget', async () => {
        const character = makeCharacter([makeScript('^', '@@emo happy')])
        const oversized = 'a'.repeat(2_100_000)

        expect((await processScriptFull(character, oversized, 'editoutput')).emoChanged).toBe(true)
        expect((await processScriptFull(character, oversized, 'editoutput')).emoChanged).toBe(true)
    })
})

describe('history-sensitive regex conversation operations', () => {
    beforeEach(() => {
        resetScriptCache()
        mocks.state.currentChat = null
        mocks.state.session = null
        mocks.state.selectedCharIndex = 0
        mocks.state.onHypaAddText = null
        mocks.database.dynamicAssets = false
        mocks.database.dynamicAssetsEditDisplay = false
        mocks.database.characters = [] as never[]
        scriptingsMocks.runLuaEditTrigger.mockClear()
        for (const callbacks of Object.values(mocks.pluginV2)) callbacks.clear()
    })

    it('runs a mutating regex after a plugin saves conversation metadata', async () => {
        const chat = {
            id: 'regex-chat',
            message: [{ role: 'user', data: 'before', chatId: 'message' }],
        } as Chat
        const char = makeCharacter([makeScript('x', '@@inject')])
        char.chaId = 'regex-character'
        char.chats = [chat]
        char.chatPage = 0
        const session = new ActiveConversationSession({
            characterId: char.chaId,
            conversationId: chat.id,
            conversation: chat,
            storeRevision: 21,
        })
        mocks.database.characters = [char] as never
        mocks.state.currentChat = chat
        mocks.state.session = session
        mocks.pluginV2.editoutput.add(async (data) => {
            const next = structuredClone(chat)
            next.scriptstate = { $plugin: 'saved' }
            expect(session.adoptPersistedMetadata(next, 22)).toBe(true)
            return data
        })
        const result = await processScriptFull(
            char,
            'x',
            'editoutput',
            0,
            {},
            { cache: 'bypass', regexWorker: false },
        )
        expect(result.data).toBe('')
        expect(chat.message[0].data).toBe('x')
        expect(chat.scriptstate).toEqual({ $plugin: 'saved' })
        expect(session.activePinReasons).toEqual([])
    })

    it.each([
        ['display Lua variable', { origin: 'display' as const }],
        ['trigger variable', {}],
    ])('runs an editinput regex after a %s commits during an input plugin hook', async (_name, origin) => {
        const chat = {
            id: 'regex-chat',
            message: [{ role: 'user', data: 'before', chatId: 'message' }],
        } as Chat
        const char = makeCharacter([{ ...makeScript('x', '@@inject'), type: 'editinput' }])
        char.chaId = 'regex-character'
        char.chats = [chat]
        char.chatPage = 0
        const session = new ActiveConversationSession({
            characterId: char.chaId,
            conversationId: chat.id,
            conversation: chat,
            storeRevision: 21,
        })
        mocks.database.characters = [char] as never
        mocks.state.currentChat = chat
        mocks.state.session = session
        mocks.pluginV2.editinput.add(async (data) => {
            session.updateChatVariables(new Map([['scratch', 'written']]), origin)
            return data
        })
        const result = await processScriptFull(
            char,
            'x',
            'editinput',
            0,
            {},
            { cache: 'bypass', regexWorker: false },
        )
        expect(result.data).toBe('')
        expect(chat.message[0].data).toBe('x')
        expect(chat.scriptstate).toEqual({ $scratch: 'written' })
        expect(session.activePinReasons).toEqual([])
    })

    // Script parses run without runVar, so the tag is left unexecuted.
    it.each(['editinput', 'editoutput', 'editprocess', 'editdisplay'] as const)(
        'runs a %s setvar regex without copying or committing the conversation',
        async (mode) => {
            const chat = { id: 'regex-chat', message: historyMessages(1000) } as Chat
            const char = makeCharacter([
                { ...makeScript('^input$', '{{setvar::scratch::regex}}'), type: mode },
            ])
            char.chaId = 'regex-character'
            char.chats = [chat]
            char.chatPage = 0
            const session = new ActiveConversationSession({
                characterId: char.chaId,
                conversationId: chat.id,
                conversation: chat,
                storeRevision: 21,
            })
            mocks.database.characters = [char] as never
            mocks.state.currentChat = chat
            mocks.state.session = session
            const clone = vi.spyOn(polyfill, 'safeStructuredClone')
            try {
                const result = await processScriptFull(char, 'input', mode, 950, {}, {
                    cache: 'bypass',
                    regexWorker: false,
                })
                expect(result.data).toBe('written')
                expect(clone.mock.calls.some(([value]) => Array.isArray(value) && value.length === 1000)).toBe(false)
                expect(session.version).toBe(0)
                expect(chat.scriptstate).toBeUndefined()
            } finally {
                clone.mockRestore()
            }
        },
    )

    it('checks the selected owner without visiting the rest of the library', async () => {
        const chat = {
            id: 'regex-chat',
            message: [{ role: 'user', data: 'before', chatId: 'message-0' }],
        } as Chat
        const char = makeCharacter([{ ...makeScript('^input$', '{{getvar::scratch}}'), type: 'editdisplay' }])
        char.chaId = 'regex-character'
        char.chats = [chat]
        char.chatPage = 0
        const session = new ActiveConversationSession({
            characterId: char.chaId,
            conversationId: chat.id,
            conversation: chat,
            storeRevision: 21,
        })
        const others = ['first', 'second'].map((name) => ({ ...makeCharacter([]), chaId: `regex-${name}` }))
        const visited: number[] = []
        mocks.database.characters = new Proxy([...others, char], {
            get(target, property, receiver) {
                if (typeof property === 'string' && /^\d+$/.test(property)) visited.push(Number(property))
                return Reflect.get(target, property, receiver)
            },
        }) as never
        mocks.state.selectedCharIndex = 2
        mocks.state.currentChat = chat
        mocks.state.session = session

        await processScriptFull(char, 'input', 'editdisplay', 0, {}, {
            cache: 'bypass',
            regexWorker: false,
        })

        expect(visited.length).toBeGreaterThan(0)
        expect(new Set(visited)).toEqual(new Set([2]))
    })

    it.each(['fallback', 'worker', 'timeout'] as const)('applies @@inject atomically through the active session (%s)', async (route) => {
        const chat = {
            id: 'regex-chat',
            message: [{ role: 'user', data: 'before', chatId: 'message-0' }],
        } as Chat
        const input = route === 'timeout' ? 'atomic-inject' : 'x'
        const char = makeCharacter([makeScript(input, '@@inject')])
        mocks.state.workerClient = new RegexWorkerClient(() => new class extends InMemoryWorker {
            override postMessage(message: Parameters<InMemoryWorker['postMessage']>[0]): void {
                if (route === 'timeout' && message.type === 'operation' && message.operation.kind === 'replace') return
                super.postMessage(message)
            }
        }())
        char.chaId = 'regex-character'
        char.chats = [chat]
        char.chatPage = 0
        const session = new ActiveConversationSession({
            characterId: char.chaId,
            conversationId: 'regex-chat',
            conversation: chat,
            storeRevision: 21,
        })
        mocks.database.characters = [char] as never
        mocks.state.currentChat = chat
        mocks.state.session = session

        if (route === 'timeout') vi.useFakeTimers()
        try {
            const pending = processScriptFull(char, input, 'editoutput', 0, {}, {
                cache: 'bypass', regexWorker: route !== 'fallback',
            })
            if (route === 'timeout') await vi.advanceTimersByTimeAsync(10_000)
            expect((await pending).data).toBe(route === 'timeout' ? input : '')
            expect(chat.message[0].data).toBe(route === 'timeout' ? 'before' : input)
            expect(session.version).toBe(route === 'timeout' ? 0 : 1)
            expect(session.activePinReasons).toEqual([])
        } finally { mocks.state.workerClient = null; vi.useRealTimers() }
    })

    it('does not clone history for a no-script or pure-regex cache-hit path', async () => {
        const messages = Array.from({ length: 256 }, (_, index) => ({
            role: index % 2 === 0 ? 'user' : 'char',
            data: `message-${index}`,
            chatId: `message-${index}`,
        })) as Chat['message']
        const chat = { id: 'pure-chat', message: messages } as Chat
        const noScriptCharacter = makeCharacter([])
        noScriptCharacter.chaId = 'pure-character'
        noScriptCharacter.chats = [chat]
        noScriptCharacter.chatPage = 0
        const pureRegexCharacter = makeCharacter([makeScript('plain', 'result')])
        pureRegexCharacter.chaId = noScriptCharacter.chaId
        pureRegexCharacter.chats = [chat]
        pureRegexCharacter.chatPage = 0
        const session = new ActiveConversationSession({
            characterId: noScriptCharacter.chaId,
            conversationId: chat.id!,
            conversation: chat,
            storeRevision: 24,
        })
        mocks.database.characters = [noScriptCharacter] as never
        mocks.state.currentChat = chat
        mocks.state.session = session
        const structuredCloneSpy = vi.spyOn(globalThis, 'structuredClone')

        try {
            await processScriptFull(noScriptCharacter, 'plain', 'editoutput', -1, {}, {
                regexWorker: false,
            })
            await processScriptFull(pureRegexCharacter, 'plain', 'editoutput', -1, {}, {
                regexWorker: false,
            })
            structuredCloneSpy.mockClear()

            const cached = await processScriptFull(
                pureRegexCharacter,
                'plain',
                'editoutput',
                -1,
                {},
                { regexWorker: false },
            )

            expect(cached.data).toBe('result')
            expect(structuredCloneSpy).not.toHaveBeenCalled()
            expect(session.version).toBe(0)
            expect(session.activePinReasons).toEqual([])
        } finally {
            structuredCloneSpy.mockRestore()
        }
    })

    it.each(['rollp', 'rollpick'])(
        'guards the read-only history-sensitive %s CBS helper without cloning history',
        async (helper) => {
            const chat = {
                id: `history-${helper}-chat`,
                message: [{ role: 'user', data: 'before', chatId: 'message-0' }],
            } as Chat
            const char = makeCharacter([])
            char.chaId = `history-${helper}-character`
            char.chats = [chat]
            char.chatPage = 0
            const session = new ActiveConversationSession({
                characterId: char.chaId,
                conversationId: chat.id!,
                conversation: chat,
                storeRevision: 27,
            })
            mocks.database.characters = [char] as never
            mocks.state.currentChat = chat
            mocks.state.session = session
            const acquirePin = vi.spyOn(session, 'acquirePin')
            const structuredCloneSpy = vi.spyOn(globalThis, 'structuredClone')

            try {
                await processScriptFull(
                    char,
                    `{{${helper}::6}}`,
                    'editoutput',
                    -1,
                    {},
                    { cache: 'bypass', regexWorker: false },
                )

                expect(structuredCloneSpy).not.toHaveBeenCalled()
                expect(acquirePin).toHaveBeenCalledWith('compatibility')
                expect(session.activePinReasons).toEqual([])
            } finally {
                structuredCloneSpy.mockRestore()
            }
        },
    )

    it('does not treat CBS-looking text in a static regex pattern as history-sensitive', async () => {
        const chat = {
            id: 'static-cbs-pattern-chat',
            message: [{ role: 'user', data: 'before', chatId: 'message-0' }],
        } as Chat
        const char = makeCharacter([makeScript('{{history}}', 'replacement')])
        char.chaId = 'static-cbs-pattern-character'
        char.chats = [chat]
        char.chatPage = 0
        const session = new ActiveConversationSession({
            characterId: char.chaId,
            conversationId: chat.id!,
            conversation: chat,
            storeRevision: 28,
        })
        mocks.database.characters = [char] as never
        mocks.state.currentChat = chat
        mocks.state.session = session
        const structuredCloneSpy = vi.spyOn(globalThis, 'structuredClone')

        try {
            await processScriptFull(char, 'plain', 'editoutput', -1, {}, {
                cache: 'bypass',
                regexWorker: false,
            })

            expect(structuredCloneSpy).not.toHaveBeenCalled()
            expect(session.version).toBe(0)
            expect(session.activePinReasons).toEqual([])
        } finally {
            structuredCloneSpy.mockRestore()
        }
    })

    it('classifies CBS helpers in dynamic regex patterns', async () => {
        const chat = {
            id: 'dynamic-cbs-pattern-chat',
            message: [{ role: 'user', data: 'before', chatId: 'message-0' }],
        } as Chat
        const char = makeCharacter([
            makeScript('{{history}}', 'replacement', 'g<cbs>'),
        ])
        char.chaId = 'dynamic-cbs-pattern-character'
        char.chats = [chat]
        char.chatPage = 0
        const session = new ActiveConversationSession({
            characterId: char.chaId,
            conversationId: chat.id!,
            conversation: chat,
            storeRevision: 29,
        })
        mocks.database.characters = [char] as never
        mocks.state.currentChat = chat
        mocks.state.session = session
        const structuredCloneSpy = vi.spyOn(globalThis, 'structuredClone')

        try {
            await processScriptFull(char, 'plain', 'editoutput', -1, {}, {
                cache: 'bypass',
                regexWorker: false,
            })

            expect(structuredCloneSpy).not.toHaveBeenCalled()
            expect(session.activePinReasons).toEqual([])
        } finally {
            structuredCloneSpy.mockRestore()
        }
    })

    it('pins an unsupported plugin callback to the explicit full-array compatibility path', async () => {
        const chat = {
            id: 'plugin-chat',
            message: [{ role: 'user', data: 'before', chatId: 'message-0' }],
        } as Chat
        const char = makeCharacter([makeScript('input-plugin', '@@inject')])
        char.chaId = 'plugin-character'
        char.chats = [chat]
        char.chatPage = 0
        const session = new ActiveConversationSession({
            characterId: char.chaId,
            conversationId: 'plugin-chat',
            conversation: chat,
            storeRevision: 22,
        })
        mocks.database.characters = [char] as never
        mocks.state.currentChat = chat
        mocks.state.session = session
        let observedCompatibilityPins = 0
        mocks.pluginV2.editoutput.add(async (data) => {
            observedCompatibilityPins = session.pinCount('compatibility')
            return `${data}-plugin`
        })

        const result = await processScriptFull(char, 'input', 'editoutput', 0, {}, {
            cache: 'bypass',
            regexWorker: false,
        })

        expect(result.data).toBe('')
        expect(observedCompatibilityPins).toBe(1)
        expect(session.activePinReasons).toEqual([])
        expect(chat.message[0].data).toBe('input-plugin')
        expect(session.version).toBe(1)
    })

    it('logs no error for a display pass that is cancelled because its chat changed', async () => {
        const chat = {
            id: 'cancelled-display-chat',
            message: [{ role: 'user', data: 'original', chatId: 'message-0' }],
        } as Chat
        const char = makeCharacter([{ ...makeScript('input', '{{lastmessage}}'), type: 'editdisplay' }])
        char.chaId = 'cancelled-display-character'
        char.chats = [chat]
        char.chatPage = 0
        char.additionalAssets = [['asset', 'source', '']]
        const session = new ActiveConversationSession({
            characterId: char.chaId,
            conversationId: chat.id!,
            conversation: chat,
            storeRevision: 33,
        })
        const controller = new AbortController()
        mocks.database.dynamicAssets = true
        mocks.database.dynamicAssetsEditDisplay = true
        mocks.database.characters = [char] as never
        mocks.state.currentChat = chat
        mocks.state.session = session
        mocks.state.onHypaAddText = () => {
            session.append({ role: 'char', data: 'added', chatId: 'message-1' })
            controller.abort()
        }
        const logged = vi.spyOn(console, 'error')

        try {
            await expect(processScriptFull(char, 'input', 'editdisplay', 0, {}, {
                cache: 'bypass',
                regexWorker: false,
                signal: controller.signal,
            })).rejects.toMatchObject({ name: 'AbortError' })

            expect(logged).not.toHaveBeenCalled()
            expect(session.activePinReasons).toEqual([])
        } finally {
            logged.mockRestore()
        }
    })

    it('stops plugin and history processing when cancellation occurs in a plugin callback', async () => {
        const chat = {
            id: 'cancelled-plugin-chat',
            message: [{ role: 'user', data: 'original', chatId: 'message-0' }],
        } as Chat
        const char = makeCharacter([makeScript('input-plugin', '@@inject')])
        char.chaId = 'cancelled-plugin-character'
        char.chats = [chat]
        char.chatPage = 0
        const session = new ActiveConversationSession({
            characterId: char.chaId,
            conversationId: chat.id!,
            conversation: chat,
            storeRevision: 32,
        })
        const controller = new AbortController()
        let secondPluginCalls = 0
        mocks.database.characters = [char] as never
        mocks.state.currentChat = chat
        mocks.state.session = session
        mocks.pluginV2.editoutput.add(async (data) => {
            controller.abort()
            return `${data}-plugin`
        })
        mocks.pluginV2.editoutput.add(async (data) => {
            secondPluginCalls++
            return data
        })

        await expect(
            processScriptFull(
                char,
                'input',
                'editoutput',
                0,
                {},
                {
                    cache: 'bypass',
                    regexWorker: false,
                    signal: controller.signal,
                },
            ),
        ).rejects.toThrow(/abort/i)

        expect(secondPluginCalls).toBe(0)
        expect(chat.message[0].data).toBe('original')
        expect(session.version).toBe(0)
        expect(session.activePinReasons).toEqual([])
    })

    it('does not invoke Lua or plugins for a pre-aborted call', async () => {
        const character = makeCharacter([])
        const plugin = vi.fn(async (data: string) => data)
        const controller = new AbortController()
        mocks.pluginV2.editoutput.add(plugin)
        controller.abort()

        await expect(
            processScriptFull(
                character,
                'input',
                'editoutput',
                -1,
                {},
                {
                    cache: 'bypass',
                    regexWorker: false,
                    signal: controller.signal,
                },
            ),
        ).rejects.toThrow(/abort/i)

        expect(scriptingsMocks.runLuaEditTrigger).not.toHaveBeenCalled()
        expect(plugin).not.toHaveBeenCalled()
    })

    it('keeps a mutating Plugin v2 prompt scope off the transaction path', async () => {
        const chat = {
            id: 'prompt-plugin-chat',
            message: [{ role: 'user', data: 'before', chatId: 'message-0' }],
        } as Chat
        const char = makeCharacter([makeScript('input-plugin', '@@inject')])
        char.chaId = 'prompt-plugin-character'
        char.chats = [chat]
        char.chatPage = 0
        const session = new ActiveConversationSession({
            characterId: char.chaId,
            conversationId: chat.id!,
            conversation: chat,
            storeRevision: 30,
        })
        const acquirePin = vi.spyOn(session, 'acquirePin')
        mocks.database.characters = [char] as never
        mocks.state.currentChat = chat
        mocks.state.session = session
        mocks.pluginV2.editoutput.add(async (data) => `${data}-plugin`)
        const scope = createPromptScriptOperationScope(char, {
            pluginCompatibility: true,
        })

        try {
            const result = await processScriptFull(char, 'input', 'editoutput', 0, {}, {
                cache: 'bypass',
                regexWorker: false,
                promptOperationScope: scope,
            })
            scope.finish()

            expect(result.data).toBe('')
            expect(chat.message[0].data).toBe('input-plugin')
            expect(session.version).toBe(0)
            expect(acquirePin.mock.calls.filter(([reason]) => reason === 'compatibility'))
                .toHaveLength(1)
            expect(acquirePin.mock.calls.filter(([reason]) => reason === 'transaction'))
                .toHaveLength(0)
            expect(session.activePinReasons).toEqual([])
        } finally {
            scope.release()
        }
    })

    it('refuses to capture a prompt scope for a character that is no longer selected', () => {
        const originalChat = {
            id: 'prompt-original-chat',
            message: [{ role: 'user', data: 'original', chatId: 'original-message' }],
        } as Chat
        const replacementChat = {
            id: 'prompt-replacement-chat',
            message: [{ role: 'user', data: 'replacement', chatId: 'replacement-message' }],
        } as Chat
        const originalCharacter = makeCharacter([])
        originalCharacter.chaId = 'prompt-original-character'
        originalCharacter.chats = [originalChat]
        originalCharacter.chatPage = 0
        const replacementCharacter = makeCharacter([])
        replacementCharacter.chaId = 'prompt-replacement-character'
        replacementCharacter.chats = [replacementChat]
        replacementCharacter.chatPage = 0
        const replacementSession = new ActiveConversationSession({
            characterId: replacementCharacter.chaId,
            conversationId: replacementChat.id!,
            conversation: replacementChat,
            storeRevision: 31,
        })
        mocks.database.characters = [originalCharacter, replacementCharacter] as never
        mocks.state.selectedCharIndex = 1
        mocks.state.currentChat = replacementChat
        mocks.state.session = replacementSession

        expect(() => createPromptScriptOperationScope(originalCharacter)).toThrow(
            /inactive|ownership/i,
        )
        expect(replacementSession.activePinReasons).toEqual([])
    })

    it('does not retarget a post-plugin history action after navigation', async () => {
        const originalChat = {
            id: 'plugin-original-chat',
            message: [{ role: 'user', data: 'original', chatId: 'original-message' }],
        } as Chat
        const replacementChat = {
            id: 'plugin-replacement-chat',
            message: [{ role: 'user', data: 'replacement', chatId: 'replacement-message' }],
        } as Chat
        const originalCharacter = makeCharacter([makeScript('input-plugin', '@@inject')])
        originalCharacter.chaId = 'plugin-original-character'
        originalCharacter.chats = [originalChat]
        originalCharacter.chatPage = 0
        const replacementCharacter = makeCharacter([])
        replacementCharacter.chaId = 'plugin-replacement-character'
        replacementCharacter.chats = [replacementChat]
        replacementCharacter.chatPage = 0
        const originalSession = new ActiveConversationSession({
            characterId: originalCharacter.chaId,
            conversationId: originalChat.id!,
            conversation: originalChat,
            storeRevision: 25,
        })
        const replacementSession = new ActiveConversationSession({
            characterId: replacementCharacter.chaId,
            conversationId: replacementChat.id!,
            conversation: replacementChat,
            storeRevision: 26,
        })
        let releasePlugin: (() => void) | null = null
        mocks.pluginV2.editoutput.add(async (data) => {
            await new Promise<void>((resolve) => {
                releasePlugin = resolve
            })
            return `${data}-plugin`
        })
        mocks.database.characters = [originalCharacter, replacementCharacter] as never
        mocks.state.currentChat = originalChat
        mocks.state.session = originalSession

        const pending = processScriptFull(
            originalCharacter,
            'input',
            'editoutput',
            0,
            {},
            { cache: 'bypass', regexWorker: false },
        )
        await vi.waitFor(() => expect(releasePlugin).not.toBeNull())
        mocks.state.selectedCharIndex = 1
        mocks.state.currentChat = replacementChat
        mocks.state.session = replacementSession
        releasePlugin!()

        await expect(pending).rejects.toThrow(/inactive|ownership/i)
        expect(originalChat.message[0].data).toBe('original')
        expect(replacementChat.message[0].data).toBe('replacement')
        expect(originalSession.activePinReasons).toEqual([])
        expect(replacementSession.activePinReasons).toEqual([])
    })

    it('commits an eager inject mutation before a later processing error', async () => {
        const chat = {
            id: 'regex-partial-chat',
            message: [{ role: 'user', data: 'before', chatId: 'message-0' }],
        } as Chat
        const char = makeCharacter([makeScript('x', '@@inject')])
        char.chaId = 'regex-partial-character'
        char.chats = [chat]
        char.chatPage = 0
        char.additionalAssets = [['asset', 'source', '']]
        const session = new ActiveConversationSession({
            characterId: char.chaId,
            conversationId: chat.id!,
            conversation: chat,
            storeRevision: 23,
        })
        mocks.database.dynamicAssets = true
        mocks.database.characters = [char] as never
        mocks.state.currentChat = chat
        mocks.state.session = session

        await expect(processScriptFull(char, 'x', 'editoutput', 0, {}, {
            cache: 'bypass',
            regexWorker: false,
        })).rejects.toThrow(/addText/)

        expect(chat.message[0].data).toBe('x')
        expect(session.version).toBe(1)
        expect(session.activePinReasons).toEqual([])
    })

    it('discards a staged inject mutation when later processing is cancelled', async () => {
        const chat = {
            id: 'regex-cancelled-chat',
            message: [{ role: 'user', data: 'before', chatId: 'message-0' }],
        } as Chat
        const char = makeCharacter([makeScript('x', '@@inject')])
        char.chaId = 'regex-cancelled-character'
        char.chats = [chat]
        char.chatPage = 0
        char.additionalAssets = [['asset', 'source', '']]
        const session = new ActiveConversationSession({
            characterId: char.chaId,
            conversationId: chat.id!,
            conversation: chat,
            storeRevision: 33,
        })
        const controller = new AbortController()
        mocks.database.dynamicAssets = true
        mocks.database.characters = [char] as never
        mocks.state.currentChat = chat
        mocks.state.session = session
        mocks.state.onHypaAddText = () => controller.abort()

        await expect(
            processScriptFull(
                char,
                'x',
                'editoutput',
                0,
                {},
                {
                    cache: 'bypass',
                    regexWorker: false,
                    signal: controller.signal,
                },
            ),
        ).rejects.toThrow(/addText/)

        expect(chat.message[0].data).toBe('before')
        expect(session.version).toBe(0)
        expect(session.activePinReasons).toEqual([])
    })

    it('propagates the original processing error when the error-path commit is stale', async () => {
        const chat = {
            id: 'regex-masking-chat',
            message: [{ role: 'user', data: 'before', chatId: 'message-0' }],
        } as Chat
        const char = makeCharacter([makeScript('x', '@@inject')])
        char.chaId = 'regex-masking-character'
        char.chats = [chat]
        char.chatPage = 0
        char.additionalAssets = [['asset', 'source', '']]
        const session = new ActiveConversationSession({
            characterId: char.chaId,
            conversationId: chat.id!,
            conversation: chat,
            storeRevision: 24,
        })
        mocks.database.dynamicAssets = true
        mocks.database.characters = [char] as never
        mocks.state.currentChat = chat
        mocks.state.session = session
        mocks.state.onHypaAddText = () => {
            session.append({ role: 'user', data: 'concurrent', chatId: 'message-1' })
        }
        const errorLog = vi.spyOn(console, 'error').mockImplementation(() => {})

        await expect(processScriptFull(char, 'x', 'editoutput', 0, {}, {
            cache: 'bypass',
            regexWorker: false,
        })).rejects.toThrow(/addText/)

        expect(errorLog.mock.calls.flat().some(
            (logged) => logged instanceof ConversationSessionStaleError,
        )).toBe(true)
        expect(session.activePinReasons).toEqual([])
        errorLog.mockRestore()
    })
})


describe('live display script ordering', () => {
    function fixture(twoRows = false, nextText = 'next') {
        resetScriptCache()
        mocks.state.onHypaAddText = null
        for (const callbacks of Object.values(mocks.pluginV2)) callbacks.clear()
        const chat = {
            id: 'display-order',
            fmIndex: -1,
            message: [{ role: 'char', data: twoRows ? 'first' : 'x', chatId: 'row', time: 1700000000000 }],
        } as Chat
        if (twoRows) chat.message.push({ role: 'char', data: nextText, chatId: 'next' })
        const char = makeCharacter([
            { ...makeScript('x', '{{getvar::scratch}}'), type: 'editdisplay' },
        ])
        char.chats = [chat]
        char.chatPage = 0
        const session = new ActiveConversationSession({
            characterId: char.chaId,
            conversationId: chat.id!,
            conversation: chat,
            storeRevision: 1,
        })
        mocks.database.characters = [char] as never
        mocks.state.currentChat = chat
        mocks.state.session = session
        mocks.state.selectedCharIndex = 0
        mocks.database.dynamicAssets = false
        mocks.database.dynamicAssetsEditDisplay = false
        vi.mocked(getCurrentCharacter).mockReturnValue(char)
        scriptingsMocks.runLuaEditTrigger.mockImplementation(
            async (_char, _mode, value) => {
                session.applyOperation({
                    expectedVersion: session.version,
                    expectedMetadata: cloneConversationMetadata(chat),
                    metadata: {
                        ...cloneConversationMetadata(chat),
                        scriptstate: { $scratch: value },
                    },
                    origin: 'display',
                })
                return value
            },
        )
        let release!: () => void
        const gate = new Promise<void>((resolve) => {
            release = resolve
        })
        const plugin = vi.fn(async (value: string) => {
            if (value === 'first') await gate
            return value
        })
        mocks.pluginV2.editdisplay.add(plugin)
        const run = (value: string, signal?: AbortSignal) =>
            processScriptFull(
                char,
                value,
                'editdisplay',
                0,
                {},
                { cache: 'bypass', regexWorker: false, signal },
            )
        const cleanup = () => {
            release()
            scriptingsMocks.runLuaEditTrigger.mockImplementation(
                async (_char, _mode, value) => value,
            )
            mocks.pluginV2.editdisplay.clear()
        }
        return { chat, char, session, run, plugin, release, cleanup }
    }

    const openRow = (characterId: string, conversationId: string) => openDisplayHistory({
        captureSelectedConversationAuthority: () => null, getActiveConversationSession: () => mocks.state.session as never,
        peekDisplayRecordRevision: () => mocks.state.session?.storeRevision ?? 1, flushPendingDataLocallyForCheckpoint: async () => true,
    }, characterId, conversationId)

    function renderRow(f: ReturnType<typeof fixture>, index: number, reads: DisplayReadRecord, onScripts?: () => void) {
        const row = f.chat.message[index]
        const context = nativeDisplayContext(f.char, index, {}, { chatRole: 'char' }, f.char, () => 'preset', openRow)
        expect(context).toMatchObject({ conversationId: f.chat.id, chatId: row.chatId, index })
        return renderContext(f, context!, row.data, reads, onScripts)
    }

    /** Shows `text` as the reply that streams into the last message, or after it. */
    function renderReply(f: ReturnType<typeof fixture>, text: string, continues: boolean, signal?: AbortSignal) {
        const transient = { role: 'char' as const, data: text, chatId: continues ? f.chat.message.at(-1)!.chatId : 'reply' }
        return renderContext(f, {
            characterId: f.char.chaId, conversationId: f.chat.id!, index: f.chat.message.length - Number(continues),
            message: transient, chatId: transient.chatId, transient,
            live: { ticket: { epoch: '1', sequence: '1' }, sequence: '1', ...(continues && { replaceTail: true }) },
            history: openRow(f.char.chaId, f.chat.id!),
        }, text, new DisplayReadRecord(), undefined, signal)
    }

    function renderContext(
        f: ReturnType<typeof fixture>, context: NativeDisplayContext, text: string, reads: DisplayReadRecord, onScripts?: () => void, signal?: AbortSignal,
    ) {
        const { index } = context
        return renderDisplayNatively({
            context, text, mode: 'normal', hideAllImages: false, imageReservation: false, thoughtMode: 'off',
            character: { chaId: f.char.chaId, chatId: index, assetWidth: null, characterImage: null, userImage: null, sourcesThrow: false },
            labels: { cot: '', toolCalled: '', error: '' },
            quotes: { customQuotes: false, customQuotesData: null, unformatQuotes: false, blockquoteStyling: false },
        }, {
            registry: new DeferredInlayMarkerRegistry(),
            signal,
            assetMaxDifference: -1,
            pluginModel: {
                id: 'pluginmodel:::synthetic', name: 'Synthetic', internalID: 'row-model', provider: LLMProvider.AsIs,
                format: LLMFormat.Plugin, tokenizer: LLMTokenizer.Unknown, flags: [], parameters: [], endpoint: 'https://example.invalid',
            },
            lookup: () => null, url: async path => path, inlays: async () => new Map(),
            scripts: async (text, nativeDisplay) => {
                const result = processScriptFull(f.char, text, 'editdisplay', index, {}, {
                    nativeDisplay, variableReads: reads, signal,
                    ...(context.transient && { captureContext: { transientReply: true, moduleAssets: [], parserContext: {} } as never }),
                })
                onScripts?.()
                return (await result).data
            },
        })
    }

    /** What the page answered to the app core's requests. */
    const replies = () => vi.mocked(invoke).mock.calls.filter(([command]) => command === 'render_display_resume')
        .map(([, args]) => (args as { reply: Record<string, unknown> }).reply)
    const scriptStep = (session: number, value: unknown) => ({ session, step: { kind: 'scriptStep', value } })
    const finished = (text: string, result: object = {}) => ({ kind: 'done', text, edits: [], emotions: [], reads: [], untracked: false, ...result })

    /** The app core: hands each row's text to the scripts, which `scripts` runs, and shows their result. */
    function serveDisplay(scripts: (reply: Record<string, unknown>, session: number) => unknown) {
        let sessions = 0
        vi.mocked(invoke).mockImplementation(async (command, args) => {
            if (command === 'render_display_epoch') return 17
            if (command === 'render_display_start') {
                return { session: ++sessions, step: { kind: 'scripts', text: (args as { request: { text?: string } }).request.text ?? 'delivered' } }
            }
            if (command !== 'render_display_resume') return null
            const { session, reply } = args as { session: number, reply: Record<string, unknown> }
            if (reply.kind !== 'scripts') return await scripts(reply, session)
            return { session: null, step: { kind: 'done', html: reply.text, registrations: [], trim: true, styleHistory: false } }
        })
    }

    it.each(['completed', 'lost'] as const)('applies live edits once across a %s native display session', async outcome => {
        const f = fixture()
        const reads = new DisplayReadRecord()
        const observed: string[] = []
        const events: (boolean | undefined)[] = []
        f.session.subscribe(event => { if (event) events.push(event.displayVariableUpdate) })
        mocks.pluginV2.editdisplay.clear()
        mocks.pluginV2.editdisplay.add(async text => {
            observed.push(text, String(f.chat.scriptstate?.$scratch), ...f.session.activePinReasons)
            return text + '!'
        })
        serveDisplay((reply, session) => reply.kind === 'runScripts'
            ? scriptStep(session, { kind: 'plugin', text: 'triggered', variables: [{ name: 'scratch', value: 'listener' }] })
            : outcome === 'lost' ? { declined: 'display-session' } : scriptStep(session, finished('rendered', {
                edits: [{ index: 0, data: 'injected' }], emotions: [['happy', 'happy.png']], reads: ['mood'],
                variables: [{ name: 'scratch', value: 'listener' }, { name: 'later', value: 'trigger' }],
            })))
        try {
            const rendered = await renderRow(f, 0, reads)
            if (outcome === 'lost') {
                expect(rendered).toMatchObject({ kind: 'declined', reason: 'display-session', scripted: { data: 'x' } })
                expect(f.chat.message[0].data).toBe('x')
                expect(f.chat.scriptstate).toEqual({ $scratch: 'listener' })
            } else {
                expect(rendered).toMatchObject({ kind: 'done', html: 'rendered' })
                expect(f.chat.message[0].data).toBe('injected')
                expect(mocks.state.emotions[f.char.chaId].at(-1)).toEqual(['happy', 'happy.png', expect.any(Number)])
                expect(reads.keys.has('mood')).toBe(true)
                expect(f.chat.scriptstate).toEqual({ $scratch: 'listener', $later: 'trigger' })
                // Each variable write is a display write, which neither ends a send nor renders the rows again.
                expect(events.slice(0, 2)).toEqual([true, true])
                expect(events).toHaveLength(3)
            }
            const [run, answer] = replies()
            expect(run).toMatchObject({ kind: 'runScripts', live: true, scripts: { pluginEditDisplay: 1 }, history: { revision: 1, edits: [] } })
            expect(answer).toEqual({ kind: 'scriptReply', value: { kind: 'plugin', text: 'triggered!', variables: [] } })
            const date = new Date(f.chat.message[0].time!)
            expect(run).toMatchObject({ host: {
                messageTime: { timestamp: date.getTime(), date: date.toLocaleDateString(), time: date.toLocaleTimeString() },
                pluginModel: { id: 'pluginmodel:::synthetic', internalID: 'row-model' },
            } })
            expect(run).not.toHaveProperty('host.pluginModel.endpoint')
            const { host } = run as unknown as { host: { timeZone: { transitions: [number, number][] } } }
            expect(host.timeZone.transitions[0][0]).toBeLessThanOrEqual(0)
            const start = vi.mocked(invoke).mock.calls.findLast(([command]) => command === 'render_display_start')?.[1]
            expect(start).toMatchObject({ request: { context: { assetMaxDifference: -1, legacyMediaFindings: true } } })
            expect(observed).toEqual(['triggered', 'listener', 'compatibility'])
            expect(reads.untracked).toBe(true)
            expect(f.session.activePinReasons).toEqual([])
        } finally {
            vi.mocked(invoke).mockReset()
            f.cleanup()
        }
    })

    it('records the picture of a native row once', async () => {
        const f = fixture(true)
        serveDisplay((_reply, session) => scriptStep(session, finished('shown', { emotions: [[2, 4].includes(session) ? ['sad', 'sad.png'] : ['happy', 'happy.png']] })))
        const pictures = () => mocks.state.emotions[f.char.chaId].map(([name]) => name)
        mocks.state.emotions = {}
        try {
            for (const index of [0, 1, 0]) await renderRow(f, index, new DisplayReadRecord())
            expect(pictures()).toEqual(['happy', 'sad'])
            // An earlier answer that is chosen again shows its picture again.
            for (const data of ['another answer', 'first']) {
                f.session.edit(f.session.locate(0), { ...f.chat.message[0], data })
                await renderRow(f, 0, new DisplayReadRecord())
            }
            expect(pictures()).toEqual(['happy', 'sad', 'sad', 'happy'])
            // The last row is new when it comes back after a deletion, and row 0 after a text that matched nothing.
            const shown = ['sad', 'happy', 'sad', null, 'happy', 'happy']
            serveDisplay((_reply, session) => scriptStep(session, finished('shown', { emotions: shown[session - 1] ? [[shown[session - 1], 'image.png']] : [] })))
            f.char.emotionImages = [['happy', 'happy.png'], ['sad', 'sad.png']]
            mocks.state.emotions = {}
            const last = { ...f.chat.message[1] }
            await renderRow(f, 1, new DisplayReadRecord())
            f.session.replaceRange(f.session.positionAt(1), 1, [])
            await renderRow(f, 0, new DisplayReadRecord())
            f.session.append(last)
            await renderRow(f, 1, new DisplayReadRecord())
            for (const data of ['plain answer', 'first']) {
                f.session.edit(f.session.locate(0), { ...f.chat.message[0], data })
                await renderRow(f, 0, new DisplayReadRecord())
            }
            expect(pictures()).toEqual(['sad', 'happy', 'sad', 'happy'])
            // The parts of a translated row are drawn together each time.
            mocks.state.emotions = {}
            const nativeDisplay = Object.assign(
                async () => ({ ...finished('shown', { emotions: [['happy', 'happy.png']] }), text: 'shown' }),
                { characterId: f.char.chaId, conversationId: f.chat.id!, index: 0, history: { pass: 'detached', capture: () => null } },
            ) as unknown as NativeDisplayRunner
            for (const part of ['one', 'two', 'one', 'two']) {
                await processScriptFull(f.char, part, 'editdisplay', 0, {}, { nativeDisplay, rowPart: true })
            }
            expect(pictures()).toEqual(['happy', 'happy'])
            // The settings clear the pictures, and the rows are drawn again after them.
            mocks.state.emotions = {}
            await renderRow(f, 0, new DisplayReadRecord())
            expect(pictures()).toEqual(['happy'])
        } finally {
            vi.mocked(invoke).mockReset()
            f.cleanup()
        }
    })

    it.each(['waiting', 'saved while waiting'] as const)(
        'runs a row over the @@inject of an earlier row when it is %s', async phase => {
            const f = fixture(true)
            serveDisplay((reply, session) => {
                if (reply.kind === 'runScripts' && session === 1) return scriptStep(session, { kind: 'plugin', text: 'first' })
                return scriptStep(session, finished('shown', session === 1 ? { edits: [{ index: 0, data: 'itemEdited' }] } : {}))
            })
            try {
                const first = renderRow(f, 0, new DisplayReadRecord())
                await vi.waitFor(() => expect(f.plugin).toHaveBeenCalledOnce())
                const next = renderRow(f, 1, new DisplayReadRecord())
                await vi.waitFor(() => expect(vi.mocked(invoke).mock.calls.filter(([command]) => command === 'render_display_start')).toHaveLength(2))
                if (phase === 'saved while waiting') {
                    const saved = f.session.subscribe(() => {
                        saved()
                        f.session.acknowledgePersisted(f.session.sessionToken, f.session.version, 2)
                    })
                }
                f.release()
                expect((await Promise.all([first, next])).map(({ kind }) => kind)).toEqual(['done', 'done'])
                expect(f.chat.message[0]).toMatchObject({ chatId: 'row', data: 'itemEdited' })
                const [, run] = replies().filter(({ kind }) => kind === 'runScripts')
                expect(run.history).toMatchObject(phase === 'waiting'
                    ? { revision: 1, edits: [{ start: 0, deleteCount: 1, messages: [{ chatId: 'row', data: 'itemEdited' }] }] }
                    : { revision: 2, edits: [] })
            } finally {
                vi.mocked(invoke).mockReset()
                f.cleanup()
            }
        },
    )

    it.each([false, true])('runs the hooks on a streaming reply and keeps only their variables (continued %s)', async (continues) => {
        const f = fixture()
        mocks.pluginV2.editdisplay.clear()
        mocks.pluginV2.editdisplay.add(async text => {
            f.chat.scriptstate = { ...f.chat.scriptstate, $seen: text }
            return text + '!'
        })
        serveDisplay((reply, session) => reply.kind === 'runScripts'
            ? scriptStep(session, { kind: 'plugin', text: 'heard', variables: [{ name: 'scratch', value: 'listener' }] })
            : scriptStep(session, finished('shown', { edits: [{ index: continues ? 0 : 1, data: 'injected' }], variables: [{ name: 'later', value: 'trigger' }] })))
        const rows = structuredClone(f.chat.message)
        try {
            // A continued reply starts with the text of the stored message.
            expect(await renderReply(f, 'x', continues)).toMatchObject({ kind: 'done', html: 'shown' })
            expect(replies().slice(0, 2)).toMatchObject([
                { kind: 'runScripts', live: true, scripts: { pluginEditDisplay: 1 } },
                { kind: 'scriptReply', value: { kind: 'plugin', text: 'heard!', variables: [['seen', 'heard']] } },
            ])
            expect(f.chat.scriptstate).toEqual({ $scratch: 'listener', $seen: 'heard', $later: 'trigger' })
            expect(f.chat.message).toEqual(rows)
        } finally {
            vi.mocked(invoke).mockReset()
            f.cleanup()
        }
    })

    it('displays the stored reply although a hook never answered for the streaming one', async () => {
        const f = fixture()
        const stop = new AbortController()
        serveDisplay((reply, session) => scriptStep(session, reply.kind === 'runScripts' && session === 1 ? { kind: 'plugin', text: 'first' } : finished('shown')))
        try {
            const reply = renderReply(f, 'partial', false, stop.signal)
            await vi.waitFor(() => expect(f.plugin).toHaveBeenCalledOnce())
            const stored = renderRow(f, 0, new DisplayReadRecord())
            stop.abort()
            await expect(reply).rejects.toMatchObject({ name: 'AbortError' })
            expect(await stored).toMatchObject({ kind: 'done', html: 'shown' })
            // The hook still runs, and it may read any message.
            expect(f.session.activePinReasons).toEqual(['compatibility'])
            f.release()
            await vi.waitFor(() => expect(f.session.activePinReasons).toEqual([]))
        } finally {
            vi.mocked(invoke).mockReset()
            f.cleanup()
        }
    })

    it('leaves the scripts of a row that the app core declines undone instead of running them here', async () => {
        const f = fixture()
        f.char.customscript = [{ ...makeScript('x', 'edited'), type: 'editdisplay' }]
        vi.mocked(scriptingsMocks.runLuaEditTrigger).mockClear()
        serveDisplay(() => ({ declined: 'script-regex' }))
        try {
            expect(await renderRow(f, 0, new DisplayReadRecord())).toEqual({ kind: 'declined', reason: 'script-regex', scripted: null })
            expect(scriptingsMocks.runLuaEditTrigger).not.toHaveBeenCalled()
            expect(f.plugin).not.toHaveBeenCalled()
            expect(f.chat.scriptstate).toBeUndefined()
        } finally {
            vi.mocked(invoke).mockReset()
            f.cleanup()
        }
    })

    it('keeps a message that the user edits while its @@inject is prepared', async () => {
        const f = fixture()
        serveDisplay((reply, session) => reply.kind === 'runScripts' ? scriptStep(session, { kind: 'plugin', text: 'first' })
            : scriptStep(session, finished('shown', { edits: [{ index: 0, data: 'injected' }] })))
        try {
            const rendered = renderRow(f, 0, new DisplayReadRecord())
            await vi.waitFor(() => expect(f.plugin).toHaveBeenCalledOnce())
            f.session.edit(f.session.locate(0), { ...f.chat.message[0], data: 'typed' })
            f.release()
            expect(await rendered).toMatchObject({ kind: 'done' })
            expect(f.chat.message[0].data).toBe('typed')
        } finally {
            vi.mocked(invoke).mockReset()
            f.cleanup()
        }
    })

    it.each([
        ['in the same chat', 'released', 'second'],
        ['after a pass that left the text', 'released', 'x'],
        ['after another writer changed the message', 'released', 'typed'],
        ['in another chat', 'released', 'x'],
        ['with its chat to load anew', 'fenced', 'x'],
    ] as const)('writes the last @@inject text of a row when a native send ends: %s', async (then, outcome, expected) => {
        const f = fixture()
        mocks.pluginV2.editdisplay.clear()
        const guards = [{ characterId: f.char.chaId, conversationId: f.chat.id!, ticket: { epoch: '1', sequence: '1' }, state: 'holding' as const, cancelled: false }]
        let end!: () => void
        const ended = new Promise<typeof outcome>(resolve => { end = () => resolve(outcome) })
        mocks.state.runtime = {
            getNativeGenerationGuards: () => guards, waitForNativeGenerationTarget: () => ended,
        } satisfies Partial<PersistentDataRuntime>
        serveDisplay((_reply, session) => scriptStep(session, finished('shown', { edits: [{ index: 0, data: session === 1 ? 'first' : then.includes('left the text') ? 'x' : 'second' }] })))
        try {
            const edits: unknown[] = []
            await renderRow(f, 0, new DisplayReadRecord())
            await renderRow(f, 0, new DisplayReadRecord())
            f.session.subscribe(event => { if (event && !event.displayVariableUpdate) edits.push(f.chat.message[0].data) })
            expect(f.chat.message[0].data).toBe('x')
            if (then.includes('another writer')) f.session.edit(f.session.locate(0), { ...f.chat.message[0], data: 'typed' })
            if (then.includes('another chat')) mocks.state.currentChat = { ...f.chat, id: 'other' }
            if (outcome === 'released') guards.length = 0
            end()
            await new Promise(resolve => setTimeout(resolve))
            expect(f.chat.message[0].data).toBe(expected)
            expect(edits).toEqual(expected === 'x' ? [] : [expected])
        } finally {
            mocks.state.runtime = null
            vi.mocked(invoke).mockReset()
            f.cleanup()
        }
    })

    it.each([
        'an open session', 'an open session whose pass fails after the rules', 'a chat without a session',
    ])('stops writing a message once ten displays in a row changed it: %s', async (kind) => {
        const f = fixture()
        const fails = kind.includes('fails')
        if (kind.includes('without')) mocks.state.session = null
        f.char.customscript = [{ ...makeScript('^x\\+*$', '$&+'), type: 'editdisplay' }, { ...makeScript('\\+$', '@@inject'), type: 'editdisplay' }]
        if (fails) {
            Object.assign(mocks.database, { dynamicAssets: true, dynamicAssetsEditDisplay: true })
            f.char.additionalAssets = [['portrait', 'portrait.png', 'png']]
            mocks.state.onHypaAddText = () => { throw new Error('No embedding model') }
        }
        try {
            for (let pass = 0; pass < 12; pass++) {
                const shown = processScriptFull(f.char, f.chat.message[0].data, 'editdisplay', 0, {}, { cache: 'bypass', regexWorker: false })
                if (fails) await expect(shown).rejects.toThrow('No embedding model')
                else await shown
            }
            expect(f.chat.message[0].data).toBe('x++++++++++')
        } finally {
            Object.assign(mocks.database, { dynamicAssets: false, dynamicAssetsEditDisplay: false })
            mocks.state.onHypaAddText = null
            f.cleanup()
        }
    })

    it.each([
        ['stored', 'injected', ['injected']], ['typed', 'injected', []], ['the same', 'x', []],
        ['meanwhile changed', 'injected', []],
    ])('puts an @@inject into a message the page has not loaded, over %s text', async (shown, injected, expected) => {
        const f = fixture()
        const row = { ...f.chat.message[0] }
        const text = shown === 'typed' ? shown : row.data
        // The message is disabled while the page reads it.
        const held: Message = { ...row, disabled: true, ...(shown === 'meanwhile changed' && { data: 'received' }) }
        const written: Message[] = []
        const release = vi.fn()
        f.char.chats = [createMetadataOnlySelectedConversation(f.chat)]
        mocks.state.currentChat = f.char.chats[0]
        mocks.state.session = null
        mocks.state.runtime = {
            captureSelectedConversationTarget: () => ({ characterId: f.char.chaId, conversationId: f.chat.id!, navigationGeneration: 1, storeRevision: 1 }) as never,
            getActiveConversationViewportSource: () => ({ snapshot: () => ({ rowAt: () => ({ message: { ...row, data: text } }) }) }) as never,
            getNativeGenerationGuards: () => [],
            captureWindowedMessageMutation: async () => ({
                chat: { ...f.chat, message: [held] }, bindTarget: () => ({ replace: (next: Message) => { written.push(next) } }), release,
            }) as never,
        } satisfies Partial<PersistentDataRuntime>
        try {
            const history = { revision: 1, totalMessages: 1, edits: [] }
            const pass = { history, read() {} }
            const run = Object.assign(async () => ({
                text: 'shown', edits: [{ index: 0, data: injected }], emotions: [], reads: [], untracked: false,
                variables: [{ name: 'scratch', value: 'listener' }],
            }) satisfies Awaited<ReturnType<NativeDisplayRunner>>, {
                characterId: f.char.chaId, conversationId: f.chat.id!, index: 0, message: row,
                history: { pass: 'ordered' as const, capture: () => pass, settle: async () => pass },
            })
            expect((await processScriptFull(f.char, 'x', 'editdisplay', 0, {}, { nativeDisplay: run })).data).toBe('shown')
            expect(written).toEqual(expected.map((data) => ({ ...held, data })))
            expect(f.char.chats[0].scriptstate).toEqual({ $scratch: 'listener' })
            expect(release).toHaveBeenCalledTimes(shown === 'typed' || injected === 'x' ? 0 : 1)
        } finally {
            mocks.state.runtime = null
            f.cleanup()
        }
    })

    it.each([
        ['a regex script', { regexTimedOut: true }, language.regexScriptTimeout],
        ['its Lua listeners', { skipped: ['lua'] }, language.risuNest.displayScriptsLeftOut],
        ['a macro in its own text', { skipped: ['regex', 'cbs'] }, language.risuNest.displayScriptsLeftOut],
    ])('tells once for a conversation that the display left out %s', async (_, left, notice) => {
        const f = fixture()
        vi.mocked(alertToast).mockClear()
        const pass = { history: { revision: 1, totalMessages: 1, edits: [] }, read() {} }
        const display = (conversationId: string) => processScriptFull(f.char, 'x', 'editdisplay', 0, {}, { nativeDisplay: Object.assign(async () => ({
            text: 'shown', edits: [], emotions: [], reads: [], untracked: false, ...left,
        }) satisfies Awaited<ReturnType<NativeDisplayRunner>>, {
            characterId: f.char.chaId, conversationId, index: 0, message: { ...f.chat.message[0] },
            history: { pass: 'detached' as const, capture: () => pass, settle: async () => pass },
        }) })
        try {
            for (let row = 0; row < 3; row++) expect((await display(f.chat.id!)).data).toBe('shown')
            expect(alertToast).toHaveBeenCalledExactlyOnceWith(notice)
            await display('another')
            expect(alertToast).toHaveBeenCalledTimes(2)
        } finally {
            f.cleanup()
        }
    })

    it.each((['TypeScript', 'native'] as const).flatMap(route =>
        (['stays', 'left'] as const).flatMap(chat => ['an open session', 'a chat without a session', 'a message the page has not loaded'].map(target => [route, chat, target] as const)),
    ))('hides what an @@inject rule matched when its write fails, and writes it with the next display: %s, %s, %s', async (route, then, target) => {
        const f = fixture()
        const row = { ...f.chat.message[0] }
        const written: string[] = []
        let fails = true
        const fail = () => {
            if (then === 'left') mocks.state.currentChat = { ...f.chat, id: 'other' }
            throw new Error('Not written')
        }
        mocks.pluginV2.editdisplay.clear()
        scriptingsMocks.runLuaEditTrigger.mockImplementation(async (_char, _mode, value) => value)
        f.char.customscript = [{ ...makeScript('^x$', 'shown secret'), type: 'editdisplay' }, { ...makeScript(' secret$', '@@inject'), type: 'editdisplay' }]
        const apply = f.session.applyOperation.bind(f.session)
        if (target === 'an open session') vi.spyOn(f.session, 'applyOperation').mockImplementation(request => fails ? fail() : apply(request))
        else mocks.state.session = null
        if (target === 'a chat without a session') mocks.state.runtime = { getNativeGenerationGuards: () => fails ? fail() : [] } satisfies Partial<PersistentDataRuntime>
        if (target === 'a message the page has not loaded') {
            f.char.chats = [createMetadataOnlySelectedConversation(f.chat)]
            mocks.state.currentChat = f.char.chats[0]
            mocks.state.runtime = {
                captureSelectedConversationTarget: () => ({ characterId: f.char.chaId, conversationId: f.chat.id!, navigationGeneration: 1, storeRevision: 1 }) as never,
                getActiveConversationViewportSource: () => ({ snapshot: () => ({ rowAt: () => ({ message: row }) }) }) as never,
                getNativeGenerationGuards: () => [],
                captureWindowedMessageMutation: async () => fails ? fail() : {
                    chat: { ...f.chat, message: [row] }, bindTarget: () => ({ replace: (next: { data: string }) => { written.push(next.data) } }), release() {},
                } as never,
            } satisfies Partial<PersistentDataRuntime>
        }
        const logged = vi.spyOn(console, 'error').mockImplementation(() => {})
        const pass = { history: { revision: 1, totalMessages: 1, edits: [] }, read() {} }
        const nativeDisplay = route === 'TypeScript' ? undefined : Object.assign(async () => ({
            text: 'shown', edits: [{ index: 0, data: 'shown secret' }], emotions: [], reads: [], untracked: false, variables: [],
        }) satisfies Awaited<ReturnType<NativeDisplayRunner>>, {
            characterId: f.char.chaId, conversationId: f.chat.id!, index: 0, message: row,
            history: { pass: 'ordered' as const, capture: () => pass, settle: async () => pass },
        })
        try {
            const display = () => processScriptFull(f.char, 'x', 'editdisplay', 0, {}, { regexWorker: false, nativeDisplay })
            // The rule runner of the page goes on after a rule that throws.
            if (then === 'stays' || (route === 'TypeScript' && target !== 'an open session')) expect((await display()).data).toBe('shown')
            else await expect(display()).rejects.toThrow('inactive')
            expect(f.chat.message[0].data).toBe('x')
            if (then === 'left') return
            expect(logged).toHaveBeenCalledWith(new Error('Not written'))
            fails = false
            expect((await display()).data).toBe('shown')
            expect(target === 'a message the page has not loaded' ? written : [f.chat.message[0].data]).toEqual(['shown secret'])
        } finally {
            logged.mockRestore()
            mocks.state.runtime = null
            f.cleanup()
        }
    })

    it('drops what a row wrote once another conversation is open', async () => {
        const f = fixture()
        serveDisplay((reply, session) => reply.kind === 'runScripts' ? scriptStep(session, { kind: 'plugin', text: 'first' })
            : scriptStep(session, finished('shown', { edits: [{ index: 0, data: 'injected' }], variables: [{ name: 'scratch', value: 'late' }] })))
        try {
            const rendered = renderRow(f, 0, new DisplayReadRecord())
            await vi.waitFor(() => expect(f.plugin).toHaveBeenCalledOnce())
            f.char.chats.push({ id: 'other', message: [], fmIndex: -1 } as unknown as Chat)
            f.char.chatPage = 1
            mocks.state.currentChat = f.char.chats[1]
            mocks.state.session = null
            f.release()
            await expect(rendered).rejects.toThrow()
            expect(f.chat.message[0].data).toBe('x')
            expect(f.chat.scriptstate).toBeUndefined()
            expect(f.char.chats[1]).toEqual({ id: 'other', message: [], fmIndex: -1 })
        } finally {
            vi.mocked(invoke).mockReset()
            f.cleanup()
        }
    })

    it.each([
        ['was disabled', { disabled: true as const }, 'written'], ['got another text', { data: 'received' }, 'dropped'],
        ['belongs to a chat that was left', { data: 'received' }, 'ended'],
    ])('writes an edited message the page has not loaded onto its stored row, which %s meanwhile', async (_change, change, outcome) => {
        const f = fixture()
        const message = { ...f.chat.message[0] }
        const held = { ...message, ...change }
        const written: Message[] = []
        const release = vi.fn()
        const conversation = createMetadataOnlySelectedConversation(f.chat)
        let open = conversation
        const selection = { characterId: f.char.chaId, conversationId: f.chat.id!, navigationGeneration: 1, storeRevision: 1 } as SelectedConversationTarget
        mocks.state.runtime = {
            captureWindowedMessageMutation: async () => {
                if (outcome === 'ended') open = { ...conversation }
                return {
                    chat: { ...f.chat, message: [held] }, release,
                    applyRange: (_index: number, _count: number, [next]: Message[]) => { written.push(next); return true },
                } as never
            },
        } satisfies Partial<PersistentDataRuntime>
        const context: AnchoredChatMessageUiContext = {
            captureCurrent: () => ({ character: f.char, conversation: open }), getCurrentSession: () => null,
            captureSelectedConversationTarget: () => selection, acquirePersistentRevision: vi.fn(), acquireCompleteConversation: vi.fn(),
        }
        try {
            const edited = editScriptMessage(
                { kind: 'persistent', absoluteIndex: 0, character: f.char, conversation, message, session: null, locator: null, selection },
                context,
                'injected',
            )
            if (outcome === 'ended') await expect(edited).rejects.toThrow(ConversationSessionInactiveError)
            else await edited
            expect(written).toEqual(outcome === 'written' ? [{ ...held, data: 'injected' }] : [])
            expect(release).toHaveBeenCalledOnce()
        } finally {
            mocks.state.runtime = null
            f.cleanup()
        }
    })

    it('uses a newly added exact asset instead of the previous dynamic match', async () => {
        const f = fixture()
        try {
            mocks.database.dynamicAssets = true
            mocks.database.dynamicAssetsEditDisplay = true
            f.char.customscript = [{ ...makeScript('x', '{{img::portrait}}'), type: 'editdisplay' }]
            f.char.additionalAssets = [['profile', 'profile.png', 'png']]
            const before = await processScriptFull(f.char, 'x', 'editdisplay', 0, {}, { cache: 'normal' })
            expect(before.data).toBe('{{img::profile}}')

            serveDisplay((_reply, session) => scriptStep(session, finished('{{img::portrait}}', { dynamicAssets: true })))
            expect(await renderRow(f, 0, new DisplayReadRecord())).toMatchObject({ kind: 'done', html: '{{img::profile}}' })
            f.char.additionalAssets.push(['portrait', 'portrait.png', 'png'])
            expect(await renderRow(f, 0, new DisplayReadRecord())).toMatchObject({ kind: 'done', html: '{{img::portrait}}' })
        } finally {
            mocks.database.dynamicAssets = false
            mocks.database.dynamicAssetsEditDisplay = false
            vi.mocked(invoke).mockReset()
            f.cleanup()
        }
    })

    it('finishes plugins and regex before the next row changes Lua variables', async () => {
        const f = fixture()
        try {
            const first = f.run('first')
            await vi.waitFor(() => expect(f.plugin).toHaveBeenCalledOnce())
            const second = f.run('second')
            const results = Promise.allSettled([first, second])
            await new Promise((resolve) => setTimeout(resolve, 0))
            f.release()
            expect(await results).toEqual([
                {
                    status: 'fulfilled',
                    value: { data: 'first', emoChanged: false },
                },
                {
                    status: 'fulfilled',
                    value: { data: 'second', emoChanged: false },
                },
            ])
            expect(f.chat.scriptstate).toEqual({ $scratch: 'second' })
            expect(f.session.activePinReasons).toEqual([])
        } finally {
            f.cleanup()
        }
    })

    it('skips a cancelled waiting row before it runs Lua or plugins', async () => {
        const f = fixture()
        try {
            const first = f.run('first')
            await vi.waitFor(() => expect(f.plugin).toHaveBeenCalledOnce())
            const controller = new AbortController()
            const second = f.run('cancelled', controller.signal)
            const results = Promise.allSettled([first, second])
            controller.abort()
            f.release()
            const completed = await results
            expect(completed[0].status).toBe('fulfilled')
            expect(completed[1]).toMatchObject({
                status: 'rejected',
                reason: { name: 'AbortError' },
            })
            expect(f.chat.scriptstate).toEqual({ $scratch: 'first' })
            expect(f.plugin).toHaveBeenCalledOnce()
            expect(f.session.activePinReasons).toEqual([])
        } finally {
            f.cleanup()
        }
    })
    it('runs waiting work after a chat variable commit from outside the display', async () => {
        const f = fixture()
        try {
            const first = f.run('first')
            await vi.waitFor(() => expect(f.plugin).toHaveBeenCalledOnce())
            const second = f.run('second')
            const results = Promise.allSettled([first, second])
            f.session.updateChatVariables(new Map([['button', 'pressed']]))
            f.release()
            expect(await results).toEqual([
                {
                    status: 'fulfilled',
                    value: { data: 'first', emoChanged: false },
                },
                {
                    status: 'fulfilled',
                    value: { data: 'second', emoChanged: false },
                },
            ])
            expect(f.chat.scriptstate?.$scratch).toBe('second')
            expect(f.session.activePinReasons).toEqual([])
        } finally {
            f.cleanup()
        }
    })

    it('hides what a display @@inject rule matched when its write fails', async () => {
        const f = fixture()
        f.char.customscript = [{ ...makeScript(' secret$', '@@inject'), type: 'editdisplay' }]
        scriptingsMocks.runLuaEditTrigger.mockImplementation(async (_char, _mode, value) => value)
        const write = vi.spyOn(f.session, 'applyOperation').mockImplementation(() => { throw new Error('Not written') })
        const logged = vi.spyOn(console, 'error').mockImplementation(() => {})
        try {
            expect((await f.run('shown secret')).data).toBe('shown')
            expect(write).toHaveBeenCalledOnce()
            expect(logged).toHaveBeenCalledWith(new Error('Not written'))
            expect(f.session.activePinReasons).toEqual([])
        } finally {
            logged.mockRestore()
            f.cleanup()
        }
    })

    it('rejects waiting work after an external edit and releases the queue for a fresh render', async () => {
        const f = fixture()
        try {
            const first = f.run('first')
            await vi.waitFor(() => expect(f.plugin).toHaveBeenCalledOnce())
            const second = f.run('obsolete')
            const results = Promise.allSettled([first, second])
            f.session.edit(f.session.locate(0), {
                ...f.chat.message[0],
                data: 'external edit',
            })
            f.release()
            const completed = await results
            expect(completed).toEqual([
                {
                    status: 'rejected',
                    reason: expect.any(ConversationSessionStaleError),
                },
                {
                    status: 'rejected',
                    reason: expect.any(ConversationSessionStaleError),
                },
            ])
            expect(f.plugin).toHaveBeenCalledOnce()
            expect(f.chat.scriptstate).toEqual({ $scratch: 'first' })
            expect((await f.run('fresh')).data).toBe('fresh')
            expect(f.chat.message[0].data).toBe('external edit')
            expect(f.session.activePinReasons).toEqual([])
        } finally {
            f.cleanup()
        }
    })

    it('does not run waiting work after navigation', async () => {
        const f = fixture()
        try {
            const first = f.run('first')
            await vi.waitFor(() => expect(f.plugin).toHaveBeenCalledOnce())
            const second = f.run('wrong conversation')
            const results = Promise.allSettled([first, second])
            mocks.state.session = null
            mocks.state.currentChat = null
            f.release()
            const completed = await results
            expect(
                completed.every((result) => result.status === 'rejected'),
            ).toBe(true)
            expect(f.plugin).toHaveBeenCalledOnce()
            expect(f.chat.scriptstate).toEqual({ $scratch: 'first' })
            expect(f.session.activePinReasons).toEqual([])
        } finally {
            f.cleanup()
        }
    })

    it('keeps frozen parsing independent from a busy live display pipeline', async () => {
        const f = fixture()
        try {
            const first = f.run('first')
            await vi.waitFor(() => expect(f.plugin).toHaveBeenCalledOnce())
            const isolated = await processScriptFull(
                makeCharacter([]),
                'isolated',
                'editdisplay',
                0,
                {},
                {
                    cache: 'bypass',
                    regexWorker: false,
                    captureContext: {
                        presetRegex: [],
                        moduleRegexScripts: [],
                        moduleAssets: [],
                        dynamicAssets: false,
                        dynamicAssetsEditDisplay: false,
                        parserContext: {
                            database: mocks.database,
                            character: f.char,
                            selectedCharID: 0,
                            modules: [],
                            moduleLorebooks: [],
                            chatVariables: {},
                            globalChatVariables: {},
                        },
                    } as never,
                },
            )
            expect(isolated.data).toBe('isolated')
            expect(f.plugin).toHaveBeenCalledOnce()
            f.release()
            expect((await first).data).toBe('first')
        } finally {
            f.cleanup()
        }
    })})


it('retries a collateral worker reset once on the worker and never synchronously after a second reset', async () => {
    resetScriptCache()
    const character = makeCharacter([makeScript('cat', 'dog')])
    mocks.state.workerAvailable = true
    mocks.state.nativeData = undefined
    mocks.state.nativeFailure = null
    mocks.state.workerFailure = null
    mocks.state.workerCalls = 0
    mocks.state.workerData = 'worker retry result'
    mocks.state.workerFailures = [new RegexWorkerResetError()]
    const result = await processScriptFull(character, 'cat', 'editoutput', -1, {}, { cache: 'bypass' })
    expect(result.data).toBe('worker retry result')
    expect(mocks.state.workerCalls).toBe(2)
    mocks.state.workerFailures = [new RegexWorkerResetError(), new RegexWorkerResetError()]
    await expect(processScriptFull(character, 'cat', 'editoutput', -1, {}, { cache: 'bypass' })).rejects.toBeInstanceOf(RegexWorkerResetError)
    expect(mocks.state.workerCalls).toBe(4)
    const unavailable = new Error('replacement worker unavailable')
    mocks.state.workerFailures = [new RegexWorkerResetError(), unavailable]
    await expect(processScriptFull(character, 'cat', 'editoutput', -1, {}, { cache: 'bypass' })).rejects.toBe(unavailable)
    expect(mocks.state.workerCalls).toBe(6)
})

it('retains an already-started Lua effect but skips regex and plugin stages after Stop', async () => {
    resetScriptCache()
    const controller = new AbortController()
    let release!: () => void
    const deferred = new Promise<void>((resolve) => { release = resolve })
    let started!: () => void
    const entered = new Promise<void>((resolve) => { started = resolve })
    const effect = vi.fn()
    const plugin = vi.fn(async (value: string) => value + ':plugin')
    mocks.pluginV2.editoutput.add(plugin)
    scriptingsMocks.runLuaEditTrigger.mockImplementationOnce(async (_char, _mode, data) => {
        effect()
        started()
        await deferred
        return data
    })
    const pending = processScriptFull(makeCharacter([makeScript('cat', 'dog')]), 'cat', 'editoutput', -1, {}, {
        cache: 'bypass', signal: controller.signal,
    })
    const outcome = pending.catch((error) => error)
    await entered
    controller.abort()
    release()
    expect(await outcome).toMatchObject({ name: 'AbortError' })
    expect(effect).toHaveBeenCalledOnce()
    expect(plugin).not.toHaveBeenCalled()
    mocks.pluginV2.editoutput.delete(plugin)
})

describe('regex history actions over a history window', () => {
    let unregister: (() => void) | null = null

    beforeEach(() => {
        resetScriptCache()
        mocks.state.session = null
        mocks.state.selectedCharIndex = 0
    })

    afterEach(() => {
        unregister?.()
        unregister = null
    })

    function windowedCharacter(scripts: customscript[]) {
        const store = historyMessages(1000)
        const { controller } = createStoreHistoryWindow(store, 900)
        const shell = {
            id: 'conversation-1',
            fmIndex: -1,
            get message(): never {
                throw new Error('metadata-only conversation')
            },
        } as unknown as Chat
        const char = makeCharacter(scripts)
        char.chaId = 'window-character'
        char.chats = [shell]
        char.chatPage = 0
        char.firstMessage = 'mgreeting'
        char.alternateGreetings = []
        mocks.database.characters = [char] as never
        mocks.state.currentChat = shell
        unregister = registerActiveHistoryWindow({
            characterId: char.chaId,
            conversationId: 'conversation-1',
            shell,
            controller,
        })
        return { store, char, controller }
    }

    it('writes @@inject to the message at its absolute index through the window', async () => {
        const { store, char } = windowedCharacter([makeScript('x', '@@inject')])

        const result = await processScriptFull(char, 'x', 'editoutput', 950, {}, {
            cache: 'bypass',
            regexWorker: false,
        })

        expect(result.data).toBe('')
        expect(store[950].data).toBe('x')
        expect(store.slice(0, 900)).toEqual(historyMessages(900))
    })

    it('stops writing a message through the window once ten displays in a row changed it', async () => {
        const { store, char, controller } = windowedCharacter([
            { ...makeScript('^m950\\+*$', '$&+'), type: 'editdisplay' }, { ...makeScript('\\+$', '@@inject'), type: 'editdisplay' },
        ])
        const display = async (times: number) => {
            for (let pass = 0; pass < times; pass++) {
                await processScriptFull(char, store[950].data, 'editdisplay', 950, {}, { cache: 'bypass', regexWorker: false })
            }
        }
        await display(12)
        expect(store[950].data).toBe('m950++++++++++')
        expect(controller.applyRange(50, 1, [{ ...store[950], data: 'm950' }], 'edit')).toBe(true)
        await display(1)
        expect(store[950].data).toBe('m950+')
    })

    it('hides what a display @@inject rule matched when the window refuses the write, and writes it with the next display', async () => {
        const { store, char, controller } = windowedCharacter([{ ...makeScript(' secret$', '@@inject'), type: 'editdisplay' }])
        vi.spyOn(controller, 'applyRange').mockReturnValueOnce(false)
        const logged = vi.spyOn(console, 'error').mockImplementation(() => {})
        try {
            const display = () => processScriptFull(char, 'shown secret', 'editdisplay', 950, {}, { regexWorker: false })
            expect((await display()).data).toBe('shown')
            expect(logged).toHaveBeenCalledOnce()
            expect(store).toEqual(historyMessages(1000))
            expect((await display()).data).toBe('shown')
            expect(store[950].data).toBe('shown secret')
        } finally { logged.mockRestore() }
    })

    it('keeps the text of an @@inject whose message is not in the window yet', async () => {
        const { store, char, controller } = windowedCharacter([makeScript('x', '@@inject')])
        // A reply that did not stream runs its scripts before its message is added.
        const pass = () => processScriptFull(char, 'x y', 'editoutput', 1000, {}, { regexWorker: false })
        expect((await pass()).data).toBe('x y')
        expect(store).toEqual(historyMessages(1000))
        controller.applyRange(100, 0, [{ role: 'char', data: 'x' }], 'append')
        expect((await pass()).data).toBe(' y')
        expect(store[1000].data).toBe('x y')
    })

    it.each(['editinput', 'editoutput'] as const)('keeps %s mutations window-owned when the full conversation is resident', async (mode) => {
        const { store, char, controller: initial } = windowedCharacter([
            { ...makeScript('^input$', '@@inject'), type: mode },
        ])
        const complete = { ...initial.chat, message: structuredClone(store) }
        char.chats[0] = complete
        mocks.state.currentChat = complete
        const session = mocks.state.session = new ActiveConversationSession({
            characterId: char.chaId, conversationId: complete.id!, conversation: complete, storeRevision: 1,
        })
        const controller = createHistoryWindowController({
            captureWindowed: () => null,
            captureSession: () => ({ session, conversation: complete }),
            getCurrentSession: () => mocks.state.session,
            readLiveMetadata: () => complete,
        }, initial.chat, 900)
        unregister?.()
        unregister = registerActiveHistoryWindow({
            characterId: char.chaId, conversationId: complete.id!, shell: null, controller,
        })
        const clone = vi.spyOn(polyfill, 'safeStructuredClone')
        try {
            const result = await processScriptFull(char, 'input', mode, 950, {}, { cache: 'bypass', regexWorker: false })
            expect(result.data).toBe('')
            expect(complete.message[950].data).toBe('input')
            expect(complete.message.slice(0, 950)).toEqual(store.slice(0, 950))
            expect(clone.mock.calls.some(([value]) => Array.isArray(value) && value.length === 1000)).toBe(false)
        } finally {
            clone.mockRestore()
            controller.release()
        }
    })

    it.each([false, true])('reads @@repeat_back inside the window with Worker %s', async (regexWorker) => {
        mocks.state.workerClient = new RegexWorkerClient(() => new InMemoryWorker())
        try {
            const { char } = windowedCharacter([makeScript('m\\w+', '@@repeat_back end')])

            const inside = await processScriptFull(char, 'plain', 'editoutput', 951, {}, {
                cache: 'bypass',
                regexWorker,
            })
            // The previous character message is before the window, so the greeting is used.
            const atStart = await processScriptFull(char, 'plain', 'editoutput', 901, {}, {
                cache: 'bypass',
                regexWorker,
            })

            expect(inside.data).toBe('plainm949')
            expect(atStart.data).toBe('plainmgreeting')
        } finally { mocks.state.workerClient = null }
    })

    it('keeps a window scope across a promotion and writes @@inject through the window', async () => {
        const { store, char, controller } = windowedCharacter([makeScript('x', '@@inject')])
        const scope = createPromptScriptOperationScope(char, {
            historyWindow: { chat: controller.chat, conversationId: 'conversation-1' },
        })
        // The display parser promotes the conversation while the prompt builds.
        const complete = { id: 'conversation-1', message: structuredClone(store) } as Chat
        char.chats[0] = complete
        mocks.state.currentChat = complete

        expect(() => scope.assertOwnerCurrent()).not.toThrow()
        const result = await processScriptFull(char, 'x', 'editoutput', 950, {}, {
            promptOperationScope: scope,
            cache: 'bypass',
            regexWorker: false,
        })

        expect(result.data).toBe('')
        expect(store[950].data).toBe('x')
        expect(complete.message[950].data).toBe('m950')
        char.chats[0] = { id: 'conversation-2', message: [] } as unknown as Chat
        expect(() => scope.assertOwnerCurrent()).toThrow()
        scope.release()
    })

})
