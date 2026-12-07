import { afterEach, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'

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
vi.mock('../../src/ts/process/luaRuntime', async (original) => (await import('./happyDomLuaRuntime')).luaRuntimeWithNodeLoader(original))

import { getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { prepareNativePersistenceValue } from '../../src/ts/storage/nativePersistenceValue'
import { withCommitAssetExtensions } from '../../src/ts/storage/assetTuples'
import type { WorkingSetCommit } from '../../src/ts/storage/persistentDataStore'
import { luaAssetResponse } from './happyDomLuaRuntime'
import { databaseFor, installCase, storedConversation, storedRecords, writeFreshCapture, type Base } from './openaiOracleSupport'

const fixtures = JSON.parse(readFileSync(resolve('tests/fixtures/native-generation/ollama-text.json'), 'utf8')) as Base

afterEach(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
})

// The store writes of one real TS send, each commit as the envelope the native commit command decodes. The comparison
// replays them on a sync-bound native store, which turns them into units and outbox rows as the app does.
it('captures the store commits of a real TypeScript Ollama send for the sync-bound native comparison', async () => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    const runtime = await installCase(databaseFor(fixtures, {}), 'sync-bound', () => {
        startup.ready = true
        for (const activate of startup.roots.splice(0)) activate()
    })
    const records = await storedRecords()
    const database = { ...records.root, botPresets: [records.preset], characters: [records.character] }
    const store = getPersistentDataStore()
    const commits: unknown[] = []
    const otherWrites: string[] = []
    const commit = store.commit.bind(store)
    vi.spyOn(store, 'commit').mockImplementation(async (input: WorkingSetCommit) => {
        const { assetAliases = [], ...rest } = input
        commits.push(JSON.parse(JSON.stringify(prepareNativePersistenceValue({ commit: withCommitAssetExtensions(rest), assetAliases }))))
        return commit(input)
    })
    for (const name of ['commitAssetAlias', 'deleteAssetAlias', 'replaceFromDatabase', 'stageDatabaseReplacement', 'archiveCharacter', 'restoreCharacter'] as const) {
        const write = store[name] as ((...args: unknown[]) => unknown) | undefined
        if (!write) continue
        vi.spyOn(store as unknown as Record<string, (...args: unknown[]) => unknown>, name).mockImplementation((...args) => {
            otherWrites.push(name)
            return write.apply(store, args)
        })
    }
    let requests = 0
    vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const luaAsset = luaAssetResponse(input)
        if (luaAsset) return luaAsset
        expect(String(input)).toBe('http://synthetic-ollama.invalid:80/api/chat')
        expect(init?.method).toBe('POST')
        requests += 1
        return new Response(JSON.stringify({ done: true, message: { role: 'assistant', content: 'Synthetic bound response.' } }), {
            status: 200, headers: { 'Content-Type': 'application/json' },
        })
    }))
    resetScriptCache()
    const started = Date.now()
    expect(await sendChat({ historyLimit: false })).toBe(true)
    await runtime.flushPendingDataLocally('sync-bound-result')
    const ended = Date.now()
    expect(requests).toBe(1)
    expect(otherWrites).toEqual([])
    expect(commits.length).toBeGreaterThan(0)
    expect((await storedConversation()).message.at(-1)?.data).toBe('Synthetic bound response.')
    writeFreshCapture('RISUNEST_OLLAMA_SYNC_BOUND_ORACLE', { schema: 1, database, commits, window: { started, ended } })
}, 120000)
