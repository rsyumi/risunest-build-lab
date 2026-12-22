import { invoke } from '@tauri-apps/api/core'
import { consumeBoundedNativeMediaOutput } from '../../storage/nativeMediaIpc'
import { getNativeMediaEndpoint } from '../../storage/platformBlobStore'
import { rendererDocument } from '../../storage/rendererDocument'

interface CopyRenditionMetadata {
    mime: 'image/jpeg'
    width: number
    height: number
}

function copyRenditionMetadata(value: unknown): CopyRenditionMetadata {
    const metadata = value as Partial<CopyRenditionMetadata> | null
    if (
        typeof metadata !== 'object'
        || metadata === null
        || metadata.mime !== 'image/jpeg'
        || !Number.isSafeInteger(metadata.width) || metadata.width! < 1
        || !Number.isSafeInteger(metadata.height) || metadata.height! < 1
    ) {
        throw new TypeError('Native copy image returned invalid metadata')
    }
    return metadata as CopyRenditionMetadata
}

/**
 * The JPEG data URL the native side draws, as the canvas would, for an image the
 * running media server serves, or null when the canvas has to draw it.
 */
export async function nativeCopyRendition(url: string, quality: number): Promise<string | null> {
    if (!url.startsWith(await getNativeMediaEndpoint())) return null
    const result = await invoke('native_media_copy_rendition', {
        source: url,
        quality,
        document: rendererDocument(),
    }) as { kind?: unknown, output?: unknown } | null
    switch (result?.kind) {
        case 'unsupported':
            return null
        case 'converted': {
            const { data } = await consumeBoundedNativeMediaOutput(invoke, result.output, copyRenditionMetadata)
            return `data:image/jpeg;base64,${Buffer.from(data.buffer, data.byteOffset, data.byteLength).toString('base64')}`
        }
        default:
            throw new TypeError('Native copy image returned an invalid response')
    }
}
