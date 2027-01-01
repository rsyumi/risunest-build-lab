// @vitest-environment happy-dom
import { beforeEach, expect, it, vi } from 'vitest'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

const settings = vi.hoisted(() => ({ current: {} as Record<string, unknown> }))
vi.mock('../../src/ts/storage/database.svelte', () => ({ getDatabase: () => settings.current }))
vi.mock('../../src/ts/util', () => ({ asBuffer: (bytes: Uint8Array) => bytes }))
vi.mock('../../src/ts/platform', async () => (await import('../../src/ts/platform.testSupport')).platformModule({ runtime: 'web', os: 'windows' }))

import { forgetInlayProviderImages, inlayImageForProvider, type InlayProviderImage } from '../../src/ts/process/files/inlayProviderImage'

const generator = import.meta.url
const tsSources = ['src/ts/process/files/inlayProviderImage.ts', 'src/ts/process/files/inlayImageEncoding.ts']

// The canvas path decodes with createImageBitmap and encodes with a canvas, neither of which happy-dom has. The
// bitmap reports the size a case names, and the canvas records what the page asked it to draw and encode.
type Canvas = { size: [number, number], draw: number[], type: string, quality: number }
let canvases: Canvas[] = []
const createElement = document.createElement.bind(document)
vi.spyOn(document, 'createElement').mockImplementation((tag: string, options?: ElementCreationOptions) => {
    const element = createElement(tag, options)
    if (tag === 'canvas') {
        const canvas = element as HTMLCanvasElement
        let draw: number[] = []
        canvas.getContext = (() => ({
            drawImage: (_source: unknown, ...area: number[]) => { draw = area },
        })) as never
        canvas.toBlob = ((callback: BlobCallback, type: string, quality: number) => {
            canvases.push({ size: [canvas.width, canvas.height], draw, type, quality })
            callback(new Blob([Uint8Array.of(0x52, 0x49, 0x46, 0x46)], { type: 'image/webp' }))
        }) as never
    }
    return element
})
let decodes: string[] = []
let bitmap: { width: number, height: number } | null = null
vi.stubGlobal('createImageBitmap', vi.fn(async (blob: Blob) => {
    decodes.push(blob.type)
    if (!bitmap) throw new Error('cannot decode')
    return { ...bitmap, close: () => {} }
}))

beforeEach(() => {
    forgetInlayProviderImages()
    canvases = []
    decodes = []
})

const ascii = (text: string) => Array.from(text, character => character.charCodeAt(0))
const be32 = (value: number) => [value >>> 24, (value >>> 16) & 0xff, (value >>> 8) & 0xff, value & 0xff]
const le32 = (value: number) => [value & 0xff, (value >>> 8) & 0xff, (value >>> 16) & 0xff, value >>> 24]
const le16 = (value: number) => [value & 0xff, value >>> 8]
// The page only sniffs the bytes; the size it draws comes from the bitmap. Checksums are left zero.
const pngChunk = (type: string, data: number[]) => [...be32(data.length), ...ascii(type), ...data, 0, 0, 0, 0]
const pngSignature = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]
const ihdr = (width: number, height: number) => pngChunk('IHDR', [...be32(width), ...be32(height), 8, 6, 0, 0, 0])
const riff = (chunks: number[]) => [...ascii('RIFF'), ...le32(4 + chunks.length), ...ascii('WEBP'), ...chunks]

function formatBytes(format: string, width: number, height: number): Uint8Array {
    switch (format) {
        case 'png': return Uint8Array.from([...pngSignature, ...ihdr(width, height), ...pngChunk('IEND', [])])
        case 'apng': return Uint8Array.from([...pngSignature, ...ihdr(width, height), ...pngChunk('acTL', [...be32(2), ...be32(0)]), ...pngChunk('IEND', [])])
        case 'jpeg': return Uint8Array.of(0xff, 0xd8, 0xff, 0xd9)
        case 'gif': return Uint8Array.from([...ascii('GIF89a'), ...le16(width), ...le16(height), 0, 0, 0, 0x3b])
        case 'webp': return Uint8Array.from(riff([...ascii('VP8L'), ...le32(5), 0x2f, 0, 0, 0, 0, 0]))
        case 'animated-webp': return Uint8Array.from(riff([
            ...ascii('VP8X'), ...le32(10), 0x12, 0, 0, 0, ...le32(width - 1).slice(0, 3), ...le32(height - 1).slice(0, 3),
            ...ascii('ANIM'), ...le32(6), 0, 0, 0, 0, 0, 0,
        ]))
        case 'avif': return Uint8Array.from([...be32(16), ...ascii('ftyp'), ...ascii('avif'), 0, 0, 0, 0])
        case 'damaged': return Uint8Array.from([...pngSignature, 1, 2, 3, 4])
        default: throw new Error(`unknown format ${format}`)
    }
}

function dataUri(mime: string, bytes: Uint8Array) {
    let binary = ''
    for (const byte of bytes) binary += String.fromCharCode(byte)
    return `data:${mime};base64,${btoa(binary)}`
}

// What the page sends: the stored file itself, or the still it drew and encoded.
function outcome(asset: InlayProviderImage, result: InlayProviderImage) {
    const decoded = decodes.length > 0
    if (result === asset) {
        if (canvases.length !== 0) throw new Error('a canvas encoded an image the page did not send')
        return { kind: 'stored', decoded }
    }
    if (canvases.length !== 1) throw new Error(`${canvases.length} canvases for one conversion`)
    const [canvas] = canvases
    const mime = /^data:([^;,]*);base64,/.exec(result.data)?.[1]
    return {
        kind: 'converted', decoded, mime, width: result.width, height: result.height,
        canvas: canvas.size, draw: canvas.draw, type: canvas.type, quality: canvas.quality,
    }
}

type DecisionCase = OracleCase & {
    dataUri: boolean; mime: string; format: string; width: number; height: number
    aliasWidth: number | null; aliasHeight: number | null; stillFrame: boolean | null; quality: number | null; decodeFails: boolean
}

it('decides what inlayImageForProvider sends for one stored image', async () => {
    const set = readOracleCases<DecisionCase>('inlay-provider', 'decisions')
    const results = []
    for (const entry of set.cases) {
        forgetInlayProviderImages()
        canvases = []
        decodes = []
        settings.current = {
            ...(entry.stillFrame === null ? {} : { risunestInlayAnimationStillFrame: entry.stillFrame }),
            ...(entry.quality === null ? {} : { risunestInlayWebpQuality: entry.quality }),
        }
        bitmap = entry.decodeFails ? null : { width: entry.width, height: entry.height }
        const asset: InlayProviderImage = {
            data: entry.dataUri ? dataUri(entry.mime, formatBytes(entry.format, entry.width, entry.height)) : 'not a data uri',
            ...(entry.aliasWidth === null ? {} : { width: entry.aliasWidth }),
            ...(entry.aliasHeight === null ? {} : { height: entry.aliasHeight }),
        }
        results.push(outcome(asset, await inlayImageForProvider(`inlay-${entry.id}`, asset)))
    }
    const pinned = (id: string) => results[set.cases.findIndex(entry => entry.id === id)]
    expect(pinned('png-800x600-with-dims')).toEqual({ kind: 'stored', decoded: false })
    expect(pinned('png-without-dims-one-row-over')).toMatchObject({ kind: 'converted', width: 1023, height: 1024, quality: 0.85 })
    expect(pinned('gif-still-frame-off')).toEqual({ kind: 'stored', decoded: false })
    expect(pinned('decode-failure')).toEqual({ kind: 'stored', decoded: true })
    expect(settleOracle(set, results, { generator, tsSources })).toMatch(/written|matched/)
})

type TargetCase = OracleCase & { width: number; height: number }

it('draws an undimensioned PNG at the size inlayImageForProvider draws it', async () => {
    const set = readOracleCases<TargetCase>('inlay-provider', 'targets')
    settings.current = {}
    const results = []
    for (const entry of set.cases) {
        forgetInlayProviderImages()
        canvases = []
        decodes = []
        bitmap = { width: entry.width, height: entry.height }
        const asset = { data: dataUri('image/png', formatBytes('png', entry.width, entry.height)) }
        const result = outcome(asset, await inlayImageForProvider(`target-${entry.id}`, asset))
        results.push(result.kind === 'stored' ? null : [result.width, result.height])
    }
    expect(results[set.cases.findIndex(entry => entry.id === '1024x1024')]).toBeNull()
    expect(results[set.cases.findIndex(entry => entry.id === '1024x1025')]).toEqual([1023, 1024])
    expect(settleOracle(set, results, { generator, tsSources })).toMatch(/written|matched/)
})
