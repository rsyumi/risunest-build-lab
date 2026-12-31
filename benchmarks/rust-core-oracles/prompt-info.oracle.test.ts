import { afterEach, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { setImmediate as immediate } from 'node:timers/promises'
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
// Fresh message and generation IDs come from the random source; a counter keeps the expected file stable.
const ids = vi.hoisted(() => ({ next: 0 }))
vi.mock('uuid', async (original) => {
    const actual = await original<typeof import('uuid')>()
    return { ...actual, v4: () => `00000000-0000-4000-8000-${String(++ids.next).padStart(12, '0')}` }
})
// The alert dialog is the UI boundary where a failed send reports its error text.
const alerts = vi.hoisted(() => ({ errors: [] as string[] }))
vi.mock('../../src/ts/alert', async (original) => {
    const actual = await original<typeof import('../../src/ts/alert')>()
    return { ...actual, alertError: (message: string | Error) => { alerts.errors.push(String(message)) } }
})
// The response stage boundary, observed without changing it: the `promptInfo` sendChat hands to the stored reply.
const boundary = vi.hoisted(() => ({ promptInfo: [] as unknown[] }))
vi.mock('../../src/ts/process/generationResponseApplication', async (original) => {
    type Module = typeof import('../../src/ts/process/generationResponseApplication')
    const actual = await original<Module>()
    const applyGenerationResponse: Module['applyGenerationResponse'] = async (options) => {
        boundary.promptInfo.push(JSON.parse(JSON.stringify(options.promptInfo)) as unknown)
        return actual.applyGenerationResponse(options)
    }
    return { ...actual, applyGenerationResponse } satisfies Module
})

import {
    deriveEffectivePresetMirrors, deriveEffectiveToggleVariables, getDatabase, getEffectivePresetId, normalizeDatabaseDefaults,
    setDatabase, type Database,
} from '../../src/ts/storage/database.svelte'
import { deriveEffectivePersonaMirrors } from '../../src/ts/storage/effectiveIdentityState'
import { selectedCharID } from '../../src/ts/stores.svelte'
import { characterFormatUpdate } from '../../src/ts/characters'
import { getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { getPersistentDataRuntime } from '../../src/ts/storage/persistentDataRuntime.svelte'
import { projectCompleteScalableWorkingSet } from '../../src/ts/storage/workingSetCatalog'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { isGenerationReserved, reserveGeneration } from '../../src/ts/process/generationState'

type RecordValue = Record<string, unknown>
type Case = {
    id: string
    promptInfoInsideChat?: boolean
    presets: RecordValue[]
    root?: RecordValue; character?: RecordValue; conversation?: RecordValue
    switch?: RecordValue
}
type Base = { root: RecordValue; preset: RecordValue; character: RecordValue; conversation: RecordValue; messages: unknown[] }

const set = readOracleCases<Case>('prompt-info', 'send')
const textSet = readOracleCases<Case>('prompt-info', 'text')
const base = JSON.parse(readFileSync(resolve(set.root, 'tests/fixtures/native-generation/ollama-text.json'), 'utf8')) as Base
const tsSources = [
    'src/ts/process/index.svelte.ts', 'src/ts/util.ts', 'src/ts/process/modules.ts', 'src/ts/process/moduleSelection.ts',
    'src/ts/storage/effectiveIdentityState.ts', 'src/ts/storage/database.svelte.ts', 'src/ts/toggleDefinitions.ts',
]
const fallbackModels = { model: [], memory: [], emotion: [], translate: [], otherAx: [] }

// Every knob after the request is off, so the send reaches the stored reply.
function databaseFor(entry: Case): Database {
    return structuredClone({
        ...base.root,
        requestRetrys: 0, useStreaming: false, fallbackWhenBlankResponse: false, fallbackModels,
        removeIncompleteResponse: false, ttsAutoSpeech: false, autoContinueChat: false, autoContinueMinTokens: 0,
        igpPrompt: '', inlayErrorResponse: false, genTime: 1,
        ...entry.root,
        botPresets: entry.presets.map(preset => ({ ...base.preset, useStreaming: false, fallbackModels, fallbackWhenBlankResponse: false, ...preset })),
        characters: [{ ...base.character, ...entry.character, chats: [{ ...base.conversation, ...entry.conversation, message: base.messages }] }],
    }) as unknown as Database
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
    return runtime
}

afterEach(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
})

it('records the promptInfo real sendChat stores for synthetic toggles and template text', async () => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    vi.spyOn(console, 'error').mockImplementation(() => {})
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    let fetchHandler: ((url: string, init?: RequestInit) => Response) | null = null
    vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        if (!fetchHandler) throw new Error(`Unexpected request to ${url}`)
        return fetchHandler(url, init)
    }))

    const results: unknown[] = []
    const textResults: unknown[] = []
    for (const entry of [...set.cases, ...textSet.cases]) {
        const captureText = textSet.cases.includes(entry)
        ids.next = 0
        resetScriptCache()
        const database = normalizeDatabaseDefaults(databaseFor(entry))
        characterFormatUpdate(database.characters[0])
        deriveEffectivePresetMirrors(database)
        deriveEffectivePersonaMirrors(database)
        const runtime = await activate(database, `prompt-info-${entry.id}`)
        const db = getDatabase()
        // Outside Tauri every load turns the setting off, so it is set on the active database as a Tauri load keeps it.
        db.promptInfoInsideChat = entry.promptInfoInsideChat ?? true
        db.promptTextInfoInsideChat = captureText
        // The chat screen derives the selected chat's toggle variables.
        deriveEffectiveToggleVariables(db, db.characters[0].chats[0])
        let presetId: string | undefined
        let requests = 0
        let messages: unknown
        fetchHandler = (url, init) => {
            if (++requests !== 1) throw new Error(`${entry.id}: repeated provider request`)
            expect(url).toBe('http://synthetic-ollama.invalid:80/api/chat')
            if (captureText) {
                if (typeof init?.body !== 'string') throw new Error(`${entry.id}: missing provider body`)
                messages = JSON.parse(init.body).messages
            }
            presetId = getEffectivePresetId(db)
            if (entry.switch) {
                Object.assign(db, structuredClone(entry.switch))
                deriveEffectiveToggleVariables(db, db.characters[0].chats[0])
            }
            return new Response(JSON.stringify({ model: 'synthetic-model', done: true, message: { role: 'assistant', content: 'Synthetic reply.' } }), {
                status: 200, headers: { 'Content-Type': 'application/json' },
            })
        }
        alerts.errors.length = 0
        boundary.promptInfo.length = 0
        const reservation = reserveGeneration()
        if (!reservation) throw new Error(`${entry.id}: generation already reserved`)
        try {
            await sendChat({ historyLimit: false, continue: false }, reservation)
        } finally {
            reservation.release()
        }
        expect(isGenerationReserved(), entry.id).toBe(false)
        fetchHandler = null
        await runtime.flushPendingDataLocally(`prompt-info-${entry.id}-after`).catch(() => {})
        expect(alerts.errors, entry.id).toEqual([])
        expect(boundary.promptInfo.length, entry.id).toBe(1)
        // The setting was on at send start exactly when the stored reply carries a prompt name.
        expect(Object.hasOwn(boundary.promptInfo[0] as object, 'promptName'), entry.id).toBe(entry.promptInfoInsideChat ?? true)
        expect(typeof presetId, entry.id).toBe('string')
        if (captureText) {
            const stored = await getPersistentDataStore().readConversation('character', 'conversation')
            const reply = stored?.value.message.at(-1)
            expect(reply?.data, entry.id).toBe('Synthetic reply.')
            expect(reply?.promptInfo, entry.id).toEqual(boundary.promptInfo[0])
            expect(reply?.promptInfo?.promptText, entry.id).toHaveLength(entry.id === 'template' ? 2 : 0)
            expect(messages, entry.id).toEqual(expect.arrayContaining([expect.objectContaining({ role: 'user' })]))
            textResults.push({ promptInfo: reply?.promptInfo, messages })
        } else {
            results.push({ presetId, promptInfo: boundary.promptInfo[0] })
        }
    }
    expect(settleOracle(set, results, { generator: import.meta.url, tsSources })).toMatch(/written|matched/)
    expect(settleOracle(textSet, textResults, { generator: import.meta.url, tsSources })).toMatch(/written|matched/)
}, 600000)
