import { bytesOf } from './globals.mjs'
const host = globalThis.__host

export const crc32 = (value, before = 0) => host.crc32(bytesOf(value), before)
/** A stream of stored blocks, which every reader takes. */
export function deflateSync(value) {
    const data = bytesOf(value), parts = [Buffer.from([0x78, 0x01])]
    for (let at = 0; at === 0 || at < data.length; at += 65_535) {
        const part = data.subarray(at, at + 65_535), size = part.length
        parts.push(Buffer.from([at + size >= data.length ? 1 : 0, size & 255, size >> 8, ~size & 255, ~size >> 8 & 255]), part)
    }
    const sum = Buffer.alloc(4)
    sum.writeUInt32BE(host.adler32(data))
    return Buffer.concat([...parts, sum])
}
export const inflateSync = () => { throw new Error('not available on a phone') }
