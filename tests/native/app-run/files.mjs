import assert from 'node:assert/strict'
import { webcrypto } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { crc32 } from 'node:zlib'
import { decompressSync, unzipSync } from 'fflate'
import { decode } from 'msgpackr'

const unpacked = readFileSync(new URL('../../../src/ts/rpack/rpack_map.bin', import.meta.url)).subarray(256)
const readPack = bytes => Uint8Array.from(bytes, byte => unpacked[byte])

/** The chunks of a PNG whose frames and checksums are whole. */
export function pngChunks(bytes) {
    assert.deepEqual([...bytes.subarray(0, 8)], [137, 80, 78, 71, 13, 10, 26, 10], 'the start of a PNG')
    const chunks = []
    for (let at = 8; at < bytes.length;) {
        const length = bytes.readUInt32BE(at)
        const body = bytes.subarray(at + 4, at + 8 + length)
        assert.equal(bytes.readUInt32BE(at + 8 + length), crc32(body), 'the checksum of a chunk')
        chunks.push({ type: body.toString('latin1', 0, 4), data: body.subarray(4) })
        at += length + 12
    }
    assert.equal(chunks.at(-1).type, 'IEND')
    return chunks
}

/** The card inside a PNG. */
export function pngCard(bytes) {
    const texts = pngChunks(bytes).filter(({ type }) => type === 'tEXt').map(({ data }) => data.toString('latin1'))
    const found = texts.filter(value => value.startsWith('ccv3\0'))
    assert.equal(found.length, 1, 'one card in the picture')
    return JSON.parse(Buffer.from(found[0].slice(5), 'base64').toString('utf8'))
}

/** The preset inside a `.risup` file. */
export async function risupPreset(bytes) {
    const { type, preset } = decode(decompressSync(readPack(bytes)))
    assert.equal(type, 'preset')
    const key = await webcrypto.subtle.importKey('raw', await webcrypto.subtle.digest('SHA-256', Buffer.from('risupreset')), 'AES-GCM', false, ['decrypt'])
    return decode(new Uint8Array(await webcrypto.subtle.decrypt({ name: 'AES-GCM', iv: new Uint8Array(12) }, key, preset)))
}

/** The card and the module inside a `.charx` file. */
export function charxModule(bytes) {
    const entries = unzipSync(bytes)
    const module = Buffer.from(entries['module.risum'])
    assert.deepEqual([...module.subarray(0, 2)], [111, 0], 'the start of a module')
    const { type, module: value } = JSON.parse(Buffer.from(readPack(module.subarray(6, 6 + module.readUInt32LE(2)))).toString('utf8'))
    assert.equal(type, 'risuModule')
    return { names: Object.keys(entries), card: JSON.parse(Buffer.from(entries['card.json']).toString('utf8')), module: value }
}
