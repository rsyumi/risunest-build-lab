import { expect, it, vi } from 'vitest'
import { language } from 'src/lang'
import { editorAssetExtensions, selectStoredAssets } from './nativeAssetSelection'
import { createCoordinatorOwnedAssetBlobStore, createNativeAssetBlobStore, createRuntimeAssetRepositoryDispatcher } from './assetRepositoryRuntime'
import { createNativeAssetObjectUrlResolver, createNativeDurableAssetWriteSessionFactory, createNativeImmutablePayloadCas, createNativeNewInlayImageEncoder } from './nativeAssetRepository'
import { configureActiveBlobStore } from './platformBlobStore'
import { getPersistentStorageAuthority } from './persistentDataStoreFactory'
import { objectPhysicalKey } from './payloadCas'
import type { AssetAlias } from './persistentDataStore'

const host = vi.hoisted(() => ({ invoke: vi.fn(async (_command: string, _args?: Record<string, unknown>): Promise<unknown> => undefined), open: vi.fn() }))
// No mounted app owns startup effects in the parser or stores.
vi.mock('svelte/internal/client', async original => ({
    ...await original<typeof import('svelte/internal/client')>(), effect_root: () => () => {},
}))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule({ runtime: 'tauri', os: 'windows' }))
vi.mock('@tauri-apps/api/webviewWindow', async () => (await import('../globalApi.testSupport')).webviewWindowModule())
vi.mock('@tauri-apps/plugin-http', async () => (await import('../globalApi.testSupport')).tauriHttpModule())
vi.mock('localforage', async () => (await import('../plugins/localforage.testSupport')).localforageModule(new Map()))
vi.mock('@tauri-apps/api/core', async original => ({ ...await original<typeof import('@tauri-apps/api/core')>(), invoke: host.invoke }))
vi.mock('@tauri-apps/api/path', async original => ({ ...await original<typeof import('@tauri-apps/api/path')>(), basename: async (path: string) => path.split('/').at(-1)! }))
vi.mock('@tauri-apps/plugin-dialog', async original => ({ ...await original<typeof import('@tauri-apps/plugin-dialog')>(), open: host.open }))

it('imports mixed picks in order and preserves editor and gallery filenames', async () => {
    const aliases: AssetAlias[] = []
    const css = '1'.repeat(64)
    const jpg = '2'.repeat(64)
    host.open.mockResolvedValueOnce(['a.CSS', 'notes.txt', 'broken.gif', 'photo.png'])
        .mockResolvedValueOnce(['a.CSS', 'unreadable.mp3', 'photo.png'])
        .mockResolvedValueOnce(['a.CSS', 'full.mp3', 'photo.png'])
    host.invoke.mockImplementation(async (command, args) => {
        if (command === 'asset_cas_job_begin') return 'selected'
        if (command === 'asset_cas_job_prepare_selected') {
            if (args?.name === 'broken.gif') throw 'damaged-image'
            if (args?.name === 'unreadable.mp3') throw 'selected-file-read:missing'
            if (args?.name === 'full.mp3') throw new Error('storage full')
            const contentHash = args?.name === 'a.CSS' ? css : jpg
            const prepared = { contentHash, physicalKey: objectPhysicalKey(contentHash), byteSize: 7, deduplicated: aliases.length >= 2 }
            return { prepared, imageExt: contentHash === jpg ? 'jpg' : null }
        }
        if (command === 'asset_cas_job_seal' || command === 'asset_cas_job_release') return
        if (command === 'pds_read_library_identity') return 'library'
        if (command === 'pds_read_revision') return aliases.length + 1
        if (command === 'pds_commit_asset_alias') {
            aliases.push(args?.alias as AssetAlias)
            return { revision: aliases.length + 1 }
        }
        throw new Error(command)
    })
    const authority = getPersistentStorageAuthority()
    const store = createNativeAssetBlobStore({
        store: authority.rawStore, cas: createNativeImmutablePayloadCas(),
        objectUrls: createNativeAssetObjectUrlResolver(), newInlayImages: createNativeNewInlayImageEncoder(),
        writeSessions: createNativeDurableAssetWriteSessionFactory(),
    })
    const blob = createCoordinatorOwnedAssetBlobStore(createRuntimeAssetRepositoryDispatcher(store), authority, {
        getStorageAuthorityEpoch: () => 1,
        runStorageOnlyMutation: async operation => { await operation(aliases.length + 1) },
    })
    configureActiveBlobStore(authority.gate, blob, { alreadyGuarded: true })
    const failures: string[] = []
    const editor = await selectStoredAssets(editorAssetExtensions, { failures })
    expect(editor).toEqual([
        { name: 'a.CSS', key: `assets/${css}.css`, ext: 'css' },
        { name: 'photo.png', key: `assets/${jpg}.jpg`, ext: 'jpg' },
    ])
    expect(failures).toEqual([`broken.gif: ${language.risuNest.imageFormats.damaged}`])
    expect(await selectStoredAssets(editorAssetExtensions, { gallery: true, failures })).toEqual([
        { name: 'a.CSS', key: `assets/${css}.CSS`, ext: 'css' }, editor[1],
    ])
    expect(failures.at(-1)).toBe('unreadable.mp3: missing')
    expect(aliases.map(({ name, ext, mime }) => [name, ext, mime])).toEqual([
        ['css', 'css', ''], ['jpg', 'jpg', ''], ['a.CSS', 'CSS', ''], ['photo.jpg', 'jpg', ''],
    ])
    await expect(selectStoredAssets(editorAssetExtensions, { gallery: true })).rejects.toThrow('storage full')
})
