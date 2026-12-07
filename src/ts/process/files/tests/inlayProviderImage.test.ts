// @vitest-environment happy-dom

import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'

const mocks = vi.hoisted(() => ({
    getDatabase: vi.fn(() => ({ risunestInlayAnimationStillFrame: true, risunestInlayWebpQuality: 85 })),
}))
const native = vi.hoisted(() => ({ tauri: false, invoke: vi.fn() }))
vi.mock('src/ts/storage/database.svelte', () => mocks)
vi.mock('src/ts/util', () => ({ asBuffer: (bytes: Uint8Array) => bytes }))
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule(() => ({
    runtime: native.tauri ? 'tauri' : 'web', os: 'windows',
})))
vi.mock('@tauri-apps/api/core', () => ({ invoke: native.invoke }))

import { forgetInlayProviderImages, inlayImageForProvider } from '../inlayProviderImage'
import * as performanceProfile from '../../../runtimePerformanceProfile'

const drawImage = vi.fn()
let createBitmap = vi.fn()
let encodedBytes = Uint8Array.of(9, 9, 9)

// happy-dom has no canvas encoder, so the canvas is faked once for the whole file.
const originalCreateElement = document.createElement.bind(document)
vi.spyOn(document, 'createElement').mockImplementation((tag: string, options?: any) => {
    const element = originalCreateElement(tag, options)
    if (tag === 'canvas') {
        ;(element as HTMLCanvasElement).getContext = (() => ({ drawImage })) as any
        ;(element as HTMLCanvasElement).toBlob = ((callback: BlobCallback) => {
            callback(new Blob([encodedBytes.slice().buffer as ArrayBuffer], { type: 'image/webp' }))
        }) as any
    }
    return element
})

function dataUri(mime: string, bytes: Uint8Array): string {
    let binary = ''
    for (const byte of bytes) binary += String.fromCharCode(byte)
    return `data:${mime};base64,${btoa(binary)}`
}

const gifBytes = Uint8Array.from([0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 1, 2, 3])
const pngBytes = Uint8Array.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 7])
const avifBytes = (() => {
    const bytes = new Uint8Array(16)
    new DataView(bytes.buffer).setUint32(0, bytes.byteLength)
    bytes.set(new TextEncoder().encode('ftyp'), 4)
    bytes.set(new TextEncoder().encode('avif'), 8)
    return bytes
})()

describe('inlayImageForProvider', () => {
    beforeEach(() => {
        forgetInlayProviderImages()
        vi.clearAllMocks()
        native.tauri = false
        native.invoke.mockReset()
        mocks.getDatabase.mockReturnValue({ risunestInlayAnimationStillFrame: true, risunestInlayWebpQuality: 85 })
        encodedBytes = Uint8Array.of(9, 9, 9)
        createBitmap = vi.fn(async () => ({ width: 40, height: 20, close: vi.fn() }))
        vi.stubGlobal('createImageBitmap', createBitmap)
    })

    test('evicts by bytes in access order and returns oversized images without retaining them', async () => {
        const budget = vi.spyOn(performanceProfile, 'getRuntimePerformanceBudgets').mockReturnValue({
            ...performanceProfile.getRuntimePerformanceBudgets(), providerImageCacheBytes: 530,
        })
        try {
            forgetInlayProviderImages()
            const asset = { data: dataUri('image/gif', gifBytes) }
            await inlayImageForProvider('a', asset)
            await inlayImageForProvider('b', asset)
            await inlayImageForProvider('a', asset)
            await inlayImageForProvider('c', asset)
            expect(createBitmap).toHaveBeenCalledTimes(3)
            await inlayImageForProvider('b', asset)
            expect(createBitmap).toHaveBeenCalledTimes(4)
            encodedBytes = new Uint8Array(300)
            const first = await inlayImageForProvider('large', asset)
            const second = await inlayImageForProvider('large', asset)
            expect(first.data).toBe(dataUri('image/webp', encodedBytes))
            expect(second).toEqual(first)
            expect(createBitmap).toHaveBeenCalledTimes(6)
        } finally {
            budget.mockRestore()
            forgetInlayProviderImages()
        }
    })

    test('an in-flight conversion cannot repopulate an invalidated cache', async () => {
        let resume!: (value: { width: number, height: number, close: () => void }) => void
        createBitmap.mockImplementationOnce(() => new Promise((resolve) => { resume = resolve }))
        const asset = { data: dataUri('image/gif', gifBytes) }
        const pending = inlayImageForProvider('a', asset)
        await vi.waitFor(() => expect(createBitmap).toHaveBeenCalledTimes(1))
        forgetInlayProviderImages()
        resume({ width: 40, height: 20, close: vi.fn() })
        await pending
        await inlayImageForProvider('a', asset)
        expect(createBitmap).toHaveBeenCalledTimes(2)
    })

    test('caps a large still request copy even when animation conversion is disabled', async () => {
        mocks.getDatabase.mockReturnValue({ risunestInlayAnimationStillFrame: false, risunestInlayWebpQuality: 85 })
        createBitmap.mockResolvedValue({ width: 4000, height: 3000, close: vi.fn() })
        const asset = { data: dataUri('image/png', pngBytes), width: 4000, height: 3000 }
        const original = { ...asset }
        const result = await inlayImageForProvider('large', asset)
        expect(result.width! * result.height!).toBeLessThanOrEqual(1024 * 1024)
        expect(result.data).toBe(dataUri('image/webp', encodedBytes))
        expect(asset).toEqual(original)
        await inlayImageForProvider('large', { ...asset, data: dataUri('image/png', Uint8Array.from([...pngBytes.slice(0, -1), 8])) })
        expect(createBitmap).toHaveBeenCalledTimes(2)
    })

    test('sends an image every provider reads without touching it', async () => {
        const asset = { data: dataUri('image/png', pngBytes), width: 4, height: 2 }

        await expect(inlayImageForProvider('png-inlay', asset)).resolves.toBe(asset)

        expect(createBitmap).not.toHaveBeenCalled()
    })

    test('sends the first scene of an animation and reuses it next time', async () => {
        const asset = { data: dataUri('image/gif', gifBytes) }

        const first = await inlayImageForProvider('gif-inlay', asset)
        const second = await inlayImageForProvider('gif-inlay', asset)

        expect(first.data).toBe(dataUri('image/webp', encodedBytes))
        expect(first).toMatchObject({ width: 40, height: 20 })
        expect(second).toEqual(first)
        expect(createBitmap).toHaveBeenCalledOnce()
        expect(drawImage).toHaveBeenCalledWith(expect.anything(), 0, 0, 40, 20)
    })

    test('converts a still format no provider lists', async () => {
        const converted = await inlayImageForProvider('avif-inlay', { data: dataUri('image/avif', avifBytes) })

        expect(converted.data).toBe(dataUri('image/webp', encodedBytes))
        expect(createBitmap).toHaveBeenCalledOnce()
    })

    test('sends the stored file itself when the setting is off', async () => {
        mocks.getDatabase.mockReturnValue({ risunestInlayAnimationStillFrame: false, risunestInlayWebpQuality: 85 })
        const asset = { data: dataUri('image/gif', gifBytes) }

        await expect(inlayImageForProvider('gif-inlay', asset)).resolves.toBe(asset)

        expect(createBitmap).not.toHaveBeenCalled()
    })

    test('falls back to the stored file when it cannot be decoded', async () => {
        createBitmap.mockRejectedValue(new Error('cannot decode'))
        const asset = { data: dataUri('image/gif', gifBytes) }

        await expect(inlayImageForProvider('gif-inlay', asset)).resolves.toBe(asset)
    })

    describe('on the native app', () => {
        const hash = 'ab'.repeat(32)
        const asset = { data: dataUri('image/gif', gifBytes) }
        let digest: ReturnType<typeof vi.spyOn>
        beforeEach(() => {
            native.tauri = true
            digest = vi.spyOn(crypto.subtle, 'digest')
        })
        afterEach(() => digest.mockRestore())

        function converted(bytes: number[]) {
            return {
                kind: 'converted',
                size: gifBytes.length,
                contentHash: hash,
                output: {
                    data: bytes, outputId: null, outputSize: bytes.length, sourceKept: false,
                    metadata: { mime: 'image/webp', width: 40, height: 20 },
                },
            }
        }

        test('answers from the bytes it holds without asking the native side when that is enough', async () => {
            const readable = { data: dataUri('image/png', pngBytes), width: 4, height: 2 }
            await expect(inlayImageForProvider('png-inlay', readable)).resolves.toBe(readable)
            mocks.getDatabase.mockReturnValue({ risunestInlayAnimationStillFrame: false, risunestInlayWebpQuality: 85 })
            await expect(inlayImageForProvider('gif-inlay', asset)).resolves.toBe(asset)

            expect(native.invoke).not.toHaveBeenCalled()
            expect(createBitmap).not.toHaveBeenCalled()
        })

        test('sends the stored object as the native side reads it without decoding it in the page', async () => {
            mocks.getDatabase.mockReturnValue({ risunestInlayAnimationStillFrame: false, risunestInlayWebpQuality: 40 })
            const unsized = { data: dataUri('image/png', pngBytes) }
            native.invoke.mockResolvedValue({ kind: 'stored', size: pngBytes.length })

            await expect(inlayImageForProvider('png-inlay', unsized)).resolves.toBe(unsized)

            expect(native.invoke).toHaveBeenCalledWith('native_media_provider_image', {
                key: 'png-inlay', quality: 40, stillFrame: false, reuse: null, document: expect.any(String),
            })
            expect(createBitmap).not.toHaveBeenCalled()
            expect(digest).not.toHaveBeenCalled()
        })

        test('remembers a native conversion and asks for it again by its stored object', async () => {
            native.invoke.mockResolvedValueOnce(converted([1, 2, 3]))
            const first = await inlayImageForProvider('gif-inlay', asset)
            expect(first).toEqual({ data: dataUri('image/webp', Uint8Array.of(1, 2, 3)), width: 40, height: 20 })

            native.invoke.mockResolvedValueOnce({ kind: 'reused', size: gifBytes.length, contentHash: hash })
            await expect(inlayImageForProvider('gif-inlay', asset)).resolves.toEqual(first)
            expect(native.invoke).toHaveBeenLastCalledWith('native_media_provider_image', expect.objectContaining({ reuse: hash }))

            mocks.getDatabase.mockReturnValue({ risunestInlayAnimationStillFrame: true, risunestInlayWebpQuality: 50 })
            native.invoke.mockResolvedValueOnce(converted([4, 5]))
            await inlayImageForProvider('gif-inlay', asset)
            expect(native.invoke).toHaveBeenLastCalledWith('native_media_provider_image', expect.objectContaining({ quality: 50, reuse: null }))

            forgetInlayProviderImages()
            native.invoke.mockResolvedValueOnce(converted([4, 5]))
            await expect(inlayImageForProvider('gif-inlay', asset)).resolves.toMatchObject({ data: dataUri('image/webp', Uint8Array.of(4, 5)) })
            expect(native.invoke).toHaveBeenLastCalledWith('native_media_provider_image', expect.objectContaining({ reuse: null }))
            expect(createBitmap).not.toHaveBeenCalled()
            expect(digest).not.toHaveBeenCalled()
        })

        test.each([
            ['holds no conversion for it', hash, async () => {}],
            ['holds another conversion for it', 'cd'.repeat(32), async () => {
                native.invoke.mockResolvedValueOnce(converted([1, 2, 3]))
                await inlayImageForProvider('gif-inlay', asset)
            }],
        ])('converts in the page when the native side reuses a conversion and the page %s', async (_name, reused, arrange) => {
            await arrange()
            native.invoke.mockResolvedValueOnce({ kind: 'reused', size: gifBytes.length, contentHash: reused })

            await expect(inlayImageForProvider('gif-inlay', asset)).resolves.toEqual({
                data: dataUri('image/webp', encodedBytes), width: 40, height: 20,
            })
            expect(createBitmap).toHaveBeenCalledOnce()
        })

        test('a native conversion in flight cannot repopulate an invalidated cache', async () => {
            let resume!: (value: unknown) => void
            native.invoke.mockImplementationOnce(() => new Promise((resolve) => { resume = resolve }))
            const pending = inlayImageForProvider('gif-inlay', asset)
            await vi.waitFor(() => expect(native.invoke).toHaveBeenCalledTimes(1))
            forgetInlayProviderImages()
            resume(converted([1, 2, 3]))
            await pending

            native.invoke.mockResolvedValueOnce(converted([1, 2, 3]))
            await inlayImageForProvider('gif-inlay', asset)
            expect(native.invoke).toHaveBeenLastCalledWith('native_media_provider_image', expect.objectContaining({ reuse: null }))
        })

        test.each([
            ['cannot convert it', () => native.invoke.mockResolvedValue({ kind: 'unsupported' })],
            ['read an object of another length', () => native.invoke.mockResolvedValue({ kind: 'stored', size: gifBytes.length + 1 })],
            ['fails', () => native.invoke.mockRejectedValue(new Error('store closed'))],
            ['returns an invalid conversion', () => native.invoke.mockResolvedValue({ ...converted([1]), contentHash: 'not a hash' })],
        ])('converts in the page when the native side %s', async (_name, arrange) => {
            arrange()

            await expect(inlayImageForProvider('gif-inlay', asset)).resolves.toEqual({
                data: dataUri('image/webp', encodedBytes), width: 40, height: 20,
            })
            expect(createBitmap).toHaveBeenCalledOnce()
        })
    })
})
