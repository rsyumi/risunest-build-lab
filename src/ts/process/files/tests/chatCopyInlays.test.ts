import { afterEach, describe, expect, test, vi } from 'vitest'

const inlayMocks = vi.hoisted(() => ({
    getInlayAssetBlob: vi.fn(),
    getInlayAssetMetadata: vi.fn(),
    getInlayAssetRenderUrl: vi.fn(),
}))
const native = vi.hoisted(() => ({ tauri: false, invoke: vi.fn() }))

vi.mock('../inlays', () => inlayMocks)
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule(() => ({
    runtime: native.tauri ? 'tauri' : 'web', os: 'windows',
})))
vi.mock('@tauri-apps/api/core', () => ({ invoke: native.invoke }))

import { copyImageSourceToDataUrl } from '../chatCopyInlays'
import {
    DeferredInlayMarkerRegistry,
    renderDeferredInlaySourceMarkup,
    withResolvedDeferredInlaySources,
} from '../inlayRenderSource'

describe('chat copy inlays', () => {
    afterEach(() => {
        vi.clearAllMocks()
        vi.restoreAllMocks()
        vi.unstubAllGlobals()
        native.tauri = false
        native.invoke.mockReset()
    })

    test('settles a corrupt image failure and revokes resolved inlay URLs', async () => {
        inlayMocks.getInlayAssetBlob.mockResolvedValue({
            data: new Blob(['corrupt'], { type: 'image/png' }), type: 'image', name: 'broken.png',
        })
        const revokeObjectURL = vi.fn()
        vi.stubGlobal('URL', {
            ...URL,
            createObjectURL: vi.fn(() => 'blob:copy-inlay'),
            revokeObjectURL,
        })
        vi.stubGlobal('fetch', vi.fn(async () => new Response(
            new Blob(['corrupt'], { type: 'image/png' }), { status: 200 },
        )))
        vi.stubGlobal('Image', class {
            crossOrigin = ''
            onload: (() => void) | null = null
            onerror: (() => void) | null = null
            set src(_: string) {
                queueMicrotask(() => this.onerror?.())
            }
        })
        const registry = new DeferredInlayMarkerRegistry()
        const doc = document.implementation.createHTMLDocument()
        doc.body.innerHTML = renderDeferredInlaySourceMarkup('broken', {
            url: '', mime: 'image/png', type: 'image', name: 'broken.png', size: 7, objectUrl: false,
        }, registry)
        let handled = false

        await withResolvedDeferredInlaySources(doc, registry, async () => {
            try {
                await copyImageSourceToDataUrl('blob:copy-inlay', 0.6)
            }
            catch {
                handled = true
            }
        })

        expect(handled).toBe(true)
        expect(revokeObjectURL).toHaveBeenCalledTimes(1)
        expect(revokeObjectURL).toHaveBeenCalledWith('blob:copy-inlay')
    })

    describe('on Tauri', () => {
        const base = 'http://127.0.0.1:49152/0123456789abcdef0123456789abcdef/'
        const managed = `${base}61737365747302?mime=image%2Fpng&size=4`
        const canvasJpeg = 'data:image/jpeg;base64,Y2FudmFz'
        const nativeJpeg = Uint8Array.of(0xff, 0xd8, 0xff, 0xd9)

        function useCanvas() {
            vi.stubGlobal('fetch', vi.fn(async () => new Response(new Blob([Uint8Array.of(1)]), { status: 200 })))
            vi.stubGlobal('Image', class {
                width = 2
                height = 1
                crossOrigin = ''
                onload: (() => void) | null = null
                onerror: (() => void) | null = null
                set src(_: string) {
                    queueMicrotask(() => this.onload?.())
                }
            })
            vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue({ drawImage: vi.fn() } as never)
            vi.spyOn(HTMLCanvasElement.prototype, 'toDataURL').mockReturnValue(canvasJpeg)
        }

        function answerWith(answer: unknown) {
            native.invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
                if (command === 'native_media_base_url') return base
                if (command === 'native_media_copy_rendition') return typeof answer === 'function' ? answer(args) : answer
                throw new Error(`Unexpected command: ${command}`)
            })
        }

        const converted = {
            kind: 'converted',
            output: {
                data: Array.from(nativeJpeg), outputId: null, outputSize: nativeJpeg.length, sourceKept: false,
                metadata: { mime: 'image/jpeg', width: 2, height: 1 },
            },
        }

        test('draws an image the media server serves natively at the requested quality', async () => {
            native.tauri = true
            useCanvas()
            answerWith((args: { source: string, quality: number }) => (args.source === managed && args.quality === 0.9 ? converted : { kind: 'unsupported', reason: 'source' }))

            await expect(copyImageSourceToDataUrl(managed, 0.9)).resolves.toBe(`data:image/jpeg;base64,${btoa(String.fromCharCode(...nativeJpeg))}`)
        })

        test('leaves external images, other servers and declined images to the canvas', async () => {
            native.tauri = true
            useCanvas()
            answerWith(converted)
            for (const url of [
                'https://example.test/picture.png',
                'blob:http://127.0.0.1:49152/picture',
                `http://127.0.0.1:49152/fedcba9876543210fedcba9876543210/61737365747302?mime=image%2Fpng&size=4`,
            ]) {
                await expect(copyImageSourceToDataUrl(url, 0.9)).resolves.toBe(canvasJpeg)
            }

            answerWith({ kind: 'unsupported', reason: 'format' })
            await expect(copyImageSourceToDataUrl(managed, 0.9)).resolves.toBe(canvasJpeg)
            native.invoke.mockRejectedValue(new Error('native media unavailable'))
            await expect(copyImageSourceToDataUrl(managed, 0.9)).resolves.toBe(canvasJpeg)

            native.tauri = false
            answerWith(converted)
            await expect(copyImageSourceToDataUrl(managed, 0.9)).resolves.toBe(canvasJpeg)
        })
    })
})
