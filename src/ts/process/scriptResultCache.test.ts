import 'fake-indexeddb/auto'
import { beforeAll, expect, it, vi } from 'vitest'

vi.mock('localforage', async () => (await import('../plugins/localforage.testSupport')).localforageModule(new Map()))
// There is no mounted app to run the startup effects.
vi.mock('svelte/internal/client', async original => ({
    ...await original<typeof import('svelte/internal/client')>(), effect_root: () => () => {},
}))

// The first load of the modules takes seconds, which the first test would have to spend. A failed load fails in the test.
beforeAll(() => import('./scripts').then(() => {}, () => {}), 60_000)

// The stores reset the cache while they load, and the script engine imports the stores.
it.each([
    ['the script engine', () => import('./scripts')],
    ['the stores', () => import('../stores.svelte')],
])('loads with %s first', async (_name, load) => {
    vi.resetModules()
    await expect(load()).resolves.toBeDefined()
    const { cacheScript, getScriptCache } = await import('./scriptResultCache')
    const { DisplayReadRecord } = await import('./scriptVariableReads')
    const { ReloadGUIPointer } = await import('../stores.svelte')
    cacheScript('synthetic', 'text', new DisplayReadRecord())
    expect(getScriptCache('synthetic')).toMatchObject({ data: 'text' })
    ReloadGUIPointer.update(value => value + 1)
    expect(getScriptCache('synthetic')).toBeUndefined()
})
