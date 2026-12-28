import { afterEach, describe, expect, it, onTestFinished, vi } from 'vitest'
import { IDBFactory, IDBKeyRange } from 'fake-indexeddb'
import { mkdirSync, writeFileSync } from 'node:fs'

vi.mock('../parser/parser.svelte', async () => (await import('../parser/parser.testSupport')).parserStubModule())
const receiveInvoke = vi.hoisted(() => vi.fn())
vi.mock('@tauri-apps/api/core', async original => ({ ...await original<typeof import('@tauri-apps/api/core')>(), invoke: receiveInvoke }))
vi.mock('../gui/receivedDisplaySettings', () => ({ applyReceivedDisplaySettings: vi.fn(async () => undefined), isThemeExcluded: () => true }))
vi.mock('../plugins/plugins.svelte', async (importOriginal) => ({ ...await importOriginal<typeof import('../plugins/plugins.svelte')>(), requestPluginReloadAfterSync: vi.fn(async () => undefined) }))
import { selectedCharID } from '../stores.svelte'
import type { Database } from './database.svelte'
import type { PersistentDataStore, PersistentUnitMutation } from './persistentDataStore'
import { getDatabase, normalizeDatabaseDefaults, setDatabase } from './database.svelte'
import { createProductionStateAdapter } from './persistentDataRuntime.svelte'
import { createPersistentDataRuntime } from './persistentDataRuntime'
import { IndexedDbPersistentDataStore } from './indexedDbPersistentDataStore'
import { SqlitePersistentDataStore } from './sqlitePersistentDataStore'
import { addAppearancePreset, APPEARANCE_PRESET_FIELDS, createAppearancePreset, moveAppearancePreset, removeAppearancePreset, selectAppearancePreset } from '../gui/appearancePresets'

const support = Object.values(import.meta.glob('./nativeReceive.testSupport.ts', { eager: true }))[0] as any
const waiting = new Set<ReturnType<typeof setTimeout>>()
const clock = {
    setTimeout: (callback: () => void, delay?: number) => {
        const handle = setTimeout(() => { waiting.delete(handle); callback() }, delay)
        waiting.add(handle)
        return handle
    },
    clearTimeout: (handle: unknown) => { waiting.delete(handle as never); clearTimeout(handle as never) },
}
afterEach(() => { for (const handle of waiting) clearTimeout(handle); waiting.clear() })

function random(seed: number) {
    let state = seed >>> 0
    return () => {
        state = (state + 0x6d2b79f5) >>> 0
        let t = state
        t = Math.imul(t ^ (t >>> 15), t | 1)
        t ^= t + Math.imul(t ^ (t >>> 7), t | 61)
        return ((t ^ (t >>> 14)) >>> 0) / 4294967296
    }
}
type Route = 'staged' | 'stored'
const shown = ['customCSS', 'theme', 'sideBarSize'] as const
const set = (key: string[], value: unknown): PersistentUnitMutation => ({ key: JSON.stringify(key), type: 'set', value })
const del = (key: string[]): PersistentUnitMutation => ({ key: JSON.stringify(key), type: 'delete' })
const view = (root: any) => ({
    selected: root.appearancePresetId, note: root.personas?.[0]?.note, ...Object.fromEntries(shown.map(key => [key, root[key]])),
    presets: (root.appearancePresets ?? []).map((preset: any) => [preset.id, preset.name, preset.customCSS, preset.theme, preset.sideBarSize].join('|')),
})

async function run(seed: number, route: Route, pending: boolean) {
    const next = random(seed)
    const pick = <T>(list: readonly T[]) => list[Math.floor(next() * list.length)]
    const initial = normalizeDatabaseDefaults({} as Database)
    initial.botPresets[0].id = 'preset'
    initial.personas[0].id = 'persona'
    const count = pick([0, 1, 2, 3, 3])
    initial.appearancePresets = Array.from({ length: count }, (_, index) => createAppearancePreset(`P${index}`, { id: `p${index}`, customCSS: `.p${index}{}`, theme: '', sideBarSize: index } as never))
    initial.appearancePresetId = count ? Math.floor(next() * count) : 0
    const chosen = initial.appearancePresets[initial.appearancePresetId] as any
    if (chosen) for (const field of APPEARANCE_PRESET_FIELDS) (initial as any)[field] = structuredClone(chosen[field])
    const store = new IndexedDbPersistentDataStore(`review-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange) as PersistentDataStore
    await store.open()
    await store.replaceFromDatabase(initial)
    setDatabase(structuredClone(initial))
    selectedCharID.set(-1)
    const saveFailures: unknown[] = []
    const runtime = createPersistentDataRuntime({
        store, state: createProductionStateAdapter(), prepareDatabase: async (value: Database) => value, clock,
        onLocalSaveFailure: (error: unknown) => { if (error !== null) saveFailures.push(error) },
    } as never)
    await runtime.initializeActiveWorkingSet(getDatabase())
    await runtime.flushPendingDataLocally('settle')
    let serial = 0
    const trace: unknown[] = []
    const local = async () => {
        const db = getDatabase()
        const list = db.appearancePresets ?? []
        const kind = pick(['css', 'css', 'theme', 'name', 'other', 'select', 'move', 'remove', 'add', 'persona'])
        serial += 1
        if (kind === 'css') db.customCSS = `.local${serial}{}`
        else if (kind === 'theme') db.theme = pick(['waifu', 'cardboard', 'aurora'])
        else if (kind === 'name' && list.length) list[Math.floor(next() * list.length)].name = `Local ${serial}`
        else if (kind === 'other' && list.length) {
            const index = Math.floor(next() * list.length)
            if (index !== db.appearancePresetId) list[index].customCSS = `.other${serial}{}`
        } else if (kind === 'select' && list.length) await selectAppearancePreset(db, Math.floor(next() * list.length))
        else if (kind === 'move' && list.length > 1) moveAppearancePreset(db, Math.floor(next() * list.length), Math.floor(next() * (list.length + 1)))
        else if (kind === 'remove' && list.length > 1) await removeAppearancePreset(db, Math.floor(next() * list.length))
        else if (kind === 'add') db.appearancePresets[addAppearancePreset(db, `Added ${serial}`)].id = `l${serial}`
        else if (kind === 'persona') db.personas[0].note = `note ${serial}`
        runtime.markPersistentDataDirty(0)
        return kind
    }
    const receive = async (units: PersistentUnitMutation[], meanwhile?: () => Promise<unknown>) => {
        const keys = units.map(unit => unit.key)
        const apply = async () => {
            const committed = await store.commit({ expectedRevision: (await store.readRoot()).revision, unitMutations: units })
            await meanwhile?.()
            return { ...committed, affectedKeys: keys, heldKeys: [], deferredKeys: [] }
        }
        if (route === 'staged') {
            store.lwwStageReceive = async () => undefined
            store.lwwFinishReceive = async () => undefined
            store.lwwApplyReceive = apply as never
            await runtime.applyLwwReceive({ bindingAuthority: '1', requestId: crypto.randomUUID(), changes: [], progress: { kind: 'server', cursor: '1' }, admittedTimeUpperMs: '100' } as never)
        } else {
            receiveInvoke.mockImplementation(support.nativeReceiveIpc({ revision: async () => (await store.readRoot()).revision, apply }))
            const sqlite = new SqlitePersistentDataStore() as any
            Object.assign(store, { nativeReceive: sqlite.nativeReceive })
            ;(store as any).readNativeReceiveEvidence = async (lease: any) => support.nativeReceiveEvidence(lease.revision)
            ;(store as any).lwwBindingState = async () => ({ targetAuthority: '1' })
            await (runtime as any).applyStoredLwwReceive({ bindingAuthority: '1', requestId: crypto.randomUUID(), incomingKeys: keys })
        }
    }
    const remote = async () => {
        const root = (await store.readRoot()).value as any
        const ids: string[] = (root.appearancePresets ?? []).map((preset: any) => preset.id)
        const kind = pick(['field', 'field', 'delete', 'delete', 'move', 'add', 'split', 'select', 'root', 'empty'])
        serial += 1
        const added = Object.entries(createAppearancePreset(`Remote ${serial}`, { customCSS: `.remote${serial}{}`, theme: 'aurora', sideBarSize: 3 } as never)).filter(([key]) => key !== 'id')
        const meanwhile = pending && next() < 0.5 ? local : undefined
        if (kind === 'field' && ids.length) await receive([set(['appearance-preset', pick(ids), pick(['customCSS', 'name'])], `.remote${serial}{}`)], meanwhile)
        else if (kind === 'delete' && ids.length) {
            const gone = pick(ids)
            await receive([del(['exists', 'appearance-preset', gone]), set(['order', 'appearancePresets'], ids.filter(id => id !== gone))], meanwhile)
        } else if (kind === 'move' && ids.length > 1) await receive([set(['order', 'appearancePresets'], [...ids.slice(1), ids[0]])], meanwhile)
        else if (kind === 'add' || kind === 'split') {
            const id = `r${serial}`
            const exists = [set(['exists', 'appearance-preset', id], true)]
            const rest = [...added.map(([field, value]) => set(['appearance-preset', id, field], value)), set(['order', 'appearancePresets'], [...ids, id])]
            if (kind === 'add') await receive([...exists, ...rest], meanwhile)
            else {
                await receive(exists, meanwhile)
                await receive(rest)
            }
        } else if (kind === 'select' && ids.length) await receive([set(['root', 'appearancePresetId'], pick(ids))], meanwhile)
        else if (kind === 'root') await receive([set(['root', 'customCSS'], `.older${serial}{}`)], meanwhile)
        else if (kind === 'empty' && ids.length) await receive([...ids.map(id => del(['exists', 'appearance-preset', id])), set(['order', 'appearancePresets'], [])], meanwhile)
        else return `${kind}-none`
        return meanwhile ? `${kind}+` : kind
    }
    for (let step = 0; step < 5; step += 1) {
        const entry: Record<string, unknown> = {}
        if (next() < 0.6) entry.local = await local()
        const wait = pending && next() < 0.5
        if (!wait) await runtime.flushPendingDataLocally('local')
        entry.remote = await remote()
        entry.live = view(getDatabase())
        const commit = vi.spyOn(store, 'commit')
        await runtime.flushPendingDataLocally('after')
        if (!pending) entry.echo = commit.mock.calls.flatMap(([input]) => [...(input as any).rootMutations ?? [], ...(input as any).unitMutations ?? []].map((unit: any) => unit.key))
        commit.mockRestore()
        entry.stored = view((await store.readRoot()).value)
        entry.after = view(getDatabase())
        trace.push(entry)
    }
    const live = getDatabase() as any
    const selected = live.appearancePresets?.[live.appearancePresetId]
    const mirrors = !selected || APPEARANCE_PRESET_FIELDS.every(field => JSON.stringify(live[field]) === JSON.stringify(selected[field]))
    const stored = (await store.readRoot()).value as any
    const same = JSON.stringify(view(stored).presets) === JSON.stringify(view(live).presets) && shown.every(key => JSON.stringify(stored[key]) === JSON.stringify(live[key]))
    runtime.dispose?.()
    return { seed, saveFailures: saveFailures.map(String), mirrors, same, pendingRefresh: runtime.pendingWorkingSetRefreshRevision, trace }
}

describe('review: received appearance presets', () => {
    const routes: Route[] = support ? ['staged', 'stored'] : ['staged']
    it.each(routes.flatMap(route => [false, true].map(pending => [route, pending] as const)))('records %s (pending edits %s)', async (route, pending) => {
        onTestFinished(() => { receiveInvoke.mockReset() })
        const results = []
        for (let seed = 1; seed <= 400; seed += 1) {
            try { results.push(await run(seed, route, pending)) } catch (error) { results.push({ seed, error: String((error as Error).stack).slice(0, 600) }) }
        }
        const out = process.env.EXEC_OUT ?? '.'
        mkdirSync(out, { recursive: true })
        writeFileSync(`${out}/review-${process.env.REVIEW_SIDE ?? 'line'}-${route}-${pending ? 'pending' : 'settled'}.json`, JSON.stringify(results))
        expect(results).toHaveLength(400)
    }, 1_200_000)
})
