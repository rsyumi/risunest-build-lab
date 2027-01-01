import { bytesOf } from './globals.mjs'
const host = globalThis.__host

export function createHash(kind) {
    if (kind !== 'sha256') throw new Error(`no ${kind} on a phone`)
    const parts = []
    return {
        update(value) { parts.push(Buffer.from(bytesOf(value))); return this },
        digest(encoding) { const text = host.sha256(bytesOf(Buffer.concat(parts))); return encoding === 'hex' ? text : Buffer.from(text, 'hex') },
    }
}
let count = 0
export const randomUUID = () => `00000000-0000-4000-8000-${(Date.now() % 1e8 * 1e4 + ++count).toString(16).padStart(12, '0')}`
export const createDecipheriv = () => { throw new Error('not available on a phone') }
export const webcrypto = globalThis.crypto
