import { expect } from 'vitest'
import { readFileSync, writeFileSync } from 'node:fs'
import { setImmediate as immediate, setTimeout as delay } from 'node:timers/promises'
import { isDeepStrictEqual } from 'node:util'
import { deriveEffectivePresetMirrors, normalizeDatabaseDefaults, setDatabase, getDatabase, type Database } from '../../src/ts/storage/database.svelte'
import { deriveEffectivePersonaMirrors } from '../../src/ts/storage/effectiveIdentityState'
import { alertStore, selectedCharID } from '../../src/ts/stores.svelte'
import { showsDialog } from '../../src/ts/alertQueue'
import { characterFormatUpdate } from '../../src/ts/characters'
import { getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { getPersistentDataRuntime } from '../../src/ts/storage/persistentDataRuntime.svelte'
import { projectCompleteScalableWorkingSet } from '../../src/ts/storage/workingSetCatalog'
import { allowTestLoopbackOrigin } from '../../tests/support/testNetwork'
import { startOpenAiFixture } from '../../tests/native/openaiFixture.mjs'
import { prepareNativePersistenceValue } from '../../src/ts/storage/nativePersistenceValue'
import type { OracleSet } from '../rust-core-oracles/oracleFile'

export type RecordValue = Record<string, unknown>
export type Reply = RecordValue & { kind?: string }
export type Base = { root: RecordValue; preset: RecordValue; character: RecordValue; conversation: RecordValue; messages: unknown[] }
export type Overrides = { root?: RecordValue; preset?: RecordValue; character?: RecordValue; conversation?: RecordValue; messages?: unknown[] }
export type Fixture = Awaited<ReturnType<typeof startOpenAiFixture>>

// Placeholders for the fixture origins, which change with every run: case inputs carry them and captures restore them.
export const ORIGIN = '{origin}'
export const SECONDARY_ORIGIN = '{secondaryOrigin}'

export const tsSources = [
    'src/ts/process/index.svelte.ts', 'src/ts/process/request/request.ts', 'src/ts/process/request/openAI/requests.ts',
    'src/ts/process/request/openAI/shared.ts', 'src/ts/process/request/shared.ts', 'src/ts/globalApi.svelte.ts',
    'src/ts/process/models/modelString.ts', 'src/ts/process/generationResponseApplication.ts', 'src/ts/alert.ts',
    'src/ts/model/modellist.ts', 'src/ts/storage/database.svelte.ts', 'src/ts/storage/effectiveIdentityState.ts',
]

export function readBase(set: OracleSet<{ id: string }>) {
    return (JSON.parse(readFileSync(set.casesPath, 'utf8')) as { base: Base }).base
}

function mapStrings(value: unknown, map: (text: string) => string): unknown {
    if (typeof value === 'string') return map(value)
    if (Array.isArray(value)) return value.map(entry => mapStrings(entry, map))
    if (value !== null && typeof value === 'object') return Object.fromEntries(Object.entries(value).map(([key, entry]) => [key, mapStrings(entry, map)]))
    return value
}

/** Case input with the placeholders replaced by the live fixture origins. */
export function withOrigins<T>(value: T, fixture: Fixture): T {
    return mapStrings(value, text => text.replaceAll(SECONDARY_ORIGIN, fixture.secondaryOrigin).replaceAll(ORIGIN, fixture.origin)) as T
}

/** A capture with the live fixture origins written back as placeholders. */
export function withoutOrigins<T>(value: T, fixture: Fixture): T {
    return mapStrings(value, text => text.replaceAll(fixture.secondaryOrigin, SECONDARY_ORIGIN).replaceAll(fixture.origin, ORIGIN)) as T
}

export function databaseFor(base: Base, entry: Overrides): Database {
    const conversation = { ...base.conversation, ...entry.conversation, message: entry.messages ?? base.messages }
    const character = { ...base.character, ...entry.character, chats: [conversation] }
    return structuredClone({ ...base.root, ...entry.root, botPresets: [{ ...base.preset, ...entry.preset }], characters: [character] }) as unknown as Database
}

// A native route reads only stored records, so TS is observed after loading them: the store reads the stored
// selections back, and the loaded database is installed again.
async function reload(label: string) {
    const store = getPersistentDataStore()
    const database = await store.materializeDatabase()
    const { revision } = await store.replaceFromDatabase(database)
    setDatabase(projectCompleteScalableWorkingSet(database, 'character', revision, new Set(['character'])))
    const runtime = getPersistentDataRuntime()
    await runtime.initializeActiveWorkingSet(getDatabase())
    await runtime.flushPendingDataLocally(label)
    await immediate()
}

/** Stores the case database, activates it as the chat screen would and reloads it from the store. */
export async function installCase(database: Database, label: string, activateRoots: () => void) {
    const store = getPersistentDataStore()
    await store.open()
    const normalized = normalizeDatabaseDefaults(database)
    characterFormatUpdate(normalized.characters[0])
    // characterFormatUpdate stamps these from the clock.
    normalized.characters[0].creation_date = 1767225600000
    normalized.characters[0].lastInteraction = 1767225600000
    deriveEffectivePresetMirrors(normalized)
    deriveEffectivePersonaMirrors(normalized)
    const { revision } = await store.replaceFromDatabase(normalized)
    setDatabase(projectCompleteScalableWorkingSet(normalized, 'character', revision, new Set(['character'])))
    selectedCharID.set(0)
    activateRoots()
    const runtime = getPersistentDataRuntime()
    await runtime.initializeActiveWorkingSet(getDatabase())
    await runtime.flushPendingDataLocally(label)
    await immediate()
    await reload(`${label}-reload`)
    return runtime
}

/**
 * The stored records a native route reads (root, the preset, the character and its conversation) as the JSON the
 * native store receives for them.
 */
export async function storedRecords() {
    const store = getPersistentDataStore()
    const conversation = (await store.readConversation('character', 'conversation'))!.value
    const records = {
        root: (await store.readRoot()).value,
        preset: (await store.readPreset('preset-a'))!.value,
        character: { ...(await store.readCharacter('character'))!.value, chats: [conversation] },
    }
    return JSON.parse(JSON.stringify(prepareNativePersistenceValue(records))) as { root: RecordValue; preset: RecordValue; character: RecordValue }
}

type Records = Awaited<ReturnType<typeof storedRecords>>

/** The stored fields that differ between two reads, as `record.field`. */
export function changedFields(before: Records, after: Records) {
    const split = (records: Records) => {
        const { chats, ...character } = records.character as RecordValue & { chats: RecordValue[] }
        return { root: records.root, preset: records.preset, character, conversation: chats[0] } as Record<string, RecordValue>
    }
    const [from, to] = [split(before), split(after)]
    return Object.keys(from).flatMap(record => [...new Set([...Object.keys(from[record]), ...Object.keys(to[record])])]
        .filter(field => !isDeepStrictEqual(from[record][field], to[record][field])).map(field => `${record}.${field}`))
}

export async function storedConversation() {
    return (await getPersistentDataStore().readConversation('character', 'conversation'))!.value
}

/** Every effective value a case sets equals the value it set, so a preset mirror cannot hide a root setting. */
export function expectEffective(id: string, entry: Overrides, fixture: Fixture) {
    const effective = getDatabase() as unknown as RecordValue
    const set = withOrigins({ ...entry.root, ...entry.preset }, fixture)
    for (const [key, value] of Object.entries(set)) {
        if (key === 'id' || key === 'name') continue
        expect(effective[key], `${id}: effective ${key}`).toEqual(value)
    }
}

// The first case keeps the whole stored root; later cases keep what differs from it.
export function compactRoots<T extends { database: { root?: RecordValue; rootChanges?: unknown } }>(results: T[]) {
    const base = results[0]?.database.root
    if (!base) return results
    for (const result of results.slice(1)) {
        const root = result.database.root!
        const set = Object.fromEntries(Object.entries(root).filter(([key, value]) =>
            !Object.hasOwn(base, key) || JSON.stringify(value) !== JSON.stringify(base[key])))
        const removed = Object.keys(base).filter(key => !Object.hasOwn(root, key))
        delete result.database.root
        result.database.rootChanges = { set, removed }
    }
    return results
}

/** The loopback fixture with both origins allowed for this page's fetch, which sends CORS preflights. */
export async function startFixture(start = startOpenAiFixture) {
    const fixture = await start({ corsOrigin: globalThis.location.origin })
    const revokes = fixture.origins.map(origin => allowTestLoopbackOrigin(origin))
    return { fixture, async dispose() {
        try { await fixture.close() } finally { for (const revoke of revokes) revoke() }
    } }
}

export type FetchCall = { url: string; method: string | null; headers: [string, string][]; body: string | null }

/**
 * Records what TS hands the fetch boundary, then forwards it unchanged to the guarded fetch. It assigns the global
 * directly and restores it itself, because unstubbing every global would also remove the ones the setup file stubs.
 */
export function observeFetch(route?: (url: string) => string | null) {
    const calls: FetchCall[] = []
    const forward = globalThis.fetch
    globalThis.fetch = async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        const destination = route ? route(url) : url
        if (destination === null) return forward(input, init)
        const headers = init?.headers
        calls.push({
            url,
            method: init?.method ?? null,
            headers: headers === undefined ? [] : headers instanceof Headers ? [...headers.entries()]
                : Array.isArray(headers) ? headers.map(([name, value]) => [name, value]) : Object.entries(headers),
            body: typeof init?.body === 'string' ? init.body : init?.body == null ? null : '[non-string body]',
        })
        return forward(destination === url ? input : destination, init)
    }
    return { calls, restore() { globalThis.fetch = forward } }
}

/**
 * One request as the fixture received it. The header values are the ones TS set; the other header names come from
 * the test fetch (happy-dom), not from TS or the Tauri HTTP plugin, so they are listed without values.
 */
export function wireRequest(request: Fixture['requests'][number], tsHeaders: [string, string][]) {
    const named = new Set(tsHeaders.map(([name]) => name.toLowerCase()))
    return {
        origin: request.origin, method: request.method, path: request.path, body: request.text,
        headers: tsHeaders.filter(([name]) => request.headers[name.toLowerCase()] !== undefined)
            .map(([name]) => [name.toLowerCase(), request.headers[name.toLowerCase()]]),
        emulatorHeaderNames: Object.keys(request.headers).filter(name => !named.has(name)).sort(),
    }
}

/** Collects the dialogs the send shows, closing each so a queued one can show. */
export function observeAlerts() {
    const shown: { type: string; msg: string; submsg: string | null }[] = []
    const unsubscribe = alertStore.subscribe(value => {
        if (value.type !== 'none' && showsDialog(value)) shown.push({ type: value.type, msg: value.msg, submsg: value.submsg || null })
    })
    return { shown, async drain() {
        for (let round = 0; round < 50; round++) {
            if (alertStore.dialogVisible()) alertStore.set({ type: 'none', msg: '' })
            else if (alertStore.hasDialogs()) await delay(200)
            else break
        }
        expect(alertStore.hasDialogs(), 'Every dialog of the case was closed').toBe(false)
    }, unsubscribe }
}

// The output row's metadata, with the per-run identity and timing values reduced to their contracts.
export function outputObservation(value: unknown, from: number, to: number) {
    const row = value as RecordValue
    const info = row.generationInfo as RecordValue | undefined
    const timing = (info?.stageTiming ?? {}) as Record<string, unknown>
    return {
        text: row.data, keys: Object.keys(row), role: row.role, saying: row.saying ?? null,
        timeWithinSend: typeof row.time === 'number' && row.time >= from && row.time <= to,
        chatIdIsGenerationId: typeof row.chatId === 'string' && row.chatId.length > 0 && row.chatId === info?.generationId,
        promptInfo: row.promptInfo ?? null,
        generationInfo: info ? {
            keys: Object.keys(info), model: info.model,
            inputTokens: info.inputTokens, outputTokens: info.outputTokens, maxContext: info.maxContext,
            // Only what the row has: a recording refuses an undefined value.
            ...Object.fromEntries(['stopReason', 'truncated', 'tokenBreakdown'].filter(key => info[key] !== undefined).map(key => [key, info[key]])),
            stageTimingKeys: Object.keys(timing),
            stageTimingWholeMilliseconds: Object.values(timing).every(stage => Number.isInteger(stage) && (stage as number) >= 0),
        } : null,
    }
}

/** Paths in a serialized capture where `secret` occurs, so a reader can assert where the key is and is not. */
export function secretPaths(value: unknown, secret: string, at = '$', found: string[] = []): string[] {
    if (typeof value === 'string') { if (value.includes(secret)) found.push(at) }
    else if (Array.isArray(value)) value.forEach((entry, index) => secretPaths(entry, secret, `${at}[${index}]`, found))
    else if (value !== null && typeof value === 'object') for (const [key, entry] of Object.entries(value)) secretPaths(entry, secret, `${at}.${key}`, found)
    return found
}

/** Writes the capture to the file a comparator names, as the Ollama oracles do. */
export function writeFreshCapture(variable: string, value: unknown) {
    const output = process.env[variable]
    if (output) writeFileSync(output, JSON.stringify(value, null, 2) + '\n')
}
