import { getDatabase, type Database } from "../../storage/database.svelte";
import { normalizeInlayEncodeOptions } from "../../storage/blobStore";
import { isTauri } from "../../platform";
import { ByteBudgetLru } from "../../util/byteBudgetLru";
import { getRuntimePerformanceBudgets, subscribeRuntimePerformanceProfile } from "../../runtimePerformanceProfile";
import {
    decodeInlayImageBitmap,
    encodeInlayImageWithCanvas,
    isAnimatedInlayImage,
} from "./inlayImageEncoding";

export interface InlayProviderImage {
    data: string
    width?: number
    height?: number
}

/** What every image provider reads. Anything else travels as a still WebP. */
const providerReadableMimes = new Set(['image/png', 'image/jpeg', 'image/webp'])
const maxRememberedStillFrames = 16
export const providerImagePixelBudget = 1024 * 1024
function createStillFrameCache() {
    return new ByteBudgetLru<string, InlayProviderImage>(
        getRuntimePerformanceBudgets().providerImageCacheBytes,
        (id, image) => (id.length + image.data.length) * 2 + 32,
        maxRememberedStillFrames,
    )
}
let stillFrames = createStillFrameCache()
/** The stored object each recent native conversion came from, by id, quality and type. */
let convertedObjects = new Map<string, string>()
subscribeRuntimePerformanceProfile(forgetInlayProviderImages)

function dataUriParts(dataUri: string): { mime: string, base64: string } | null {
    const match = /^data:([^;,]*)(;base64)?,(.*)$/s.exec(dataUri)
    if (!match || !match[2]) return null
    return { mime: match[1].split(';', 1)[0].trim().toLowerCase(), base64: match[3] }
}

function decodeBase64(value: string): Uint8Array {
    const binary = atob(value)
    const bytes = new Uint8Array(binary.length)
    for (let index = 0; index < binary.length; index += 1) bytes[index] = binary.charCodeAt(index)
    return bytes
}

function encodeBase64(bytes: Uint8Array): string {
    let binary = ''
    for (const byte of bytes) binary += String.fromCharCode(byte)
    return btoa(binary)
}

type ProviderImageSettings = Partial<Pick<Database,
    'risunestInlayAnimationStillFrame' | 'risunestInlayWebpQuality'>>

function providerImageSettings(): ProviderImageSettings {
    return (getDatabase() ?? {}) as ProviderImageSettings
}

function remember(id: string, image: InlayProviderImage, cache: typeof stillFrames): InlayProviderImage {
    cache.set(id, image)
    return image
}

export function forgetInlayProviderImages(): void {
    stillFrames.clear()
    stillFrames = createStillFrameCache()
    convertedObjects = new Map()
}

/** The byte count of padded base64, or null for anything else. */
function base64ByteLength(value: string): number | null {
    if (value.length % 4 !== 0 || !/^[A-Za-z0-9+/]*={0,2}$/.test(value)) return null
    return value.length / 4 * 3 - (value.endsWith('==') ? 2 : value.endsWith('=') ? 1 : 0)
}

/**
 * The native answer for the image stored under `id`, which reads the stored
 * object itself instead of the bytes in `asset`. It counts only when that object
 * is as long as those bytes; null leaves the image to the canvas path.
 */
async function nativeProviderImage(
    id: string,
    asset: InlayProviderImage,
    parts: { mime: string, base64: string },
    settings: ProviderImageSettings,
    cache: typeof stillFrames,
    converted: typeof convertedObjects,
): Promise<InlayProviderImage | null> {
    const size = base64ByteLength(parts.base64)
    if (size === null) return null
    const variant = `${settings.risunestInlayWebpQuality ?? 85}:${parts.mime}`
    const knownHash = converted.get(`${id}:${variant}`)
    const known = knownHash === undefined ? undefined : cache.get(`${id}:${knownHash}:${variant}`)
    try {
        const { prepareNativeProviderImage } = await import('./inlayProviderImageNative')
        const result = await prepareNativeProviderImage({
            key: id,
            quality: normalizeInlayEncodeOptions({ quality: settings.risunestInlayWebpQuality }).quality,
            stillFrame: settings.risunestInlayAnimationStillFrame !== false,
            reuse: known ? knownHash : undefined,
        })
        if (result.kind === 'unsupported' || result.size !== size) return null
        if (result.kind === 'stored') return asset
        if (result.kind === 'reused') return known && result.contentHash === knownHash ? known : null
        converted.delete(`${id}:${variant}`)
        converted.set(`${id}:${variant}`, result.contentHash)
        if (converted.size > maxRememberedStillFrames) converted.delete(converted.keys().next().value!)
        return remember(`${id}:${result.contentHash}:${variant}`, {
            data: `data:${result.mime};base64,${encodeBase64(result.data)}`,
            width: result.width,
            height: result.height,
        }, cache)
    } catch (error) {
        void error
        return null
    }
}

/**
 * Turns a stored attachment into something the model can actually read: an
 * animation becomes its first scene, and a format providers do not list becomes
 * a still WebP. Whatever cannot be converted travels exactly as it is stored.
 */
export async function inlayImageForProvider(
    id: string,
    asset: InlayProviderImage,
    options?: { skipNative?: boolean },
): Promise<InlayProviderImage> {
    const settings = providerImageSettings()
    const cache = stillFrames
    const converted = convertedObjects
    const parts = dataUriParts(asset.data)
    if (!parts) return asset
    let bytes: Uint8Array
    let animated: boolean
    try {
        bytes = decodeBase64(parts.base64)
        animated = isAnimatedInlayImage(bytes)
    } catch (error) {
        void error
        return asset
    }
    if (animated && settings.risunestInlayAnimationStillFrame === false) return asset
    const oversized = (asset.width ?? 0) * (asset.height ?? 0) > providerImagePixelBudget
    if (providerReadableMimes.has(parts.mime) && !animated && !oversized && asset.width && asset.height) return asset
    if (isTauri && !options?.skipNative) {
        const native = await nativeProviderImage(id, asset, parts, settings, cache, converted)
        if (native) return native
    }
    try {
        const digest = await crypto.subtle.digest('SHA-256', bytes as Uint8Array<ArrayBuffer>)
        const hash = Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, '0')).join('')
        const cacheKey = `${id}:${hash}:${settings.risunestInlayWebpQuality ?? 85}:${parts.mime}`
        const remembered = cache.get(cacheKey)
        if (remembered) return remembered
        const bitmap = await decodeInlayImageBitmap(bytes, parts.mime)
        try {
            const pixels = bitmap.width * bitmap.height
            if (!animated && providerReadableMimes.has(parts.mime) && pixels <= providerImagePixelBudget) return asset
            const maxDimension = pixels > providerImagePixelBudget
                ? Math.max(1, Math.floor(Math.max(bitmap.width, bitmap.height) * Math.sqrt(providerImagePixelBudget / pixels))) : 0
            const encoded = await encodeInlayImageWithCanvas(
                bitmap,
                bitmap.width,
                bitmap.height,
                {
                    ...normalizeInlayEncodeOptions({ quality: settings.risunestInlayWebpQuality }),
                    format: 'webp',
                    maxDimension,
                },
            )
            return remember(cacheKey, {
                data: `data:${encoded.mime};base64,${encodeBase64(encoded.data)}`,
                width: encoded.width,
                height: encoded.height,
            }, cache)
        } finally {
            bitmap.close?.()
        }
    } catch (error) {
        void error
        // Sending the stored bytes is better than dropping the attachment.
        return asset
    }
}
