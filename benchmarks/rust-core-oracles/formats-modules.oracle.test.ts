import { afterEach, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { unzipSync, zipSync } from 'fflate'
import { get } from 'svelte/store'
import { readOracleCases, settleOracle, type ExpectedFile, type OracleCase } from './oracleFile'

vi.mock('svelte/internal/client', async (original) => ({
    ...(await original<typeof import('svelte/internal/client')>()), effect_root: () => () => {},
}))
// Fresh record IDs come from the random source; a counter per case keeps the expected files stable.
const ids = vi.hoisted(() => ({ next: 0 }))
vi.mock('uuid', async (original) => {
    const actual = await original<typeof import('uuid')>()
    return { ...actual, v4: () => `00000000-0000-4000-8000-${String(++ids.next).padStart(12, '0')}` }
})
// The asset store and file writers are the I/O boundary. The asset store saves the fallback portrait as the case's key,
// and the export writer keeps what it is given. The import's update base gets its own key.
const files = vi.hoisted(() => ({
    saved: 'saved-none-image', writers: [] as { buf: { buffer: Uint8Array } }[],
    updateBases: undefined as Map<string, Uint8Array> | undefined,
}))
const updateBaseKey = 'assets/oracle-update-base.json'
const png = Uint8Array.from(Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==', 'base64'))
vi.mock('../../src/ts/globalApi.svelte', async (original) => {
    const actual = await original<typeof import('../../src/ts/globalApi.svelte')>()
    class LocalWriter extends actual.VirtualWriter {
        async init() { files.writers.push(this as never); return true }
    }
    return {
        ...actual, LocalWriter,
        saveAsset: async (data: Uint8Array, _customId: string, fileName: string) => {
            if (fileName !== 'base.json') return files.saved
            if (!files.updateBases) return updateBaseKey
            const key = `assets/oracle-update-base-${files.updateBases.size + 1}.json`
            files.updateBases.set(key, data.slice())
            return key
        },
        loadAsset: async (key: string) => files.updateBases?.get(key) ?? actual.loadAsset(key),
    }
})

// The Rust replay stops at mapping. Observe that input before the real commit adds its update base.
type ContentUpdateFlow = typeof import('../../src/ts/contentUpdate/flow.svelte')
const mappedModule = vi.hoisted(() => ({ json: undefined as string | undefined }))
vi.mock('../../src/ts/contentUpdate/flow.svelte', async (original) => {
    const actual = await original<ContentUpdateFlow>()
    return {
        ...actual,
        commitImportedModule: ((...args) => {
            mappedModule.json = JSON.stringify(args[0])
            return actual.commitImportedModule(...args)
        }) satisfies ContentUpdateFlow['commitImportedModule'],
        commitImportedWorkingSetModule: ((...args) => {
            mappedModule.json = JSON.stringify(args[0])
            return actual.commitImportedWorkingSetModule(...args)
        }) satisfies ContentUpdateFlow['commitImportedWorkingSetModule'],
    }
})

import { language } from '../../src/lang'
import { v4 } from 'uuid'
import { exportModule, exportModuleLegacy, importModuleData, importNativeModuleJsonSource, type RisuModule } from '../../src/ts/process/modules'
import { lorebookFileEntries } from '../../src/ts/process/lorebook.svelte'
import { importRegex } from '../../src/ts/process/scripts'
import * as filePicker from '../../src/ts/util'
import { chooseContentUpdate, contentUpdateDialog, importAsContentUpdate } from '../../src/ts/contentUpdate/flow.svelte'
import { convertModuleToCharacter } from '../../src/ts/interchangeability'
import { activatePreparedNativeModuleContent } from '../../src/ts/storage/nativeModuleContentActivation'
import type { PreparedNativeContent, PreparedNativeContentActivationLifecycle } from '../../src/ts/storage/nativeFileJobs'
import * as nativeFileJobs from '../../src/ts/storage/nativeFileJobs'
import { nativeFileOperationOutcome, runSharedNativeFileOperation } from '../../src/ts/storage/nativeFileJobManager'
import { normalizeDatabaseDefaults, setDatabase, type Database } from '../../src/ts/storage/database.svelte'
import { preparePersistentRootForWorkingSet } from '../../src/ts/storage/databasePreparation'
import type { PersistentRoot } from '../../src/ts/storage/persistentDataStore'
import { flushPendingDataLocally, initializeActiveWorkingSet } from '../../src/ts/storage/persistentDataRuntime.svelte'
import { createPersistentDataStore, getRawPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { ownerManifestIdentity } from '../../src/ts/storage/ownerManifestCodec'
import { decodeRPack } from '../../src/ts/rpack/rpack_js'
import { DBState } from '../../src/ts/stores.svelte'
import { alertStore } from '../../src/ts/alertQueue'
import { forageStorage, loadAsset } from '../../src/ts/globalApi.svelte'

// The dialogs are the UI boundary, answered where the app shows them: a confirmation answers yes and is counted, an
// error or notice is kept and dismissed.
const dialogs = { confirms: 0, consent: 'yes', alerts: [] as { kind: string; value: string }[] }
alertStore.subscribe((shown) => {
    if (shown.type === 'ask') {
        dialogs.confirms += 1
        queueMicrotask(() => alertStore.set({ type: 'none', msg: dialogs.consent }))
    } else if (shown.type === 'error' || shown.type === 'normal') {
        dialogs.alerts.push({ kind: shown.type, value: shown.msg })
        queueMicrotask(() => alertStore.set({ type: 'none', msg: '' }))
    }
})

type Staged = { token: string; logicalId: string }
type ModuleCase = OracleCase & { decline?: string; root?: unknown } & (
    | { kind: 'json'; data: unknown }
    | { kind: 'risum'; metadata: unknown; logicalIds: string[] }
    | { kind: 'charx'; card: unknown; assets?: Staged[]; portraitLogicalId?: string; module?: unknown }
    | { kind: 'to-character' | 'risum-export'; module: unknown }
    | { kind: 'module-charx'; module: unknown; noneImage: string; now: number; stored?: true }
)

// The case file comes from formats-modules.cases.mjs and drives the real mapping functions.
const settle = {
    generator: import.meta.url,
    tsSources: [
        'src/ts/process/modules.ts', 'src/ts/interchangeability.ts', 'src/ts/process/lorebook.svelte.ts',
        'src/ts/storage/nativeModuleContentActivation.ts', 'src/ts/characters.ts', 'src/ts/characterCards.ts',
        'src/ts/process/moduleImportLocation.ts', 'src/ts/contentUpdate/merge.ts', 'src/ts/contentUpdate/flow.svelte.ts',
        'src/ts/storage/databasePreparation.ts',
    ],
}
const set = readOracleCases<ModuleCase>('formats', 'modules')
const message = (error: unknown) => error instanceof Error ? error.message : String(error)
const hash = (seed: number) => seed.toString(16).padStart(2, '0').repeat(32)
const rpackMap = readFileSync('src/ts/rpack/rpack_map.bin')

afterEach(() => { vi.restoreAllMocks() })

// The RPack codec loads its map over fetch, and `exportModule` fetches the fallback portrait; both are files the app
// serves.
function serveAppFiles() {
    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input) => {
        const url = String(input)
        if (url.endsWith('rpack_map.bin')) return new Response(rpackMap)
        if (url === '/none.webp') return new Response(png)
        throw new Error(`unexpected fetch ${url}`)
    })
}

const lifecycle: PreparedNativeContentActivationLifecycle = {
    async prepareOwnerManifestAndSeal(bytes) {
        return { contentHash: await ownerManifestIdentity(bytes), byteSize: bytes.byteLength, physicalKey: 'oracle', deduplicated: false }
    },
    async sealPreparedContent() {},
    async abortPreparedContent() {},
}

// The prepared content a native import job hands TS, around the case's metadata and stored keys.
function prepared(entry: ModuleCase): PreparedNativeContent {
    const descriptor = (logicalId: string, index: number) => ({
        logicalId, objectHash: hash(index + 1), byteSize: 1, mime: 'image/png', name: `asset-${index}`, ext: 'png',
    })
    if (entry.kind === 'risum') {
        // A logical ID names its content hash, so frames that share one share the payload.
        const assets = entry.logicalIds.map((logicalId, position) => ({ ...descriptor(logicalId, entry.logicalIds.indexOf(logicalId)), position }))
        return {
            casSessionId: 'oracle', format: 'risu-module', metadata: structuredClone(entry.metadata) as Record<string, unknown>, assets,
            ownerHead: assets.length > 0 ? { present: true, manifestHash: hash(255), entryCount: assets.length } : { present: false, manifestHash: null, entryCount: 0 },
        }
    }
    if (entry.kind !== 'charx') throw new Error(`no prepared content for ${entry.kind}`)
    // One descriptor per logical ID, as the job stages each payload once.
    const logicalIds = [...new Set((entry.assets ?? []).map(asset => asset.logicalId))]
    return {
        casSessionId: 'oracle', format: 'charx-card', metadata: structuredClone(entry.card) as Record<string, unknown>,
        assets: (entry.assets ?? []).map(({ token, logicalId }) => ({ ...descriptor(logicalId, logicalIds.indexOf(logicalId)), token, referenceKey: token })),
        ...(entry.portraitLogicalId === undefined ? {} : { portraitLogicalId: entry.portraitLogicalId }),
        ...(entry.module === undefined ? {} : { module: structuredClone(entry.module) as never }),
    }
}

// What the activation appends: the module, or the error it throws.
async function activate(entry: ModuleCase): Promise<unknown> {
    let appended: unknown
    const result = await activatePreparedNativeModuleContent(prepared(entry), lifecycle, {
        confirmLowLevelAccess: async () => { dialogs.confirms += 1; return true },
        createId: () => `00000000-0000-4000-8000-${String(++ids.next).padStart(12, '0')}`,
        append: async (input) => { appended = input.module },
    })
    if (!result) return { ok: false }
    return { ok: JSON.stringify(appended), confirms: dialogs.confirms }
}

// `importModuleData` pushes the module into the database or reports why it did not.
async function importJson(entry: Extract<ModuleCase, { kind: 'json' }>): Promise<unknown> {
    DBState.db = { modules: [] } as unknown as typeof DBState.db
    mappedModule.json = undefined
    const location = await importModuleData({ name: 'synthetic.json', data: new TextEncoder().encode(JSON.stringify(entry.data)) })
    const modules = DBState.db.modules
    if (location) {
        expect(modules).toHaveLength(1)
        const mapped = mappedModule.json
        if (mapped === undefined) throw new Error('Import committed without a mapping snapshot')
        expect(JSON.parse(JSON.stringify(modules[0]))).toEqual({ ...JSON.parse(mapped), updateBase: updateBaseKey })
        return { ok: mapped, confirms: dialogs.confirms }
    }
    expect(modules).toHaveLength(0)
    const alert = dialogs.alerts.at(-1)
    if (!alert || dialogs.alerts.length !== 1) throw new Error(`${dialogs.alerts.length} alerts without a module`)
    const value = alert.value === language.errors.noData ? 'noData' : message(alert.value)
    return { alert: alert.kind, value }
}

// The metadata of a RISUM file: magic 111, version 0, a little-endian length and the RPack-encoded JSON.
async function risumMetadata(bytes: Uint8Array): Promise<unknown> {
    if (bytes[0] !== 111 || bytes[1] !== 0) throw new Error('not a RISUM file')
    const length = new DataView(bytes.buffer, bytes.byteOffset).getUint32(2, true)
    return JSON.parse(new TextDecoder().decode(await decodeRPack(bytes.subarray(6, 6 + length))))
}

async function writeCharx(
    entry: Extract<ModuleCase, { kind: 'module-charx' }>,
    payloads: ReadonlyMap<string, Uint8Array> = new Map(),
): Promise<Uint8Array> {
    vi.spyOn(Date, 'now').mockReturnValue(entry.now)
    files.saved = entry.noneImage
    files.writers.length = 0
    // Pinned metadata cases use a 1x1 PNG for each stored asset.
    const module = entry.module as { icon?: unknown; assets?: unknown[][] }
    const stored = [entry.noneImage, module.icon, ...(module.assets ?? []).map(asset => asset?.[1])]
    for (const key of stored) if (typeof key === 'string' && key && !/^https?:/.test(key)) {
        await forageStorage.setItem(key, payloads.get(key) ?? png)
    }
    await exportModule(structuredClone(entry.module) as RisuModule, { alertEnd: false })
    const errors = dialogs.alerts.filter(alert => alert.kind === 'error')
    if (errors.length > 0) throw errors[0].value
    if (files.writers.length !== 1) throw new Error(`${files.writers.length} writers`)
    return files.writers[0].buf.buffer
}

// The CharX file `exportModule` writes, as the card and the `module.risum` metadata. Asset URIs are where the container
// put each payload, so they are blanked.
async function exportCharx(entry: Extract<ModuleCase, { kind: 'module-charx' }>): Promise<unknown> {
    const archive = unzipSync(await writeCharx(entry))
    const card = JSON.parse(new TextDecoder().decode(archive['card.json'])) as { data: { assets?: { uri: string }[] } }
    for (const asset of card.data.assets ?? []) asset.uri = ''
    return { card, risum: await risumMetadata(archive['module.risum']) }
}

/** The module of a case whose module is a stored one, as the app holds it. */
async function loaded(module: unknown): Promise<unknown> {
    const root = await preparePersistentRootForWorkingSet({ modules: [structuredClone(module)] } as unknown as PersistentRoot)
    return (root.modules as unknown[])[0]
}

async function run(entry: ModuleCase): Promise<unknown> {
    ids.next = 0
    dialogs.confirms = 0
    dialogs.alerts.length = 0
    DBState.db = structuredClone(entry.root ?? {}) as typeof DBState.db
    try {
        switch (entry.kind) {
            case 'json': return await importJson(entry)
            case 'risum':
            case 'charx': return await activate(entry)
            case 'to-character': return { ok: JSON.stringify(convertModuleToCharacter(structuredClone(entry.module) as RisuModule)) }
            case 'risum-export': {
                const bytes = await exportModuleLegacy(structuredClone(entry.module) as RisuModule, { alertEnd: false, saveData: false })
                return { ok: JSON.stringify(await risumMetadata(bytes)) }
            }
            case 'module-charx': {
                if (!entry.stored) return { ok: JSON.stringify(await exportCharx(entry)) }
                const module = await loaded(entry.module)
                ids.next = 0
                return { loaded: JSON.stringify(module), ok: JSON.stringify(await exportCharx({ ...entry, module })) }
            }
        }
    } catch (error) {
        return { error: message(error) }
    }
}

it('maps the module cases', async () => {
    serveAppFiles()
    const results: unknown[] = []
    for (const entry of set.cases) results.push(await run(entry))
    const outcomes = results as { ok?: unknown; error?: string; alert?: string; confirms?: number }[]
    expect(outcomes.filter(result => typeof result.ok === 'string').length).toBeGreaterThan(60)
    expect(outcomes.some(result => 'error' in result)).toBe(true)
    expect(outcomes.some(result => 'alert' in result)).toBe(true)
    // Every export case without a decline produced a file.
    set.cases.forEach((entry, index) => {
        if ((entry.kind === 'module-charx' || entry.kind === 'risum-export') && !entry.decline) expect(typeof outcomes[index].ok, entry.id).toBe('string')
    })
    // A dialog only appears where the Rust port declines, so it never runs a case TS would ask about.
    set.cases.forEach((entry, index) => {
        if ((outcomes[index].confirms ?? 0) > 0) expect(entry.decline, entry.id).toBe('lowLevelAccess')
    })
    expect(settleOracle(set, results, settle)).toMatch(/written|matched/)
})

it('reads direct Lorebook editor files with the recorded entry order and identities', () => {
    const recorded = JSON.parse(readFileSync(set.expectedPath, 'utf8')) as ExpectedFile
    const file = (id: string) => {
        const entry = set.cases.find(entry => entry.id === id)
        if (entry?.kind !== 'json') throw new Error('Expected a synthetic JSON fixture: ' + id)
        return structuredClone(entry.data)
    }
    for (const id of ['json-risu-lorebook', 'json-external-entries-object', 'json-external-entries-integer-keys',
        'json-external-entries-empty', 'json-external-entries-string']) {
        const input = file(id)
        const mapped = recorded.cases.find(entry => entry.id === id)?.result as { ok?: string } | undefined
        if (typeof mapped?.ok !== 'string') throw new Error('Expected a recorded TypeScript module: ' + id)
        expect(lorebookFileEntries(input), id).toEqual(JSON.parse(mapped.ok).lorebook)
        expect(input, id).toEqual(file(id))
    }

    const risu = [{ id: 'stored-entry-id', key: 'Synthetic Risu', extension: { preserve: true } }]
    const entries = { 'external': { keys: ['Synthetic external'] } }
    expect(lorebookFileEntries({ type: 'risu', data: risu, entries })).toEqual(risu)
    expect(lorebookFileEntries({ type: 'risu', data: [], entries })).toEqual([])
    const external = lorebookFileEntries({ type: 'risuModule', entries })
    expect(external.map(entry => entry.key)).toEqual(['Synthetic external'])
    expect(external[0]).not.toHaveProperty('id')
    expect(lorebookFileEntries({ type: 'regex', data: [] })).toEqual([])
    expect(() => lorebookFileEntries(file('json-external-key-string'))).toThrow(TypeError)
})

it('imports ordered regex editor input through the original TypeScript file reader', async () => {
    DBState.db = normalizeDatabaseDefaults({} as Database)
    const picker = vi.spyOn(filePicker, 'selectSingleFile')
    const existing = { comment: 'Existing', in: '', out: '', type: 'editinput' as const }
    const read = async (source: string) => {
        dialogs.alerts.length = 0
        picker.mockResolvedValueOnce({ name: 'synthetic-regex.json', data: new TextEncoder().encode(source) })
        const scripts = [structuredClone(existing)]
        expect(await importRegex(scripts)).toBe(scripts)
        return { values: scripts, errors: dialogs.alerts.filter(item => item.kind === 'error').map(item => item.value) }
    }

    const input = [{ comment: 'First', in: 'a', out: 'b', type: 'editinput', ableFlag: false, flag: 'g', extra: { preserve: true } },
        { comment: 'Second', in: 'c', out: 'd', type: 'editoutput', flag: 'i' }, null, 7]
    expect(await read(JSON.stringify({ type: 'regex', data: input }))).toEqual({ values: [existing, ...input], errors: [] })
    expect(await read('{"type":"regex","data":[]}')).toEqual({ values: [existing], errors: [] })
    expect(await read(JSON.stringify({ type: 'regex', data: 'a😀\ud800b' }))).toEqual({ values: [existing, 'a', '😀', '\ud800', 'b'], errors: [] })

    const invalidEnvelope = 'File invaid or corrupted'
    for (const source of ['{"type":"risu","data":[]}', '{"type":"regex"}', '{"type":"regex","data":""}',
        '{"type":"regex","data":null}', '{"type":"regex","data":false}', '{"type":"regex","data":0}']) {
        expect(await read(source), source).toEqual({ values: [existing], errors: [invalidEnvelope] })
    }
    for (const source of ['{', 'null', '\ufeff{"type":"regex","data":[]}', '{"type":"regex","data":{}}']) {
        const { values, errors } = await read(source)
        expect(values, source).toEqual([existing])
        expect(errors, source).toHaveLength(1)
        expect(errors[0], source).not.toBe(invalidEnvelope)
        expect(errors[0], source).not.toBe('')
    }
})

it('reimports the module CharX portrait and distinct attachments with or without JSON sidecars', async () => {
    serveAppFiles()
    dialogs.alerts.length = 0
    const entry = set.cases.find(entry => entry.id === 'module-charx-indicators')
    if (entry?.kind !== 'module-charx') throw new Error('No indicator module export fixture')
    const assets: NonNullable<RisuModule['assets']> = [
        ['attachment', 'oracle-charx-first', 'txt'],
        ['attachment', 'oracle-charx-second', 'txt'],
    ]
    const payloads = new Map(assets.map(([, key], index) => [key, new TextEncoder().encode('Synthetic attachment ' + (index + 1))]))
    const module = { ...(entry.module as RisuModule), icon: '', assets }
    const bytes = await writeCharx({ ...entry, module }, payloads)
    const archive = unzipSync(bytes)
    const card = JSON.parse(new TextDecoder().decode(archive['card.json'])) as {
        data: { assets: { type: string; uri: string }[]; extensions: { moduleNoneImage?: boolean } }
    }
    const paths = card.data.assets.map(({ uri }) => {
        expect(uri.startsWith('embeded://')).toBe(true)
        return uri.slice('embeded://'.length)
    })
    expect(card.data.extensions.moduleNoneImage).toBe(true)
    expect(new Set(paths).size).toBe(3)
    const portraitPath = paths[card.data.assets.findIndex(asset => asset.type === 'icon')]
    const attachmentPaths = paths.filter((_, index) => card.data.assets[index].type === 'x-risu-asset')
    expect(archive[portraitPath]).toEqual(png)
    expect(attachmentPaths.map(path => archive[path])).toEqual([...payloads.values()])
    expect(await risumMetadata(archive['module.risum'])).toMatchObject({
        module: { assets: [], trigger: module.trigger, regex: module.regex },
    })

    const sidecars = Object.keys(archive).filter(path => path.startsWith('x_meta/'))
    expect(sidecars).toHaveLength(3)
    for (const path of sidecars) delete archive[path]
    for (const [format, data] of [
        ['with sidecars', bytes],
        ['without sidecars', zipSync(archive)],
    ] as const) {
        DBState.db = normalizeDatabaseDefaults({} as Database)
        expect(await importModuleData({ name: 'synthetic.module.charx', data }), format).toEqual({ kind: 'module-from-charx' })
        expect(DBState.db.modules).toHaveLength(1)
        const imported = DBState.db.modules[0]
        expect(await loadAsset(imported.icon ?? ''), format).toEqual(png)
        const attachments = await Promise.all((imported.assets ?? []).map(async ([name, key, ext]) => [name, await loadAsset(key), ext]))
        expect(attachments, format).toEqual(assets.map(([name, key, ext]) => [name, payloads.get(key), ext]))
        expect(imported).toMatchObject({
            name: module.name, description: module.description, regex: module.regex, trigger: module.trigger,
            lorebook: expect.arrayContaining([expect.objectContaining({ content: expect.stringContaining('The description') })]),
        })
    }
})

it('reopens a prepared JSON import and selected update without keeping cancelled modules', async () => {
    const expected = JSON.parse(readFileSync(set.expectedPath, 'utf8')) as ExpectedFile
    const mapped = (id: string) => {
        const result = expected.cases.find(entry => entry.id === id)?.result as { ok?: string } | undefined
        if (!result?.ok) throw new Error(`No pinned TS mapping for ${id}`)
        return JSON.parse(result.ok) as Record<string, unknown>
    }
    const importJsonFixture = async (id: string) => {
        const entry = set.cases.find(entry => entry.id === id)
        if (entry?.kind !== 'json') throw new Error(`No JSON fixture for ${id}`)
        return importModuleData({ name: 'synthetic.json', data: new TextEncoder().encode(JSON.stringify(entry.data)) })
    }
    const prepare = vi.spyOn(nativeFileJobs, 'prepareNativeContentImport')
    const importPrepared = (module: Record<string, unknown>, kind: 'module' | 'module-from-lorebook') => {
        prepare.mockResolvedValueOnce({
            ...lifecycle, jobId: 'oracle-module-json', warningCodes: [],
            content: {
                casSessionId: 'oracle-module-json', format: 'module-json',
                metadata: { location: { kind } }, assets: [], nativeMapping: { outcome: 'mapped', module },
            },
            confirmActivated: async () => {}, cancel: async () => {},
        })
        return runSharedNativeFileOperation('import', 'oracle-module-json', (context) =>
            importNativeModuleJsonSource({ type: 'desktopPath', path: 'synthetic.json' }, 'synthetic.json', context),
        { presentation: 'dialog', format: 'content' })
    }
    const store = getRawPersistentDataStore()
    const initial = normalizeDatabaseDefaults({} as Database)
    await store.open()
    await store.replaceFromDatabase(initial)
    setDatabase(structuredClone(initial))
    await initializeActiveWorkingSet(DBState.db)
    files.updateBases = new Map()
    try {
        const moduleCase = 'json-risu-module-kept-lineage'
        expect(await importJsonFixture(moduleCase)).toEqual({ kind: 'module' })
        const installedId = DBState.db.modules[0].id
        DBState.db.enabledModules.push(installedId)

        const lorebook = { ...mapped('json-risu-lorebook'), id: v4() }
        expect(await importPrepared(lorebook, 'module-from-lorebook')).toBe(lorebook.id)
        expect(get(nativeFileOperationOutcome)).toMatchObject({ state: 'succeeded', location: { kind: 'module-from-lorebook' } })

        const update = { ...mapped(moduleCase), id: v4(), name: 'Revised synthetic module' }
        const updating = importAsContentUpdate('module', installedId, () => importPrepared(update, 'module'))
        await vi.waitFor(() => expect(contentUpdateDialog.plan).not.toBeNull())
        expect(contentUpdateDialog.target).toBe(installedId)
        chooseContentUpdate('update')
        expect(await updating).toBe(installedId)

        await flushPendingDataLocally('oracle-module-json')
        const persisted = await store.readRoot()
        expect(persisted.value.modules).toHaveLength(2)
        expect(persisted.value.modules).toEqual(expect.arrayContaining([
            expect.objectContaining({ id: installedId, name: update.name, updateLineage: 'author-lineage' }),
            expect.objectContaining(lorebook),
        ]))
        expect(persisted.value.enabledModules).toEqual([installedId])

        const cancelling = importAsContentUpdate('module', installedId, () => importPrepared({ ...update, id: v4() }, 'module'))
        await vi.waitFor(() => expect(contentUpdateDialog.plan).not.toBeNull())
        chooseContentUpdate('cancel')
        expect(await cancelling).toBeNull()

        const priorConfirms = dialogs.confirms
        dialogs.consent = 'no'
        expect(await importJsonFixture('json-risu-module-low-level')).toBeNull()
        expect(dialogs.confirms).toBe(priorConfirms + 1)

        await flushPendingDataLocally('oracle-module-json-cancelled')
        const reopened = createPersistentDataStore()
        await reopened.open()
        const restored = await reopened.readRoot()
        expect(restored.value.modules).toEqual(persisted.value.modules)
        expect(restored.value.enabledModules).toEqual(persisted.value.enabledModules)
    } finally {
        chooseContentUpdate('cancel')
        dialogs.consent = 'yes'
        files.updateBases = undefined
    }
})
