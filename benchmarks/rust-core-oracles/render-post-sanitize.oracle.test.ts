import { createRequire } from 'node:module'
import { afterEach, expect, it, vi } from 'vitest'
import DOMPurify from 'dompurify'
import css from '@adobe/css-tools'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

// The string steps after DOMPurify run for real: `trimMarkdown` swapping `<risu-style>` elements (the hex decode, the
// CSS parse, the selector scoping and the stringify) and `applyAssetImageHints` on remembered asset images. The cases
// record the strings each step leaves on the DOM, not DOM objects. The app installs the `buffer` 6 package as
// `globalThis.Buffer` (`src/ts/polyfill.ts`), which both encodes and decodes the payloads here.
const PolyfillBuffer = (createRequire(import.meta.url)('buffer/') as typeof import('buffer')).Buffer

// Module-level effects read the database, so their roots start once the synthetic database is set.
const startup = vi.hoisted(() => ({ roots: [] as (() => void)[], ready: false, dispose: [] as (() => void)[] }))
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (fn: () => void) => {
        if (startup.ready) return actual.effect_root(fn)
        let dispose: (() => void) | undefined
        startup.roots.push(() => { dispose = actual.effect_root(fn); startup.dispose.push(dispose) })
        return () => dispose?.()
    } }
})
vi.mock('../../src/ts/platform', async () => (await import('../../src/ts/platform.testSupport')).platformModule(() => ({ runtime: 'web', os: 'windows' })))

import { normalizeDatabaseDefaults, setDatabase, type Database } from '../../src/ts/storage/database.svelte'
import { characterFormatUpdate } from '../../src/ts/characters'
import { selectedCharID } from '../../src/ts/stores.svelte'
import { trimMarkdown } from '../../src/ts/parser/parser.svelte'
import { DeferredInlayMarkerRegistry } from '../../src/ts/process/files/inlayRenderSource'
import type { BlobImageSource } from '../../src/ts/storage/blobStore'

// Strings that are not well-formed travel as their UTF-16 units, since serde_json rejects isolated surrogate escapes.
type Text = string | { u: number[] }
type Dimension = number | string
type Image = { url: Text; contentHash: string; mime: string; name: string; size: number; width?: Dimension; height?: Dimension }
type PostSanitizeCase = OracleCase & {
    kind: 'style' | 'hints'
    css?: Text
    payload?: string
    returnCSSError?: boolean
    images?: Image[]
    probes?: Text[]
    reservation?: boolean
}

const set = readOracleCases<PostSanitizeCase>('render', 'post-sanitize')
const settle = {
    generator: import.meta.url,
    tsSources: ['src/ts/parser/parser.svelte.ts', 'src/ts/parser/cbsSyntax.ts', 'src/ts/process/files/inlayRenderSource.ts',
        'src/ts/process/files/imageGeometryRender.ts', 'src/ts/storage/imageGeometry.ts'],
}

function decodeText(text: Text) {
    if (typeof text === 'string') return text
    let value = ''
    for (const unit of text.u) value += String.fromCharCode(unit)
    return value
}
function wellFormed(text: string) {
    for (let index = 0; index < text.length; index++) {
        const unit = text.charCodeAt(index)
        if (unit >= 0xdc00 && unit <= 0xdfff) return false
        if (unit >= 0xd800 && unit <= 0xdbff) {
            const next = text.charCodeAt(index + 1)
            if (!(next >= 0xdc00 && next <= 0xdfff)) return false
            index++
        }
    }
    return true
}
const encodeText = (text: string): Text => wellFormed(text) ? text : { u: Array.from({ length: text.length }, (_, index) => text.charCodeAt(index)) }
// Numbers JSON cannot carry travel as their `String(...)`, and -0 (which both JSON and `String` turn into 0) as '-0'.
const encodeNumber = (value: number | undefined) => value === undefined ? null : Object.is(value, -0) ? '-0' : Number.isFinite(value) ? value : String(value)
const decodeDimension = (value: Dimension | undefined) => typeof value === 'string' ? Number(value) : value

function prepare() {
    const draft = {
        chaId: 'oracle-character', name: 'Oracle', type: 'character', image: '', firstMessage: '', alternateGreetings: [],
        customscript: [], emotionImages: [], additionalAssets: [], globalLore: [], triggerscript: [],
        chats: [{ message: [], note: '', name: 'Chat', localLore: [], id: 'oracle-chat', fmIndex: -1 }], chatPage: 0,
    }
    const database = normalizeDatabaseDefaults({ characters: [draft] } as unknown as Database)
    characterFormatUpdate(database.characters[0])
    setDatabase(database)
    selectedCharID.set(0)
    if (!startup.ready) {
        startup.ready = true
        for (const activate of startup.roots.splice(0)) activate()
    }
}

function renderStyle(entry: PostSanitizeCase) {
    const text = decodeText(entry.css ?? '')
    const payload = entry.payload ?? PolyfillBuffer.from(text).toString('hex')
    const from = vi.spyOn(PolyfillBuffer, 'from')
    const parse = vi.spyOn(css, 'parse')
    const stringify = vi.spyOn(css, 'stringify')
    const sanitize = vi.spyOn(DOMPurify, 'sanitize')
    trimMarkdown(`<p>x</p><risu-style>${payload}</risu-style><p>y</p>`, { returnCSSError: entry.returnCSSError ?? true })
    // `Buffer.from(hex, 'hex')` calls, whose encoding argument the spy's overload type leaves out.
    const hexes = from.mock.calls.map((call): readonly unknown[] => call).filter(call => call[1] === 'hex').map(call => String(call[0]))
    expect(hexes, entry.id).toEqual([payload])
    expect(parse.mock.calls.length, entry.id).toBe(1)
    const parsed = parse.mock.calls[0][0]
    const stringified = stringify.mock.results.length ? stringify.mock.results[0] : null
    // The sanitized body `trimMarkdown` swapped the element in, read after the swap. In the harness the paragraph that
    // opens the text comes out of the sanitizer as its bare text.
    const root = sanitize.mock.results[0].value as HTMLElement
    const nodes = Array.from(root.childNodes)
    expect(nodes.map(node => node.nodeName), entry.id).toEqual(['#text', nodes[1]?.nodeName === 'STYLE' ? 'STYLE' : '#text', 'P'])
    expect(nodes[0].textContent, entry.id).toBe('x')
    const replaced = nodes[1]
    const outcome = replaced.nodeName === 'STYLE' ? 'style' : 'fallback'
    const value = outcome === 'style' ? replaced.textContent ?? '' : (replaced as CharacterData).data
    // Errors the JS engine raises itself, whose text names engine internals.
    const engine = /^CSS ERROR: (TypeError|RangeError)\b/.exec(value)?.[1]
    return {
        payload: encodeText(hexes[0]),
        decoded: encodeText(parsed),
        stringified: stringified?.type === 'return' ? encodeText(stringified.value as string) : null,
        outcome,
        text: encodeText(value),
        ...(engine ? { engine } : {}),
    }
}

function renderHints(entry: PostSanitizeCase) {
    const registry = new DeferredInlayMarkerRegistry()
    for (const image of entry.images ?? []) {
        const source: BlobImageSource = {
            url: decodeText(image.url), contentHash: image.contentHash, width: decodeDimension(image.width), height: decodeDimension(image.height),
            recordDimensions: async () => undefined,
            metadata: { key: image.contentHash, kind: 'asset', size: image.size, mime: image.mime, name: image.name, ext: 'png' } as BlobImageSource['metadata'],
        }
        registry.rememberAssetImage(source)
    }
    const root = document.createElement('div')
    const elements = (entry.probes ?? []).map((probe) => {
        const element = document.createElement('img')
        element.setAttribute('src', decodeText(probe))
        root.append(element)
        return element
    })
    const previousCss = Object.getOwnPropertyDescriptor(globalThis, 'CSS')
    const supports = entry.reservation ?? false
    Object.defineProperty(globalThis, 'CSS', { value: { supports: () => supports }, configurable: true, writable: true })
    try {
        registry.applyAssetImageHints(root)
    } finally {
        if (previousCss) Object.defineProperty(globalThis, 'CSS', previousCss)
        else delete (globalThis as { CSS?: unknown }).CSS
    }
    const attribute = (element: Element, name: string) => {
        const value = element.getAttribute(name)
        return value === null ? null : encodeText(value)
    }
    return {
        probes: elements.map((element) => {
            const slot = element.getAttribute('data-risu-inlay-slot')
            const marker = slot === null ? undefined : registry.seal(slot)
            return {
                width: attribute(element, 'width'),
                height: attribute(element, 'height'),
                size: attribute(element, 'data-risu-image-size'),
                cssWidth: element.style.getPropertyValue('--risu-image-width'),
                cssHeight: element.style.getPropertyValue('--risu-image-height'),
                slot,
                inlay: marker ? {
                    id: encodeText(marker.id), type: marker.type, url: encodeText(marker.source.url), mime: marker.source.mime, name: marker.source.name,
                    size: marker.source.size, width: encodeNumber(marker.source.width), height: encodeNumber(marker.source.height),
                    objectUrl: marker.source.objectUrl, sourceType: marker.source.type,
                } : null,
            }
        }),
    }
}

afterEach(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

it('records the post-sanitize style swap and the asset image hints', () => {
    expect(globalThis.Buffer).toBe(PolyfillBuffer)
    prepare()
    const results: unknown[] = []
    for (const entry of set.cases) {
        const errors = vi.spyOn(console, 'error').mockImplementation(() => undefined)
        results.push(entry.kind === 'style' ? renderStyle(entry) : renderHints(entry))
        expect(errors.mock.calls.map(call => String(call[0])), entry.id).toEqual([])
        vi.restoreAllMocks()
    }
    expect(settleOracle(set, results, settle)).toMatch(/written|matched/)
}, 600_000)
