import { afterAll, afterEach, expect, it, vi } from 'vitest'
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
import type { PersistentDataStore, WorkingSetCommit } from '../../src/ts/storage/persistentDataStore'
import { luaAssetResponse } from './happyDomLuaRuntime'
import { databaseFor, installCase, storedConversation, storedRecords, writeFreshCapture, type Base } from './openaiOracleSupport'

const fixtures = JSON.parse(readFileSync(resolve('tests/fixtures/native-generation/ollama-text.json'), 'utf8')) as Base

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.unstubAllGlobals()
})

afterEach(() => {
    vi.restoreAllMocks()
})

const LAST_MEMORY = JSON.stringify(['conversation', 'character', 'conversation', 'lastMemory'])
const REMOTE_MEMORY = 'Synthetic remote memory'

// The store writes of one real TS send, each commit as the envelope the native commit command decodes. The comparison
// replays them on a sync-bound native store, which turns them into units and outbox rows as the app does. With
// `receive`, a remote `lastMemory` arrives while the provider request is open; the native store would apply it at
// once (it is not a `messages` unit), so the stub applies it and the capture marks where it landed among the commits.
async function captureSend(label: string, receive: boolean) {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    const runtime = await installCase(databaseFor(fixtures, {}), label, () => {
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
    const native = store as PersistentDataStore
    let received = 0
    const applyRemoteMemory = async () => {
        native.lwwStageReceive = async () => undefined
        native.lwwApplyReceive = async (request) => {
            expect(request.generating).toEqual([expect.objectContaining({ characterId: 'character', conversationId: 'conversation' })])
            commits.push({ receive: { key: LAST_MEMORY, value: REMOTE_MEMORY } })
            const result = await commit({ expectedRevision: runtime.revision, unitMutations: [{ type: 'set', key: LAST_MEMORY, value: REMOTE_MEMORY }] })
            return { ...result, affectedKeys: [LAST_MEMORY], heldKeys: [], deferredKeys: [] }
        }
        native.lwwFinishReceive = async () => undefined
        try {
            const bytes = btoa(JSON.stringify(REMOTE_MEMORY)).replaceAll('+', '-').replaceAll('/', '_').replace(/=+$/, '')
            const value = { kind: 'inline' as const, bytes }
            await runtime.applyLwwReceive({ bindingAuthority: 'identity', requestId: crypto.randomUUID(), progress: { kind: 'server', cursor: '1' },
                changes: [{ key: LAST_MEMORY, stamp: { physicalMs: '1', logical: '0', writerId: 'remote' }, value }], admittedTimeUpperMs: '100' })
            received += 1
        } finally {
            delete native.lwwStageReceive
            delete native.lwwApplyReceive
            delete native.lwwFinishReceive
        }
    }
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
        if (receive) await applyRemoteMemory()
        return new Response(JSON.stringify({ done: true, message: { role: 'assistant', content: 'Synthetic bound response.' } }), {
            status: 200, headers: { 'Content-Type': 'application/json' },
        })
    }))
    resetScriptCache()
    const started = Date.now()
    expect(await sendChat({ historyLimit: false })).toBe(true)
    await runtime.flushPendingDataLocally(`${label}-result`)
    const ended = Date.now()
    expect(requests).toBe(1)
    expect(received).toBe(receive ? 1 : 0)
    expect(otherWrites).toEqual([])
    expect(commits.length).toBeGreaterThan(0)
    const stored = await storedConversation()
    expect(stored.message.at(-1)?.data).toBe('Synthetic bound response.')
    return { schema: 1, database, commits, window: { started, ended }, storedLastMemory: stored.lastMemory }
}

it('captures the store commits of a real TypeScript Ollama send for the sync-bound native comparison', async () => {
    writeFreshCapture('RISUNEST_OLLAMA_SYNC_BOUND_ORACLE', await captureSend('sync-bound', false))
}, 120000)

it('captures a sync-bound TypeScript Ollama send that receives a remote lastMemory while its request is open', async () => {
    const capture = await captureSend('sync-bound-receive', true)
    expect(capture.commits.filter(entry => Object.hasOwn(entry as object, 'receive'))).toHaveLength(1)
    writeFreshCapture('RISUNEST_OLLAMA_SYNC_BOUND_RECEIVE_ORACLE', capture)
}, 120000)
