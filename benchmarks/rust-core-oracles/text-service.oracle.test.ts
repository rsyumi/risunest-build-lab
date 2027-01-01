// @vitest-environment jsdom
import { readFileSync } from 'node:fs'
import { get } from 'svelte/store'
import { afterEach, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

// This oracle has no mounted UI. Application startup effects remain suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
})
vi.unmock('katex')
// A fixed version, so the recorded results do not move with a release.
vi.mock('../../src/ts/appVersion', () => ({ appVer: '2026.1.7', appSubVer: '' }))
// The core's side of the bridge: the text commands keep what the client sent, and a token is four UTF-16 units.
const bridge = vi.hoisted(() => {
    const bridge = { request: null as Record<string, unknown> | null }
    const answer = (command: string, request: Record<string, unknown>) => {
        const texts = request?.texts as unknown[]
        switch (command) {
            case 'text_cbs': return { revision: 1, texts: texts.map(() => ({ text: '', writes: [], reads: [], untracked: false })) }
            case 'text_scripts': return { revision: 1, text: '', edits: [], emotions: [], skipped: false }
            case 'text_lore': return { revision: 1, actives: [], matchLog: [], writes: [] }
            case 'text_markdown': return texts.map(() => ({ kind: 'html', html: '' }))
        }
    }
    const invoke = async (command: string, { request }: { request: Record<string, unknown> }) => {
        if (command === 'tokenize_batch') {
            const counts = (request.texts as string[]).map((text) => Math.ceil(text.length / 4))
            return { artifact_fingerprint: request.artifact_fingerprint, mode: request.mode, counts }
        }
        const reply = answer(command, request)
        // Nothing here waits for the rest of the app.
        if (!reply) return new Promise(() => {})
        bridge.request = structuredClone(request)
        return reply
    }
    Object.assign(window, { __TAURI_INTERNALS__: { invoke, transformCallback: () => 0,
        metadata: { currentWindow: { label: 'main' }, currentWebview: { label: 'main', windowLabel: 'main' } } } })
    return bridge
})

import { deriveEffectivePresetMirrors, normalizeDatabaseDefaults, setDatabaseLite, type Database, type Message } from '../../src/ts/storage/database.svelte'
import { preparePersistentRootForWorkingSet } from '../../src/ts/storage/databasePreparation'
import { deriveEffectivePersonaMirrors } from '../../src/ts/storage/effectiveIdentityState'
import type { PersistentRoot } from '../../src/ts/storage/persistentDataStore'
import { createLocalDeviceMarkers } from '../../src/ts/storage/deviceMarkers'
import { loadDeviceSettings } from '../../src/ts/storage/deviceSettings'
import { characterFormatUpdate } from '../../src/ts/characters'
import { CharEmotion, DBState, selectedCharID, selIdState } from '../../src/ts/stores.svelte'
import { highlight, renderMath } from '../../src/ts/parser/nativeDisplayRender'
import * as client from '../../src/ts/text/textService'
import * as web from '../../src/ts/text/webEngine'

type RecordValue = Record<string, unknown>
type TextCase = OracleCase & {
    root?: RecordValue; preset?: RecordValue; character?: RecordValue; conversation?: RecordValue; messages?: Message[]
    selected?: false
    viewport?: [number, number]; now?: number; timeZone?: string; random?: number[]
} & (
    | { kind: 'cbs'; texts: client.TextInput[]; options?: client.TextOptions; locale?: number[] }
    | ({ kind: 'scripts' } & client.EditProcessInput)
    | { kind: 'display'; text: string }
    | { kind: 'lore' }
    | { kind: 'markdown'; texts: string[]; postTranslation?: true; inline?: true; tex: string[][]; code: [string, string][][] }
)
type Base = { root: RecordValue; preset: RecordValue; character: RecordValue; conversation: RecordValue; messages: Message[] }
type Defaults = { now: number; timeZone: string; viewport: [number, number] }
type Unsaved = Record<'settings' | 'character' | 'conversation', RecordValue | undefined>

const set = readOracleCases<TextCase>('text', 'service')
const file = JSON.parse(readFileSync(set.casesPath, 'utf8')) as { base: Base; defaults: Defaults }
const tsSources = [
    'src/ts/text/textService.ts', 'src/ts/text/webEngine.ts', 'src/ts/parser/parser.svelte.ts', 'src/ts/parser/chatVar.svelte.ts',
    'src/ts/cbs.ts', 'src/ts/process/scripts.ts', 'src/ts/process/lorebook.svelte.ts', 'src/ts/process/modules.ts', 'src/ts/util.ts',
    'src/ts/storage/databasePreparation.ts', 'src/ts/parser/cbsSyntax.ts', 'src/ts/toggleDefinitions.ts',
]

/** The records a case stores, once loaded. */
async function load(entry: Partial<TextCase>) {
    const conversation = { ...file.base.conversation, ...entry.conversation, message: entry.messages ?? file.base.messages }
    const character = { ...file.base.character, ...entry.character, chats: [conversation] }
    const root = await preparePersistentRootForWorkingSet(structuredClone({ ...file.base.root, ...entry.root }) as unknown as PersistentRoot)
    const database = normalizeDatabaseDefaults({ ...root, ...structuredClone({
        botPresets: [{ ...file.base.preset, ...entry.preset }], characters: [character] }) } as unknown as Database)
    characterFormatUpdate(database.characters[0])
    database.characters[0].creation_date = 1767225600000
    database.characters[0].lastInteraction = 1767225600000
    deriveEffectivePresetMirrors(database)
    deriveEffectivePersonaMirrors(database)
    setDatabaseLite(database)
    selectedCharID.set(entry.selected === false ? -1 : 0)
    // The subscription that sets it is one of the suspended effects.
    selIdState.selId = get(selectedCharID)
}

// The clock, the zone and the locale of `Date`, `Math.random()` and the window. A draw past the case's fails it.
function pinEnvironment(entry: Partial<TextCase>) {
    const zone = process.env.TZ
    process.env.TZ = entry.timeZone ?? file.defaults.timeZone
    expect(new Intl.DateTimeFormat().resolvedOptions().timeZone, entry.id).toBe(process.env.TZ)
    vi.useFakeTimers({ toFake: ['Date'], now: entry.now ?? file.defaults.now })
    const { toLocaleDateString, toLocaleTimeString } = Date.prototype
    vi.spyOn(Date.prototype, 'toLocaleDateString').mockImplementation(function (this: Date) { return toLocaleDateString.call(this, 'en-US') })
    vi.spyOn(Date.prototype, 'toLocaleTimeString').mockImplementation(function (this: Date) { return toLocaleTimeString.call(this, 'en-US') })
    const tape = [...(entry.random ?? [])]
    const draws = { count: 0 }
    vi.spyOn(Math, 'random').mockImplementation(() => {
        const value = tape.shift()
        if (value === undefined) throw new Error(`${entry.id}: random tape spent`)
        draws.count++
        return value
    })
    const [width, height] = entry.viewport ?? file.defaults.viewport
    vi.stubGlobal('innerWidth', width)
    vi.stubGlobal('innerHeight', height)
    return { draws, restore() {
        vi.useRealTimers()
        vi.restoreAllMocks()
        vi.unstubAllGlobals()
        if (zone === undefined) delete process.env.TZ
        else process.env.TZ = zone
    } }
}

afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
})

const plain = <T>(value: T): T => JSON.parse(JSON.stringify(value)) as T
/** The fields of `now` whose value `before` does not have. */
const changed = (now: RecordValue = {}, before: RecordValue = {}) =>
    Object.fromEntries(Object.entries(now).filter(([key, value]) => JSON.stringify(value) !== JSON.stringify(before[key])))

/** What the client sends for a case, split into the request and its unsaved records. */
async function sent(entry: TextCase) {
    bridge.request = null
    if (entry.kind === 'cbs') await client.evaluateTexts(entry.texts, undefined, entry.options)
    else if (entry.kind === 'scripts') await client.runEditProcess(entry)
    else if (entry.kind === 'display') await client.runEditDisplay(entry.text)
    else if (entry.kind === 'lore') await client.activateLore()
    else if (entry.postTranslation) await client.renderPostTranslation(entry.texts[0])
    else await client.renderMarkdownTexts(entry.texts, entry.inline && { inline: true })
    const { target, ...request } = plain(bridge.request!) as { target?: RecordValue } & RecordValue
    if (!target) return { request }
    const { unsaved, ...rest } = target
    return { request: { ...request, target: rest }, unsaved: JSON.parse(unsaved as string) as Unsaved }
}

/** What the TypeScript engine makes of a case. */
async function evaluate(entry: TextCase) {
    const target = client.selectedTextTarget()
    const chat = DBState.db.characters[0].chats[0]
    if (entry.kind === 'cbs') {
        const times = entry.locale?.map((position) => {
            const { time } = chat.message[entry.texts[position].index!]
            const date = new Date(time!)
            return [position, { timestamp: time, date: date.toLocaleDateString(), time: date.toLocaleTimeString() }]
        })
        return { texts: web.evaluateTexts(entry.texts, target, entry.options ?? {}), ...times && { messageTimes: times } }
    }
    if (entry.kind === 'scripts') {
        const before = plain(chat.message)
        CharEmotion.set({})
        const { text } = await web.runEditProcess(entry, target)
        return {
            text,
            edited: chat.message.flatMap(({ data }, index) => data === before[index].data ? [] : [[index, data]]),
            emotions: (get(CharEmotion)[target.characterId!] ?? []).map(([name, image]) => [name, image]),
        }
    }
    if (entry.kind === 'display') {
        const before = plain(chat)
        CharEmotion.set({})
        const text = await web.runEditDisplay(entry.text)
        // Such a text changes no message, variable or emotion.
        expect([plain(chat), get(CharEmotion)], entry.id).toEqual([before, {}])
        return { text }
    }
    if (entry.kind === 'lore') {
        const before = plain(chat.scriptstate ?? {})
        const { actives, matchLog } = await web.activateLore()
        return {
            actives: actives.map(({ depth, pos, prompt, role, order, tokens, priority, source, inject }) =>
                ({ depth, pos, prompt, role, order, tokens, priority, source, inject })),
            matchLog, written: changed(chat.scriptstate, before),
        }
    }
    return {
        html: entry.postTranslation ? [await web.renderPostTranslation(entry.texts[0])] : web.renderMarkdownTexts(entry.texts, { inline: entry.inline }),
        math: entry.tex.map((formulas) => formulas.map(renderMath)),
        highlights: await Promise.all(entry.code.map((blocks) => Promise.all(blocks.map(([language, code]) => highlight(language, code))))),
    }
}

it('records what the TypeScript engine makes of free text and what the client sends for it', async () => {
    loadDeviceSettings(createLocalDeviceMarkers(localStorage))
    expect(renderMath('x')).toContain('<math')
    const previous = DBState.db
    const results: unknown[] = []
    let base: Unsaved | undefined
    try {
        for (const entry of set.cases) {
            const environment = pinEnvironment(entry)
            try {
                await load(entry)
                const { request, unsaved } = await sent(entry)
                expect(environment.draws.count, entry.id).toBe(0)
                const result = await evaluate(entry)
                // The first case holds the base records; the others record what they send in place of them.
                base ??= unsaved
                const differences = unsaved && base !== unsaved
                    ? Object.fromEntries((['settings', 'character', 'conversation'] as const).filter((part) => unsaved[part])
                        .map((part) => [part, changed(unsaved[part], base![part])]))
                    : unsaved
                results.push(plain({ request, unsaved: differences, result, draws: environment.draws.count }))
            } finally {
                environment.restore()
            }
        }
    } finally {
        setDatabaseLite(previous)
        selectedCharID.set(-1)
    }
    expect(settleOracle(set, results, { generator: import.meta.url, tsSources })).toMatch(/written|matched/)
}, 120_000)
