// What a bundle of the app checks needs of the globals of Node.js, made from `__host` of `../host`. Imported first.
const host = globalThis.__host
const wellFormed = text => { const value = String(text); return value.toWellFormed?.() ?? value }

/** Callbacks for the events of one connection, listener or program of the host. */
const listeners = new Map()
/** Events that came before somebody asked for them. */
const early = new Map()
export function onEvents(id, take) {
    listeners.set(id, take)
    for (const event of early.get(id) ?? []) take(...event)
    early.delete(id)
}
export const noEvents = id => { listeners.delete(id) }
globalThis.__event = (id, ...event) => {
    const take = listeners.get(id)
    if (take) take(...event)
    else early.set(id, [...(early.get(id) ?? []), event])
}

const timers = new Map()
let timerCount = 0
function timer(run, ms, repeat, values) {
    const id = ++timerCount, every = Math.max(1, Number(ms) || 0)
    const entry = { at: host.elapsed() + every, every, repeat, run: () => run(...values) }
    timers.set(id, entry)
    return { id, ref() { return this }, unref() { return this } }
}
/** Runs the timer that is due first and says in how many ms the next one is. */
globalThis.__tick = () => {
    let first, key
    for (const [id, entry] of timers) if (!first || entry.at < first.at) { first = entry; key = id }
    if (!first) return 60_000
    const wait = first.at - host.elapsed()
    if (wait > 0) return wait
    if (first.repeat) first.at = host.elapsed() + first.every
    else timers.delete(key)
    first.run()
    return 0
}
const stopTimer = handle => { if (handle) timers.delete(handle.id ?? handle) }
// The engine knows no language, so it would leave out the commas of an English number.
Number.prototype.toLocaleString = function () { return String(this).replace(/^-?\d+/, whole => whole.replace(/\B(?=(\d{3})+$)/g, ',')) }
Object.assign(globalThis, {
    setTimeout: (run, ms, ...values) => timer(run, ms, false, values), clearTimeout: stopTimer,
    setInterval: (run, ms, ...values) => timer(run, ms, true, values), clearInterval: stopTimer,
    setImmediate: (run, ...values) => timer(run, 0, false, values), clearImmediate: stopTimer,
})
Date.now = () => Math.floor(host.now())
const began = host.now() - host.elapsed()
globalThis.performance = { timeOrigin: began, now: () => host.elapsed() }

export function inspect(value, depth = 4) {
    if (typeof value === 'string') return value
    if (value instanceof Error) return value.stack ? `${value.name}: ${value.message}\n${value.stack}` : String(value)
    const seen = new Set()
    const text = JSON.stringify(value, (_, inner) => {
        if (typeof inner === 'function') return `[function ${inner.name}]`
        if (typeof inner === 'bigint') return `${inner}n`
        if (inner instanceof Map) return [...inner]
        if (inner && typeof inner === 'object') { if (seen.has(inner)) return '[again]'; seen.add(inner) }
        return inner
    }, depth > 4 ? 1 : undefined)
    return text ?? String(value)
}
const say = (...values) => host.say(values.map(value => inspect(value)).join(' '))
globalThis.console = { log: say, info: say, debug: say, warn: say, error: say }

/** The bytes of Node.js, as far as the checks use them. */
export class Buffer extends Uint8Array {
    static from(value, encoding = 'utf8', length) {
        if (typeof value === 'string') {
            if (encoding === 'base64' || encoding === 'base64url') return wrap(host.from_base64(value))
            if (encoding === 'hex') return wrap(Uint8Array.from(value.match(/../g) ?? [], pair => parseInt(pair, 16)))
            if (encoding === 'latin1' || encoding === 'binary' || encoding === 'ascii') return wrap(Uint8Array.from(value, letter => letter.charCodeAt(0) & 255))
            return wrap(host.encode(wellFormed(value)))
        }
        if (value instanceof ArrayBuffer) return new Buffer(value, Number(encoding) || 0, length)
        const copy = new Buffer(value.length)
        copy.set(value)
        return copy
    }
    static alloc(size) { return new Buffer(size) }
    static isBuffer(value) { return value instanceof Buffer }
    static byteLength(text) { return Buffer.from(text).length }
    static concat(list, size = list.reduce((sum, part) => sum + part.length, 0)) {
        const whole = new Buffer(size)
        let at = 0
        for (const part of list) { whole.set(part, at); at += part.length }
        return whole
    }
    get #view() { return new DataView(this.buffer, this.byteOffset, this.byteLength) }
    toString(encoding = 'utf8', from = 0, to = this.length) {
        const part = from || to !== this.length ? this.subarray(from, to) : this
        if (encoding === 'base64') return host.to_base64(plain(part))
        if (encoding === 'hex') return Array.prototype.map.call(part, byte => byte.toString(16).padStart(2, '0')).join('')
        if (encoding === 'latin1' || encoding === 'binary' || encoding === 'ascii') return Array.prototype.map.call(part, byte => String.fromCharCode(byte)).join('')
        return host.decode(plain(part))
    }
    equals(other) { return this.length === other.length && this.every((byte, index) => byte === other[index]) }
    copy(target, at = 0, from = 0, to = this.length) { target.set(this.subarray(from, to), at); return to - from }
    writeUInt32BE(value, at = 0) { this.#view.setUint32(at, value); return at + 4 }
    writeUInt32LE(value, at = 0) { this.#view.setUint32(at, value, true); return at + 4 }
    readUInt32BE(at = 0) { return this.#view.getUint32(at) }
    readUInt32LE(at = 0) { return this.#view.getUint32(at, true) }
}
const wrap = bytes => new Buffer(bytes.buffer, bytes.byteOffset, bytes.length)
/** The same bytes as the kind of array that the host takes. */
export const plain = bytes => new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength)
export const bytesOf = value => plain(typeof value === 'string' ? Buffer.from(value) : value)
globalThis.Buffer = Buffer
globalThis.TextEncoder = class { encode(text = '') { return host.encode(wellFormed(text)) } }
globalThis.TextDecoder = class { decode(bytes) { return bytes ? host.decode(bytes instanceof ArrayBuffer ? new Uint8Array(bytes) : plain(bytes)) : '' } }
globalThis.atob = text => Buffer.from(text, 'base64').toString('latin1')
globalThis.btoa = text => Buffer.from(text, 'latin1').toString('base64')

globalThis.URL = class URL {
    constructor(address, base) {
        let value = String(address)
        if (!/^[a-z][a-z0-9+.-]*:/i.test(value)) {
            const { origin, protocol, pathname } = new URL(base), path = value.startsWith('/') ? value : pathname.replace(/[^/]*$/, '') + value
            value = `${protocol === 'file:' ? 'file://' : origin}${path}`
        }
        const [, protocol, host = '', path = '/', search = '', hash = ''] = /^([a-z][a-z0-9+.-]*:)(?:\/\/([^/?#]*))?([^?#]*)(\?[^#]*)?(#.*)?$/i.exec(value)
        const parts = []
        for (const part of path.split('/').slice(1)) { if (part === '..') parts.pop(); else if (part !== '.') parts.push(part) }
        Object.assign(this, { protocol, host, hostname: host.replace(/:\d+$/, ''), port: /:(\d+)$/.exec(host)?.[1] ?? '', pathname: `/${parts.join('/')}`, search, hash, origin: `${protocol}//${host}` })
        this.href = `${protocol}//${host}${this.pathname}${search}${hash}`
    }
    toString() { return this.href }
}

globalThis.AbortSignal = { timeout: ms => ({ ms }) }

const [, ...words] = host.arguments()
globalThis.process = {
    argv: ['app-run-host', ...words], platform: 'android', pid: 0, exitCode: undefined,
    env: new Proxy({}, { get: (_, name) => typeof name === 'string' ? host.variable(name) ?? undefined : undefined, ownKeys: () => [] }),
    exit: code => host.leave(code ?? globalThis.process.exitCode ?? 0), cwd: () => '/data/local/tmp', on() { return this }, once() { return this },
    hrtime: { bigint: () => BigInt(Math.round(host.elapsed() * 1e6)) }, stdout: { write: text => host.say(String(text).replace(/\n$/, '')) },
}
