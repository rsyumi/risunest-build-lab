import { afterAll, beforeAll, expect, it, vi } from 'vitest'
import { bootChatInteractionApp, interactionCharacterId } from '../ChatScreens/chatInteractionApp.testSupport'

const host = vi.hoisted(() => ({ native: false, invoke: vi.fn() }))
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule(() => ({
    runtime: host.native ? 'tauri' : 'web', os: 'windows',
})))
vi.mock('@tauri-apps/api/core', async original => ({ ...await original<typeof import('@tauri-apps/api/core')>(), invoke: host.invoke }))
vi.mock('@tauri-apps/plugin-dialog', async original => ({ ...await original<typeof import('@tauri-apps/plugin-dialog')>(), open: async () => ['selected/theme.CSS'] }))
vi.mock('@tauri-apps/api/path', async original => ({ ...await original<typeof import('@tauri-apps/api/path')>(), basename: async (path: string) => path.split('/').at(-1)! }))

const other = 'other-gallery-owner'
let app: Awaited<ReturnType<typeof bootChatInteractionApp>>
let Gallery: typeof import('./AssetGallery.svelte').default
beforeAll(async () => {
    // Keep the synthetic IndexedDB library and install the production native asset writer on it.
    app = await bootChatInteractionApp({ realChat: true, messageCount: 1, extraCharacters: [{ characterId: other, conversationId: 'other-chat' }] })
    Gallery = (await import('./AssetGallery.svelte')).default
    host.native = true
    await (await import('src/ts/storage/persistentStorageRuntime')).initializePersistentStorage()
}, 180_000)
afterAll(() => {
    host.native = false
    app?.restore()
    vi.restoreAllMocks()
})

it('adds a pending native upload to the original gallery section and character after navigation', async () => {
    const { galleryText } = await import('src/ts/gallery/strings')
    const { objectPhysicalKey } = await import('src/ts/storage/payloadCas')
    const { deferred } = await import('src/ts/storage/saveCoordinator.testSupport')
    const started = deferred<unknown>()
    const finish = deferred<void>()
    const contentHash = 'b'.repeat(64)
    const key = `assets/${contentHash}.CSS`
    host.invoke.mockImplementation(async (command: string, args: unknown) => {
        if (command === 'asset_cas_job_begin') return 'gallery-write'
        if (command === 'asset_cas_job_prepare_selected') {
            started.resolve(args)
            await finish.promise
            return { prepared: { contentHash, physicalKey: objectPhysicalKey(contentHash), byteSize: 7, deduplicated: false }, imageExt: null }
        }
        if (command === 'asset_cas_job_seal' || command === 'asset_cas_job_release') return
        throw new Error(command)
    })

    const target = document.body.appendChild(document.createElement('div'))
    const text = galleryText()
    let closed = false
    const gallery = app.svelte.mount(Gallery, { target, props: {
        get owner() { return { kind: 'character' as const, id: app.database.getDatabase().characters[app.stores.selIdState.selId].chaId } },
        onclose: () => { closed = true },
    } })
    try {
        app.svelte.flushSync()
        const buttons = Array.from(target.querySelectorAll('button'))
        buttons.find(button => button.textContent.trim() === text.add)!.click()
        expect(await started.promise).toMatchObject({ path: 'selected/theme.CSS', name: 'theme.CSS', image: false })
        const emotions = buttons.find(button => button.textContent.trim().startsWith(text.emotions))!
        emotions.click()
        app.svelte.flushSync()
        expect(emotions.getAttribute('aria-current')).toBe('page')
        buttons.find(button => button.getAttribute('aria-label') === text.close)!.click()
        expect(closed).toBe(true)
        await app.svelte.unmount(gallery)
        expect(await app.characters.changeChar(1)).toBe(true)
        finish.resolve()
        await vi.waitFor(async () => {
            const original = (await app.raw.readCharacter(interactionCharacterId))!.value
            expect(original.additionalAssets).toEqual([['theme', key, 'css']])
            expect(original.emotionImages).toEqual([])
        })
        expect((await app.raw.readCharacter(other))!.value.additionalAssets).toEqual([])
        expect((await app.raw.readAssetAlias({ kind: 'asset', key }))?.value.objectHash).toBe(contentHash)
    } finally {
        finish.resolve()
        if (target.childElementCount) await app.svelte.unmount(gallery)
        target.remove()
    }
})
