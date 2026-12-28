// Writes the synthetic case files of the inlay-provider oracle (tests/fixtures/rust-core/inlay-provider/*.cases.json).
// Add cases here, run `node benchmarks/rust-core-oracles/inlay-provider.cases.mjs [output directory]`, then regenerate
// the expected files with RUST_CORE_ORACLE_WRITE=1.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const dir = process.argv[2] ?? resolve(dirname(fileURLToPath(import.meta.url)), '../../tests/fixtures/rust-core/inlay-provider')
mkdirSync(dir, { recursive: true })

function write(set, cases) {
    const ids = new Set()
    for (const entry of cases) { if (ids.has(entry.id)) throw new Error(`duplicate ${set} ${entry.id}`); ids.add(entry.id) }
    const text = `{"schema": 1, "cases": [\n${cases.map(entry => JSON.stringify(entry)).join(',\n')}\n]}\n`
    if (text.includes('\r')) throw new Error('CR in cases')
    writeFileSync(join(dir, `${set}.cases.json`), text)
    console.log(set, cases.length)
}

// --- decisions: inlayImageForProvider on one stored image ---
// `format` names the bytes: png, jpeg, webp, gif (one frame), apng, animated-webp, avif, or damaged (a PNG signature
// that no decoder reads). `width` x `height` is the size the WebView decodes it at; `aliasWidth` and `aliasHeight` are
// the stored dimensions the caller passes, null when none are stored. `stillFrame` and `quality` are the settings,
// null when unset. `decodeFails` makes the WebView decoder reject the bytes. `dataUri: false` stores text that is not a
// data URI.
function decision(id, { mime = 'image/png', format = 'png', width = 40, height = 20, aliasWidth = null, aliasHeight = null,
    stillFrame = true, quality = 85, decodeFails = false, dataUri = true }) {
    return { id, dataUri, mime, format, width, height, aliasWidth, aliasHeight, stillFrame, quality, decodeFails }
}
const dims = (width, height) => ({ width, height, aliasWidth: width, aliasHeight: height })
const decisions = [
    decision('png-800x600-with-dims', { ...dims(800, 600) }),
    decision('png-without-dims-under-budget', { width: 1000, height: 1000 }),
    decision('png-without-dims-at-budget', { width: 1024, height: 1024 }),
    decision('png-without-dims-over-budget', { width: 1100, height: 1000 }),
    decision('png-without-dims-one-row-over', { width: 1024, height: 1025 }),
    decision('png-3000x2000-with-dims', { ...dims(3000, 2000) }),
    decision('jpeg-3000x2000-with-dims', { mime: 'image/jpeg', format: 'jpeg', ...dims(3000, 2000) }),
    decision('png-1025x1025', { width: 1025, height: 1025 }),
    decision('png-1000x333-with-dims', { ...dims(1000, 333) }),
    decision('gif-1000x333', { mime: 'image/gif', format: 'gif', width: 1000, height: 333 }),
    decision('png-200000x10', { width: 200000, height: 10 }),
    decision('png-1x2000000', { width: 1, height: 2000000 }),
    decision('png-1x1048577', { width: 1, height: 1048577 }),
    decision('gif-still-frame-on', { mime: 'image/gif', format: 'gif' }),
    decision('gif-still-frame-off', { mime: 'image/gif', format: 'gif', stillFrame: false }),
    decision('gif-still-frame-unset', { mime: 'image/gif', format: 'gif', stillFrame: null }),
    decision('gif-over-budget', { mime: 'image/gif', format: 'gif', width: 2000, height: 1000 }),
    decision('animated-webp', { mime: 'image/webp', format: 'animated-webp' }),
    decision('animated-webp-still-frame-off', { mime: 'image/webp', format: 'animated-webp', stillFrame: false }),
    decision('apng', { format: 'apng', ...dims(40, 20) }),
    decision('apng-still-frame-off', { format: 'apng', ...dims(40, 20), stillFrame: false }),
    decision('avif', { mime: 'image/avif', format: 'avif', width: 640, height: 480 }),
    decision('not-a-data-uri', { dataUri: false }),
    decision('decode-failure', { format: 'damaged', decodeFails: true }),
    decision('quality-1', { mime: 'image/gif', format: 'gif', quality: 1 }),
    decision('quality-85', { mime: 'image/gif', format: 'gif', quality: 85 }),
    decision('quality-100', { mime: 'image/gif', format: 'gif', quality: 100 }),
    decision('quality-unset', { mime: 'image/gif', format: 'gif', quality: null }),
    decision('webp-without-dims', { mime: 'image/webp', format: 'webp' }),
    decision('gif-bytes-under-png-type', { format: 'gif', ...dims(40, 20) }),
    decision('png-bytes-under-bmp-type', { mime: 'image/bmp', ...dims(64, 48) }),
    decision('png-zero-stored-width', { width: 640, height: 480, aliasWidth: 0, aliasHeight: 480 }),
    decision('png-stored-dims-oversized-decoded-small', { width: 800, height: 600, aliasWidth: 2000, aliasHeight: 2000 }),
    decision('png-upper-case-type', { mime: 'IMAGE/PNG', ...dims(800, 600) }),
]
write('decisions', decisions)

// --- targets: the size the canvas path draws an undimensioned PNG at ---
const pairs = [
    [1024, 1024], [1024, 1025], [1025, 1024], [1025, 1025], [1023, 1026], [1, 1048576], [1, 1048577], [1048577, 1],
    [2, 524288], [2, 524289], [3, 349526], [4096, 256], [4096, 257], [3000, 2000], [2000, 3000], [4000, 3000],
    [6000, 4000], [8192, 8192], [16384, 64], [16383, 65], [7, 149797], [12345, 678], [999, 1051], [1100, 1000],
    [1920, 1080], [2560, 1440], [3840, 2160], [7680, 4320], [1000, 333], [3000, 999], [1449, 724], [1448, 725],
    [65535, 17], [50000, 21], [21, 50000], [101, 10383], [10383, 101], [3333, 3333], [1337, 4242], [2049, 513],
]
write('targets', pairs.map(([width, height]) => ({ id: `${width}x${height}`, width, height })))
