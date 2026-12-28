import { invoke } from '@tauri-apps/api/core'
import { consumeBoundedNativeMediaOutput } from '../../storage/nativeMediaIpc'
import { rendererDocument } from '../../storage/rendererDocument'

export interface NativeProviderImageRequest {
    key: string
    /** 1 to 100, as `normalizeInlayEncodeOptions` gives it. */
    quality: number
    stillFrame: boolean
    /** The object hash of a conversion the caller still holds. */
    reuse?: string
}

export type NativeProviderImageResult =
    | { kind: 'stored', size: number }
    | { kind: 'unsupported' }
    | { kind: 'reused', size: number, contentHash: string }
    | { kind: 'converted', size: number, contentHash: string, data: Uint8Array, mime: string, width: number, height: number }

interface ConvertedMetadata {
    mime: string
    width: number
    height: number
}

function convertedMetadata(value: unknown): ConvertedMetadata {
    const metadata = value as Partial<ConvertedMetadata> | null
    if (
        typeof metadata !== 'object'
        || metadata === null
        || metadata.mime !== 'image/webp'
        || !Number.isSafeInteger(metadata.width) || metadata.width! < 1
        || !Number.isSafeInteger(metadata.height) || metadata.height! < 1
    ) {
        throw new TypeError('Native provider image returned invalid metadata')
    }
    return metadata as ConvertedMetadata
}

function objectSize(value: unknown): number {
    if (!Number.isSafeInteger(value) || (value as number) < 0) throw new TypeError('Native provider image returned an invalid size')
    return value as number
}

function contentHash(value: unknown): string {
    if (typeof value !== 'string' || !/^[0-9a-f]{64}$/.test(value)) throw new TypeError('Native provider image returned an invalid hash')
    return value
}

/** Asks the native side to answer for the image stored under `key`. */
export async function prepareNativeProviderImage(request: NativeProviderImageRequest): Promise<NativeProviderImageResult> {
    const result = await invoke('native_media_provider_image', {
        key: request.key,
        quality: request.quality,
        stillFrame: request.stillFrame,
        reuse: request.reuse ?? null,
        document: rendererDocument(),
    }) as { kind?: unknown, size?: unknown, contentHash?: unknown, output?: unknown } | null
    switch (result?.kind) {
        case 'stored':
            return { kind: 'stored', size: objectSize(result.size) }
        case 'unsupported':
            return { kind: 'unsupported' }
        case 'reused':
            return { kind: 'reused', size: objectSize(result.size), contentHash: contentHash(result.contentHash) }
        case 'converted': {
            // Read the output first: it releases what the native side holds for it even when the rest is invalid.
            const output = await consumeBoundedNativeMediaOutput(invoke, result.output, convertedMetadata)
            return {
                kind: 'converted',
                size: objectSize(result.size),
                contentHash: contentHash(result.contentHash),
                data: output.data,
                mime: output.metadata.mime,
                width: output.metadata.width,
                height: output.metadata.height,
            }
        }
        default:
            throw new TypeError('Native provider image returned an invalid response')
    }
}
