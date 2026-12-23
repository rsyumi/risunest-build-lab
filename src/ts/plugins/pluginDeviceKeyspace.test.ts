import {
    advancePluginStorageRemoteChanges,
    beginPluginStorageReloadScope,
    beginReceivePluginFences,
    PluginStorageObservation,
    setPluginStorageReloadHandler,
} from './pluginStorageProtection'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import {
    PluginDeviceKeyspace,
    PLUGIN_DEVICE_CACHE_BYTES,
    createBrowserPluginDeviceBackend,
    getPluginDeviceKeyspace,
    invalidatePluginDeviceKeyspaces,
    type PluginDeviceBackend,
    type PluginDeviceMutation,
    type PluginDeviceSpace,
} from './pluginDeviceKeyspace'
import { fenceUnknownPluginDeviceStorageRemoteChanges } from './pluginStorageProtection'
import { SafeLocalPluginStorage } from './pluginSafeClass'
import { deletePluginDataItems, type PluginDataItem } from './pluginDataInventory'
import { pluginDeviceStorage } from './pluginDeviceStorage'

vi.mock('./plugins.svelte', () => ({ pluginStorageStore: { invalidate: vi.fn(), forOwner: vi.fn() } }))
vi.mock('../storage/persistentDataStoreFactory', () => ({ getPersistentDataStore: vi.fn() }))

vi.mock('./pluginDeviceStorage', () => {
    const values = new Map<string, unknown>()
    return {
        pluginDevicePrefix: 'safe_plugin_',
        pluginDeviceStorage: {
            async getItem<T>(key: string): Promise<T | null> {
                return (values.get(key) as T) ?? null
            },
            async setItem<T>(key: string, value: T): Promise<T> {
                values.set(key, value)
                return value
            },
            async removeItem(key: string): Promise<void> {
                values.delete(key)
            },
            async iterate(visit: (value: unknown, key: string) => void): Promise<void> {
                for (const [key, value] of values) visit(value, key)
            },
            async clear(): Promise<void> {
                values.clear()
            },
        },
    }
})

/** A store every owner shares, so a leak between keyspaces would be visible. */
function recordingBackend(
    rows: Array<{ owner: string; space: PluginDeviceSpace; key: string; value: string }> = [],
    options: { complete?: boolean } = {},
) {
    const state = rows.map((row) => ({ ...row }))
    const backend: PluginDeviceBackend = {
        async hydrate(owner: string) {
            const entries = state.filter((row) => row.owner === owner)
            const byteSize = entries.reduce((total, row) => total + row.value.length, 0)
            const complete = options.complete ?? true
            return {
                complete,
                byteSize,
                entries: complete
                    ? entries.map(({ space, key, value }) => ({ space, key, value }))
                    : [],
            }
        },
        async read(owner, space, key) {
            return (
                state.find(
                    (row) => row.owner === owner && row.space === space && row.key === key,
                )?.value ?? null
            )
        },
        async keys(owner, space) {
            return state
                .filter((row) => row.owner === owner && row.space === space)
                .map((row) => row.key)
        },
        async write(owner, mutations: readonly PluginDeviceMutation[]) {
            for (const mutation of mutations) {
                for (let index = state.length - 1; index >= 0; index -= 1) {
                    const row = state[index]
                    if (row.owner !== owner || row.space !== mutation.space) continue
                    if (mutation.type !== 'clear' && row.key !== mutation.key) continue
                    state.splice(index, 1)
                }
                if (mutation.type === 'set') {
                    state.push({
                        owner,
                        space: mutation.space,
                        key: mutation.key,
                        value: mutation.value,
                    })
                }
            }
        },
    }
    return { backend, rows: () => state }
}

describe('plugin device keyspace', () => {
    beforeEach(() => {
        localStorage.clear()
        invalidatePluginDeviceKeyspaces()
    })

    it('deletes device values through inventory and refreshes held and reacquired wrappers', async () => {
        const owner = 'inventory-delete'
        const held = getPluginDeviceKeyspace(owner)
        await held.setItem('json', 'json-value', '{"ok":true}')
        await held.setItem('string', 'string-value', 'text')
        const rows: PluginDataItem[] = (['json', 'string'] as const).map(space => ({
            owner, space, key: `${space}-value`, valueType: space, byteSize: 12, automatic: false,
        }))
        await deletePluginDataItems(rows, 'device')
        for (const wrapper of [held, getPluginDeviceKeyspace(owner)]) {
            await expect(wrapper.getItem('json', 'json-value')).resolves.toBeNull()
            await expect(wrapper.getItem('string', 'string-value')).resolves.toBeNull()
            await expect(wrapper.keys('json')).resolves.toEqual([])
            await expect(wrapper.keys('string')).resolves.toEqual([])
        }
    })

    it('retains durable values after a failed inventory deletion', async () => {
        const owner = 'inventory-failure'
        const held = getPluginDeviceKeyspace(owner)
        await held.setItem('json', 'kept', '42')
        const failure = vi.spyOn(pluginDeviceStorage, 'removeItem').mockRejectedValueOnce(new Error('disk failure'))
        await expect(deletePluginDataItems([{ owner, space: 'json', key: 'kept', valueType: 'json', byteSize: 2, automatic: false }], 'device')).rejects.toThrow('disk failure')
        await expect(held.getItem('json', 'kept')).resolves.toBe('42')
        await expect(held.keys('json')).resolves.toEqual(['kept'])
        failure.mockRestore()
    })

    it('rejects a mixed or mismatched deletion batch before any backend mutation', async () => {
        const owner = 'inventory-scope'
        const held = getPluginDeviceKeyspace(owner)
        await held.setItem('string', 'kept', 'text')
        const row: PluginDataItem = { owner, space: 'string', key: 'kept', valueType: 'string', byteSize: 4, automatic: false }
        await expect(deletePluginDataItems([row], 'library')).rejects.toThrow('scope changed')
        await expect(deletePluginDataItems([row, { ...row, space: undefined }], 'device')).rejects.toThrow('scope changed')
        await expect(held.getItem('string', 'kept')).resolves.toBe('text')
    })

    it('keeps JSON values on the web and rejects every other value before writing', async () => {
        const storage = new SafeLocalPluginStorage('json-contract')
        for (const value of [{ a: 1 }, [1, null], null, 42, 'text']) {
            await storage.setItem('value', value)
            await expect(storage.getItem('value')).resolves.toEqual(value)
        }
        await storage.setItem('undefined', undefined)
        await expect(pluginDeviceStorage.getItem('safe_plugin_["json-contract","json","undefined"]')).resolves.toBe('null')
        await storage.setItem('value', 'kept')
        const cycle: { self?: unknown } = {}; cycle.self = cycle
        const write = vi.spyOn(pluginDeviceStorage, 'setItem')
        for (const value of [new Date(0), new Uint8Array([1, 2]), cycle, 1n, -0, [undefined], new Map()]) {
            await expect(storage.setItem('value', value)).rejects.toThrow(new TypeError('getLocalPluginStorage values that are not JSON are not supported on the web'))
        }
        for (const value of [() => {}, Symbol('unsupported'), { nested: () => {} }]) {
            await expect(storage.setItem('value', value)).rejects.toThrow(new TypeError('getLocalPluginStorage cannot store this value'))
        }
        await expect(storage.getItem('value')).resolves.toBe('kept')
        expect(write).not.toHaveBeenCalled()
        invalidatePluginDeviceKeyspaces('json-contract')
        await expect(storage.getItem('value')).resolves.toBe('kept')
        await expect(storage.keys()).resolves.toEqual(['undefined', 'value'])
        write.mockRestore()
    })

    it('invalidates an already-held shared wrapper', async () => {
        const backend = createBrowserPluginDeviceBackend()
        const keyspace = getPluginDeviceKeyspace('shared-wrapper')
        await keyspace.setItem('string', 'key', 'old')
        await backend.write('shared-wrapper', [{ type: 'set', space: 'string', key: 'key', value: 'received' }])
        invalidatePluginDeviceKeyspaces('shared-wrapper')
        expect(getPluginDeviceKeyspace('shared-wrapper')).toBe(keyspace)
        await expect(keyspace.getItem('string', 'key')).resolves.toBe('received')
    })

    it('does not resurrect a hydration invalidated by native application', async () => {
        const { backend } = recordingBackend([{ owner: 'a', space: 'string', key: 'key', value: 'old' }])
        const old = await backend.hydrate('a')
        let finish!: (value: typeof old) => void
        vi.spyOn(backend, 'hydrate').mockImplementationOnce(() => new Promise(resolve => { finish = resolve }))
        const keyspace = new PluginDeviceKeyspace('a', backend)
        const first = keyspace.getItem('string', 'key')
        keyspace.invalidate()
        await backend.write('a', [{ type: 'set', space: 'string', key: 'key', value: 'received' }])
        await expect(keyspace.getItem('string', 'key')).resolves.toBe('received')
        finish(old)
        await expect(first).resolves.toBe('received')
        await expect(keyspace.getItem('string', 'key')).resolves.toBe('received')
    })

    it('discards a new hydration if an older in-flight write commits afterwards', async () => {
        const { backend } = recordingBackend([{ owner: 'a', space: 'string', key: 'key', value: 'old' }])
        const write = backend.write.bind(backend)
        let finish!: () => void
        const gate = new Promise<void>(resolve => { finish = resolve })
        const writes = vi.spyOn(backend, 'write').mockImplementationOnce(async (owner, mutations) => {
            await gate
            await write(owner, mutations)
        })
        const keyspace = new PluginDeviceKeyspace('a', backend)
        const pending = keyspace.setItem('string', 'key', 'new')
        await vi.waitFor(() => expect(writes).toHaveBeenCalledOnce())
        keyspace.invalidate()
        await expect(keyspace.getItem('string', 'key')).resolves.toBe('old')
        finish()
        await pending
        await expect(keyspace.getItem('string', 'key')).resolves.toBe('new')
    })

    it('does not let a late write acknowledgement overwrite a newer cached value', async () => {
        const { backend } = recordingBackend()
        const write = backend.write.bind(backend)
        let finish!: () => void
        const gate = new Promise<void>(resolve => { finish = resolve })
        const writes = vi.spyOn(backend, 'write').mockImplementationOnce(async (owner, mutations) => {
            await write(owner, mutations)
            await gate
        })
        const keyspace = new PluginDeviceKeyspace('a', backend)
        const older = keyspace.setItem('string', 'key', 'old')
        await vi.waitFor(() => expect(writes).toHaveBeenCalledOnce())
        await keyspace.setItem('string', 'key', 'new')
        finish()
        await older
        await expect(keyspace.getItem('string', 'key')).resolves.toBe('new')
    })

    it.each(['set', 'delete', 'clear'] as const)('refreshes the cache after a committed %s loses its acknowledgement', async (operation) => {
        const { backend } = recordingBackend([{ owner: 'a', space: 'string', key: 'key', value: 'old' }])
        const write = backend.write.bind(backend)
        const keyspace = new PluginDeviceKeyspace('a', backend)
        await expect(keyspace.getItem('string', 'key')).resolves.toBe('old')
        vi.spyOn(backend, 'write').mockImplementationOnce(async (owner, mutations) => {
            await write(owner, mutations)
            throw new Error('write acknowledgement lost')
        })

        const pending = operation === 'set'
            ? keyspace.setItem('string', 'key', 'new')
            : operation === 'delete'
                ? keyspace.removeItem('string', 'key')
                : keyspace.clear('string')
        await expect(pending).rejects.toThrow('write acknowledgement lost')
        await expect(keyspace.getItem('string', 'key')).resolves.toBe(operation === 'set' ? 'new' : null)
        await expect(keyspace.keys('string')).resolves.toEqual(operation === 'set' ? ['key'] : [])
    })

    it('keeps recent values within the cache budget without hiding evicted keys', async () => {
        const { backend } = recordingBackend()
        const reads = vi.spyOn(backend, 'read')
        const hydrations = vi.spyOn(backend, 'hydrate')
        const keyspace = new PluginDeviceKeyspace('a', backend)
        const value = 'x'.repeat(PLUGIN_DEVICE_CACHE_BYTES / 4)
        for (const key of ['one', 'two', 'three']) await keyspace.setItem('string', key, value)
        await expect(keyspace.getItem('string', 'three')).resolves.toBe(value)
        expect(reads).not.toHaveBeenCalled()
        expect(hydrations).toHaveBeenCalledOnce()
        await expect(keyspace.keys('string')).resolves.toEqual(['one', 'three', 'two'])
        await expect(keyspace.getItem('string', 'one')).resolves.toBe(value)
        await expect(keyspace.getItem('string', 'two')).resolves.toBe(value)
        expect(reads).toHaveBeenCalledTimes(2)
        // One oversized value must not evict a different small setting.
        await keyspace.setItem('json', 'settings', '{"enabled":true}')
        await keyspace.setItem('string', 'large', 'x'.repeat(PLUGIN_DEVICE_CACHE_BYTES))
        await expect(keyspace.getItem('json', 'settings')).resolves.toBe('{"enabled":true}')
        await expect(keyspace.getItem('string', 'two')).resolves.toBe(value)
        expect(reads).toHaveBeenCalledTimes(2)
        await expect(keyspace.keys('string')).resolves.toEqual(['large', 'one', 'three', 'two'])
        await expect(keyspace.getItem('string', 'large')).resolves.toHaveLength(PLUGIN_DEVICE_CACHE_BYTES)
        // Room for a newer value comes from the oldest values of either space,
        // only as much as it needs.
        await keyspace.setItem('json', 'archive', value)
        await keyspace.setItem('string', 'recent', 'kept')
        await expect(keyspace.getItem('json', 'settings')).resolves.toBe('{"enabled":true}')
        await keyspace.setItem('json', 'later', value)
        await expect(keyspace.getItem('string', 'recent')).resolves.toBe('kept')
        expect(reads).toHaveBeenCalledTimes(3)

        // A whole keyspace under the native limit can still pass the cache budget.
        const hydrated = recordingBackend(['one', 'three', 'two'].map(key => ({ owner: 'b', space: 'string' as const, key, value })))
        const hydratedReads = vi.spyOn(hydrated.backend, 'read')
        const loaded = new PluginDeviceKeyspace('b', hydrated.backend)
        await expect(loaded.getItem('string', 'two')).resolves.toBe(value)
        expect(hydratedReads).not.toHaveBeenCalled()
        await expect(loaded.getItem('string', 'one')).resolves.toBe(value)
        expect(hydratedReads).toHaveBeenCalledOnce()
        await expect(loaded.keys('string')).resolves.toEqual(['one', 'three', 'two'])
    })

    it('does not accumulate replacement costs for the same cached key', async () => {
        const { backend } = recordingBackend()
        const reads = vi.spyOn(backend, 'read')
        const keyspace = new PluginDeviceKeyspace('a', backend)
        const value = 'x'.repeat(PLUGIN_DEVICE_CACHE_BYTES / 8)
        for (let index = 0; index < 8; index += 1) await keyspace.setItem('string', 'key', value)
        await expect(keyspace.getItem('string', 'key')).resolves.toBe(value)
        expect(reads).not.toHaveBeenCalled()
        const large = 'y'.repeat(PLUGIN_DEVICE_CACHE_BYTES)
        await keyspace.setItem('string', 'key', large)
        await expect(keyspace.getItem('string', 'key')).resolves.toBe(large)
        await expect(keyspace.keys('string')).resolves.toEqual(['key'])
    })

    it('answers for one owner and one space only', async () => {
        const { backend, rows } = recordingBackend([
            { owner: 'plugin-a', space: 'string', key: 'shared', value: 'a string' },
            { owner: 'plugin-b', space: 'string', key: 'shared', value: 'b string' },
            { owner: 'plugin-a', space: 'json', key: 'shared', value: '"a json"' },
        ])
        const a = new PluginDeviceKeyspace('plugin-a', backend)
        const b = new PluginDeviceKeyspace('plugin-b', backend)

        await expect(a.getItem('string', 'shared')).resolves.toBe('a string')
        await expect(a.getItem('json', 'shared')).resolves.toBe('"a json"')
        await expect(a.keys('string')).resolves.toEqual(['shared'])

        await a.clear('string')
        await expect(a.getItem('string', 'shared')).resolves.toBeNull()
        await expect(a.getItem('json', 'shared')).resolves.toBe('"a json"')
        await expect(b.getItem('string', 'shared')).resolves.toBe('b string')
        expect(rows().map((row) => `${row.owner}/${row.space}`)).toEqual([
            'plugin-b/string',
            'plugin-a/json',
        ])
    })

    /** Invariant 12, for the device file. */
    it('settles a write only once the store has kept it', async () => {
        let release: (() => void) | null = null
        const gate = new Promise<void>((resolve) => {
            release = resolve
        })
        const { backend, rows } = recordingBackend()
        const gated: PluginDeviceBackend = {
            ...backend,
            async write(owner, mutations) {
                await gate
                await backend.write(owner, mutations)
            },
        }
        const keyspace = new PluginDeviceKeyspace('plugin-a', gated)

        let settled = false
        const write = keyspace.setItem('string', 'token', 'value').then(() => {
            settled = true
        })
        await Promise.resolve()
        await Promise.resolve()
        await Promise.resolve()
        expect(settled).toBe(false)
        expect(rows()).toEqual([])

        release?.()
        await write
        expect(settled).toBe(true)
        await expect(keyspace.getItem('string', 'token')).resolves.toBe('value')
    })

    it('loads uncached keys on demand past the hydration limit and keeps small values', async () => {
        const { backend } = recordingBackend(
            [
                { owner: 'plugin-a', space: 'string', key: 'one', value: 'first' },
                { owner: 'plugin-a', space: 'string', key: 'two', value: 'second' },
            ],
            { complete: false },
        )
        const reads = vi.spyOn(backend, 'read')
        const keyspace = new PluginDeviceKeyspace('plugin-a', backend)

        await expect(keyspace.getItem('string', 'one')).resolves.toBe('first')
        await expect(keyspace.getItem('string', 'one')).resolves.toBe('first')
        await expect(keyspace.keys('string')).resolves.toEqual(['one', 'two'])
        expect(reads).toHaveBeenCalledTimes(1)

        await keyspace.setItem('string', 'three', 'third')
        await expect(keyspace.getItem('string', 'three')).resolves.toBe('third')
        expect(reads).toHaveBeenCalledTimes(1)
        await expect(keyspace.getItem('string', 'two')).resolves.toBe('second')
        await expect(keyspace.getItem('string', 'missing')).resolves.toBeNull()
        expect(reads).toHaveBeenCalledTimes(3)
        await expect(keyspace.keys('string')).resolves.toEqual(['one', 'three', 'two'])
    })

    it.each(['later write', 'remote change', 'pending write'] as const)('does not cache a partial read that a %s overtakes', async action => {
        const owner = `partial-read-${action}`
        const { backend, rows } = recordingBackend([{ owner, space: 'json', key: 'settings', value: 'old' }], { complete: false })
        const read = backend.read.bind(backend), write = backend.write.bind(backend)
        let readStarted!: () => void, releaseRead!: () => void, writeStarted!: () => void, releaseWrite!: () => void
        const reading = new Promise<void>(resolve => { readStarted = resolve })
        const readGate = new Promise<void>(resolve => { releaseRead = resolve })
        const writing = new Promise<void>(resolve => { writeStarted = resolve })
        const writeGate = new Promise<void>(resolve => { releaseWrite = resolve })
        backend.read = async (...args) => {
            const value = await read(...args)
            readStarted(); await readGate
            return value
        }
        backend.write = async (...args) => {
            if (action === 'pending write') { writeStarted(); await writeGate }
            return await write(...args)
        }
        const keyspace = new PluginDeviceKeyspace(owner, backend)
        try {
            await keyspace.keys('json')
            const written = action === 'pending write' ? keyspace.setItem('json', 'settings', 'new') : null
            if (written) await writing
            const pending = keyspace.getItem('json', 'settings')
            await reading
            if (action === 'later write') await keyspace.setItem('json', 'settings', 'new')
            if (action === 'remote change') {
                rows()[0].value = 'new'
                keyspace.invalidate()
                await keyspace.keys('json')
            }
            if (written) { releaseWrite(); await written }
            releaseRead()
            expect(await pending).toBe('old')
            expect(await keyspace.getItem('json', 'settings')).toBe('new')
        } finally { keyspace.dispose() }
    })

    it('keeps the browser backend inside the same owner and space boundary', async () => {
        const backend = createBrowserPluginDeviceBackend()
        const a = new PluginDeviceKeyspace('plugin-a', backend)
        const b = new PluginDeviceKeyspace('plugin-b', backend)

        await a.setItem('string', 'shared', 'a value')
        await b.setItem('string', 'shared', 'b value')
        await a.setItem('json', 'shared', '{"kept":true}')

        await expect(a.getItem('string', 'shared')).resolves.toBe('a value')
        await expect(b.getItem('string', 'shared')).resolves.toBe('b value')
        await a.clear('string')
        await expect(a.getItem('string', 'shared')).resolves.toBeNull()
        await expect(a.getItem('json', 'shared')).resolves.toBe('{"kept":true}')
        await expect(b.getItem('string', 'shared')).resolves.toBe('b value')
    })
})


describe('native plugin device observations', () => {
    it('keeps small JSON settings cached in an incomplete keyspace without hiding other keys or remote changes', async () => {
        const owner = 'partial-cached-observations'
        const { backend, rows } = recordingBackend([
            { owner, space: 'json', key: 'settings', value: '{"enabled":true}' },
            { owner, space: 'json', key: 'history', value: '"long"' },
        ], { complete: false })
        let sequence = 'epoch:0', available = true
        const read = backend.read.bind(backend)
        backend.sequence = async () => { if (!available) throw new Error('Unexpected native query'); return sequence }
        backend.read = async (...args) => { if (!available) throw new Error('Unexpected native read'); return read(...args) }
        const write = backend.write.bind(backend)
        backend.write = async (owner, mutations, observations) => {
            if (observations?.some(value => value.sequence !== sequence)) throw new Error('PLUGIN_STORAGE_STALE')
            await write(owner, mutations)
            return mutations.flatMap(value => value.type === 'clear' ? [] : [{ space: value.space, key: value.key, sequence }])
        }
        const keyspace = new PluginDeviceKeyspace(owner, backend)
        const storage = new SafeLocalPluginStorage(owner, keyspace)
        try {
            expect(await storage.getItem('settings')).toEqual({ enabled: true })
            available = false
            expect(await storage.getItem('settings')).toEqual({ enabled: true })
            expect(await storage.keys()).toEqual(['history', 'settings'])
            available = true
            rows()[0].value = '{"enabled":false}'; sequence = 'epoch:1'
            await expect(storage.setItem('settings', { enabled: 'stale' })).rejects.toThrow('PLUGIN_STORAGE_STALE')
            advancePluginStorageRemoteChanges([JSON.stringify(['plugin-local', owner, 'json', 'settings'])])
            expect(await storage.getItem('settings')).toEqual({ enabled: false })
            await storage.setItem('settings', { enabled: 'fresh' })
            available = false
            expect(await storage.getItem('settings')).toEqual({ enabled: 'fresh' })
        } finally { keyspace.dispose() }
    })

    it('reuses hydrated values with their original tokens until invalidated, without read IPC', async () => {
        const owner = 'native-cached-observations'
        const { backend, rows } = recordingBackend([{ owner, space: 'json', key: 'settings', value: 'old' }])
        let sequence = 'epoch:0'
        backend.sequence = vi.fn(async () => sequence)
        const hydrate = backend.hydrate.bind(backend)
        backend.hydrate = async owner => {
            const loaded = await hydrate(owner)
            return { ...loaded, entries: loaded.entries.map(entry => ({ ...entry, sequence })) }
        }
        const reads = vi.spyOn(backend, 'read')
        const write = backend.write.bind(backend)
        backend.write = async (owner, mutations, observations) => {
            if (observations?.some(value => value.sequence !== sequence)) throw new Error('PLUGIN_STORAGE_STALE')
            await write(owner, mutations)
            return mutations.flatMap(value => value.type === 'clear' ? [] : [{ space: value.space, key: value.key, sequence }])
        }
        const storage = new PluginDeviceKeyspace(owner, backend)
        const reload = vi.fn(); setPluginStorageReloadHandler(reload)
        await storage.keys('json')
        advancePluginStorageRemoteChanges([JSON.stringify(['plugin-local', owner, 'json', 'settings'])])
        expect(reload).not.toHaveBeenCalled()
        await expect(storage.getItem('json', 'settings')).resolves.toBe('old')
        rows()[0].value = 'remote'; sequence = 'epoch:1'
        // The native commit can precede its renderer notification.
        await expect(storage.getItem('json', 'settings')).resolves.toBe('old')
        expect(reads).not.toHaveBeenCalled()
        expect(backend.sequence).not.toHaveBeenCalled()
        await expect(storage.setItem('json', 'settings', 'stale')).rejects.toThrow('PLUGIN_STORAGE_STALE')
        expect(rows()[0].value).toBe('remote')
        const { step, release } = beginReceivePluginFences({})
        const fence = { keys: [JSON.stringify(['plugin-local', owner, 'json', 'settings'])], unknownDevice: false, unknownLibrary: false }
        try {
            step(fence)
            await expect(storage.getItem('json', 'settings')).resolves.toBe('remote')
            rows()[0].value = 'second remote'; sequence = 'epoch:2'
            step(fence)
            await expect(storage.getItem('json', 'settings')).resolves.toBe('second remote')
            expect(reload).not.toHaveBeenCalled()
            release()
            expect(reload).toHaveBeenCalledOnce()
            await storage.setItem('json', 'settings', 'fresh')
            await expect(storage.getItem('json', 'settings')).resolves.toBe('fresh')
            expect(reads).not.toHaveBeenCalled()
            expect(backend.sequence).not.toHaveBeenCalled()
        } finally {
            release()
            storage.dispose()
            setPluginStorageReloadHandler(() => {})
        }
    })
    it('captures before reading, keeps enumeration blind, and forwards stale tokens to the transaction', async () => {
        const owner = 'conditional-wrapper'
        const { backend, rows } = recordingBackend([{ owner, space: 'json', key: 'settings', value: 'old' }])
        let sequence = 'epoch:0'
        backend.sequence = async () => sequence
        const write = vi.spyOn(backend, 'write')
        const storage = new PluginDeviceKeyspace(owner, backend)
        const reload = vi.fn(); setPluginStorageReloadHandler(reload)
        await storage.keys('json')
        await storage.setItem('json', 'blind', 'accepted')
        expect(write.mock.calls[0][2]).toEqual([])
        await expect(storage.getItem('json', 'settings')).resolves.toBe('old')
        rows()[0].value = 'remote'; sequence = 'epoch:1'
        advancePluginStorageRemoteChanges([JSON.stringify(['plugin-local', owner, 'json', 'settings'])])
        write.mockRejectedValueOnce({ code: 'PLUGIN_STORAGE_STALE' })
        await expect(storage.setItem('json', 'settings', 'stale')).rejects.toThrow('PLUGIN_STORAGE_STALE')
        expect(write.mock.calls.at(-1)?.[2]).toEqual([{ space: 'json', key: 'settings', sequence: 'epoch:0' }])
        await expect(storage.getItem('json', 'settings')).resolves.toBe('remote')
        await storage.setItem('json', 'settings', 'fresh')
        expect(write.mock.calls.at(-1)?.[2]).toEqual([{ space: 'json', key: 'settings', sequence: 'epoch:1' }])
        expect(rows().find(row => row.key === 'settings')?.value).toBe('fresh')
        expect(reload).toHaveBeenCalledOnce()
        storage.dispose()
    })

    it('reports stale observed writes while receive still blocks device commits', async () => {
        const owner = 'receiving-device-storage'
        const { backend, rows } = recordingBackend([{ owner, space: 'json', key: 'settings', value: 'old' }])
        const busy = { code: 'commit-busy' }
        let sequence = 'epoch:0'
        let readable = true
        backend.sequence = async (_, space, key) => {
            if (!readable) throw new Error('sequence unavailable')
            return space === 'json' && key === 'settings' ? sequence : 'epoch:0'
        }
        backend.write = async () => { throw busy }
        const storage = new PluginDeviceKeyspace(owner, backend)
        const fences = beginReceivePluginFences({})
        try {
            await storage.getItem('json', 'unchanged')
            await expect(storage.getItem('json', 'settings')).resolves.toBe('old')
            rows()[0].value = 'remote'
            sequence = 'epoch:1'
            fences.step({ keys: [JSON.stringify(['plugin-local', owner, 'json', 'settings'])], unknownDevice: false, unknownLibrary: false })
            await expect(storage.setItem('json', 'settings', 'stale')).rejects.toThrow('PLUGIN_STORAGE_STALE')
            await expect(storage.removeItem('json', 'settings')).rejects.toThrow('PLUGIN_STORAGE_STALE')
            await expect(storage.clear('json')).rejects.toThrow('PLUGIN_STORAGE_STALE')
            await expect(storage.setItem('json', 'unchanged', 'fresh')).rejects.toBe(busy)
            await expect(storage.clear('string')).rejects.toBe(busy)
            readable = false
            await expect(storage.removeItem('json', 'settings')).rejects.toBe(busy)
            readable = true
            await expect(storage.getItem('json', 'settings')).resolves.toBe('remote')
            await expect(storage.setItem('json', 'settings', 'fresh')).rejects.toBe(busy)
            expect(rows()[0].value).toBe('remote')
        } finally {
            fences.release()
            storage.dispose()
        }
    })

    it('reloads a written-only key when a receive precedes the write IPC response', async () => {
        const owner = 'write-ipc-race'
        const { backend, rows } = recordingBackend()
        let sequence = 'epoch:0'
        backend.sequence = async () => sequence
        const write = backend.write.bind(backend)
        let respond!: () => void
        const response = new Promise<void>(resolve => { respond = resolve })
        backend.write = async (...args) => {
            await write(...args)
            const committed = sequence
            await response
            return [{ space: 'json', key: 'settings', sequence: committed }]
        }
        const storage = new PluginDeviceKeyspace(owner, backend)
        const reload = vi.fn(); setPluginStorageReloadHandler(reload)
        const release = beginPluginStorageReloadScope()
        try {
            const writing = storage.setItem('json', 'settings', 'local')
            await vi.waitFor(() => expect(rows()).toHaveLength(1))
            rows()[0].value = 'remote'; sequence = 'epoch:1'
            rows().push({ owner, space: 'json', key: 'added', value: 'new' })
            advancePluginStorageRemoteChanges([JSON.stringify(['plugin-local', owner, 'json', 'settings']), JSON.stringify(['plugin-local', owner, 'json', 'added'])])
            respond(); await writing
            expect(reload).not.toHaveBeenCalled()
            await expect(storage.getItem('json', 'settings')).resolves.toBe('remote')
            await expect(storage.keys('json')).resolves.toEqual(['added', 'settings'])
            release()
            expect(reload).toHaveBeenCalledOnce()
        } finally {
            release()
            storage.dispose()
            setPluginStorageReloadHandler(() => {})
        }
    })
})


it('reloads device-only observations once after unknown remote changes and refreshes all live caches', async () => {
    const owner = 'unknown-device-observed'
    const { backend, rows } = recordingBackend([
        { owner, space: 'json', key: 'settings', value: 'old observed' },
        { owner: 'unknown-device-blind', space: 'json', key: 'settings', value: 'old blind' },
    ])
    backend.sequence = async () => 'epoch:0'
    const observed = new PluginDeviceKeyspace(owner, backend)
    const blind = new PluginDeviceKeyspace('unknown-device-blind', backend)
    const reload = vi.fn()
    setPluginStorageReloadHandler(reload)
    const library = new PluginStorageObservation(owner)
    library.observe('settings')
    const { step, release } = beginReceivePluginFences({})
    try {
        await expect(observed.getItem('json', 'settings')).resolves.toBe('old observed')
        await expect(blind.keys('json')).resolves.toEqual(['settings'])
        invalidatePluginDeviceKeyspaces(owner)
        expect(reload).not.toHaveBeenCalled()
        rows()[0].value = 'new observed'
        rows()[1].value = 'new blind'
        step({ keys: [], unknownLibrary: false, unknownDevice: true })
        step({ keys: [], unknownLibrary: false, unknownDevice: true })
        expect(() => library.prepareWrite([{ type: 'clear', owner }]).validate()).not.toThrow()
        expect(reload).not.toHaveBeenCalled()
        await expect(observed.getItem('json', 'settings')).resolves.toBe('new observed')
        await expect(blind.getItem('json', 'settings')).resolves.toBe('new blind')
        release()
        expect(reload).toHaveBeenCalledOnce()
    } finally {
        release()
        observed.dispose()
        blind.dispose()
        library.dispose()
        setPluginStorageReloadHandler(() => {})
    }
})

it.each([false, true])('ignores a pending device sequence check after disposal (failure %s)', async failure => {
    const owner = 'device-disposed-during-check'
    const { backend } = recordingBackend()
    const fences = beginReceivePluginFences({})
    const reload = vi.fn()
    setPluginStorageReloadHandler(reload)
    const storage = new PluginDeviceKeyspace(owner, backend)
    backend.sequence = async () => {
        fences.step({ keys: [], unknownLibrary: false, unknownDevice: true })
        backend.sequence = async () => {
            storage.dispose()
            if (failure) throw new Error('connection lost')
            return 'epoch:1'
        }
        return 'epoch:0'
    }
    try {
        await expect(storage.getItem('json', 'settings')).resolves.toBeNull()
        fences.release()
        expect(reload).not.toHaveBeenCalled()
    } finally {
        fences.release()
        storage.dispose()
        setPluginStorageReloadHandler(() => {})
    }
})

it('invalidates unknown remote device changes without reloading enumerated or disposed observations', async () => {
    const owner = 'unknown-device-unobserved'
    const { backend, rows } = recordingBackend([{ owner, space: 'json', key: 'settings', value: 'old' }])
    backend.sequence = async () => 'epoch:0'
    const enumerated = new PluginDeviceKeyspace(owner, backend)
    const disposed = new PluginDeviceKeyspace(owner, backend)
    const reload = vi.fn()
    setPluginStorageReloadHandler(reload)
    try {
        await expect(enumerated.keys('json')).resolves.toEqual(['settings'])
        await disposed.getItem('json', 'settings')
        disposed.dispose()
        rows()[0].value = 'remote'
        fenceUnknownPluginDeviceStorageRemoteChanges()
        expect(reload).not.toHaveBeenCalled()
        await expect(enumerated.getItem('json', 'settings')).resolves.toBe('remote')
    } finally {
        enumerated.dispose()
        disposed.dispose()
        setPluginStorageReloadHandler(() => {})
    }
})
