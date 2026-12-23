import { basename } from '@tauri-apps/api/path'
import { language } from 'src/lang'
import { alertError } from '../alert'
import { assetExtension } from '../gallery/assetGallery'
import { invalidateAssetSourceCache, saveAsset } from '../globalApi.svelte'
import { ImageFormatError, imageAliases, selectedImageFormat, stripImageExtension } from '../media/imageFormats'
import { isTauri, isTauriMobile } from '../platform'
import { fileAccept, mapSelectedFiles, selectMultipleFile, selectSingleFile } from '../util'
import { open } from './fileSelection'
import { withLibraryFileSelection } from './libraryFileOperation'
import { SelectedAssetReadError } from './nativeAssetRepository'
import { getPersistentStorageAuthorityEpoch } from './persistentDataRuntime.svelte'
import { getBlobStore } from './platformBlobStore'

export const editorAssetExtensions = [...imageAliases, 'mp4', 'mp3', 'ttf', 'otf', 'css', 'webm', 'woff', 'woff2', 'svg']

interface AssetSelectionOptions {
    gallery?: boolean
    image?: boolean
    multiple?: boolean
    failures?: string[]
    signal?: AbortSignal
}

interface StoredAsset {
    name: string
    key: string
    ext: string
}

interface PickedFile {
    path: string
    name: string
    bytes?: number
}

function assetNames(name: string, imageExt: string | null, gallery: boolean) {
    const ext = imageExt ?? (gallery ? assetExtension(name) : name.split('.').pop()!.toLowerCase())
    const fileName = gallery ? (imageExt ? `${stripImageExtension(name)}.${ext}` : name) : ext
    return { ext, fileName }
}

async function selectCompatibilityAssets(extensions: string[], options: AssetSelectionOptions): Promise<StoredAsset[]> {
    const store = async ({ name, data }: { name: string; data: Uint8Array }) => {
        options.signal?.throwIfAborted()
        const { fileName, ext } = assetNames(name, selectedImageFormat(data, name)?.ext ?? null, !!options.gallery)
        return { name, key: await saveAsset(data, '', fileName), ext }
    }
    if (options.multiple === false) {
        const file = await selectSingleFile(extensions, options)
        return file ? [await store(file)] : []
    }
    const files = await selectMultipleFile(extensions, options)
    if (!files?.length) return []
    if (!options.gallery) return mapSelectedFiles(files, store, options.failures)
    const assets: StoredAsset[] = []
    for (const file of files) assets.push(await store(file))
    return assets
}

export async function selectStoredAssets(extensions: string[], options: AssetSelectionOptions = {}): Promise<StoredAsset[]> {
    const { image = false, multiple = true, gallery = false, failures = [], signal } = options
    if (signal?.aborted) return []
    const store = isTauri && getBlobStore()
    if (!store || !store.putSelectedAsset) return selectCompatibilityAssets(extensions, options)

    const epoch = getPersistentStorageAuthorityEpoch()
    const checkCurrent = () => {
        signal?.throwIfAborted()
        if (getBlobStore() !== store || getPersistentStorageAuthorityEpoch() !== epoch) {
            throw new Error(language.risuSaveRevisionConflict)
        }
    }
    const accept = fileAccept(extensions)
    const reportFrom = failures.length
    const save = async ({ path, name, bytes }: PickedFile) => {
        checkCurrent()
        let ext = ''
        const { key } = await store.putSelectedAsset!({ path, name, bytes, image }, (hash, imageExt) => {
            const names = assetNames(name, imageExt, gallery)
            ext = names.ext
            // saveAsset keeps the case of the storage filename's last segment.
            const suffix = names.fileName ? names.fileName.split('.').pop()! : 'png'
            const key = `assets/${hash}.${suffix}`
            return { key, kind: 'asset', mime: '', name: names.fileName || `${hash}.${suffix}`, ext: suffix }
        }, checkCurrent)
        invalidateAssetSourceCache(key)
        return { name, key, ext }
    }
    const consume = async (files: PickedFile[]) => {
        const assets: StoredAsset[] = []
        try {
            for (const file of files) {
                try { assets.push(await save(file)) }
                catch (error) {
                    checkCurrent()
                    // Gallery registers a batch only if storage succeeded for every readable file.
                    if (!multiple || (gallery && !(error instanceof ImageFormatError || error instanceof SelectedAssetReadError))) throw error
                    failures.push(`${file.name}: ${error instanceof Error ? error.message : String(error)}`)
                }
            }
        } finally {
            if (failures.length > reportFrom) void alertError(failures.slice(reportFrom).join('\n'))
        }
        return assets
    }
    return withLibraryFileSelection(async () => {
        let assets: StoredAsset[]
        if (isTauriMobile) {
            const { withNativeSelectedPaths } = await import('./nativeFileSelection')
            assets = await withNativeSelectedPaths({
                accept, multiple, image, signal,
                onRejected: multiple ? (file, error) => failures.push(`${file.name}: ${error.message}`) : undefined,
            }, consume)
        } else {
            const selected = await open({
                multiple,
                filters: accept === '*' ? undefined : [{ name: extensions.join(', '), extensions }],
            })
            if (!selected) return []
            const files: PickedFile[] = []
            for (const path of Array.isArray(selected) ? selected : [selected]) {
                try {
                    const name = await basename(path)
                    // The dialog's filter can be bypassed by typing a file name.
                    if (!image && accept !== '*' && !extensions.includes(name.split('.').pop()!.toLowerCase())) continue
                    files.push({ path, name })
                } catch (error) {
                    if (!multiple) throw error
                    failures.push(`${path.split(/[\\/]/).at(-1)}: ${error instanceof Error ? error.message : String(error)}`)
                }
            }
            assets = await consume(files)
        }
        checkCurrent()
        return assets
    })
}
