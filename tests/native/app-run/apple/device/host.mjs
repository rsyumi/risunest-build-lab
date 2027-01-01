// What the driver needs of Node, for the script engine of the test runner on a phone. `DeviceTests.m` gives `native`: sockets, files, timers and the app.
const { native } = globalThis
const shown = value => typeof value === 'string' ? value : value instanceof Error ? `${value}\n${value.stack}` : JSON.stringify(value)
globalThis.console ??= {}
for (const name of ['log', 'info', 'warn', 'error']) console[name] = (...values) => native.log(values.map(shown).join(' '))

const timers = new Map()
let sequence = 0
const later = (run, ms, repeat) => {
    const id = ++sequence
    timers.set(id, () => { if (repeat) native.timer(id, ms); else timers.delete(id); run() })
    native.timer(id, Math.max(0, ms || 0))
    return id
}
globalThis.setTimeout = (run, ms, ...values) => later(() => run(...values), ms)
globalThis.setInterval = (run, ms, ...values) => later(() => run(...values), ms, true)
globalThis.clearTimeout = globalThis.clearInterval = id => { timers.delete(id) }
globalThis.performance ??= { now: () => native.now() }
globalThis.structuredClone ??= value => JSON.parse(JSON.stringify(value))

/** The address of a request or of a file beside the driver. */
globalThis.URL ??= class {
    constructor(address, base = '') {
        const [, origin = '', rest] = /^([a-z]+:\/\/[^/?#]*)?(.*)$/is.exec(/^[a-z]+:/i.test(address) ? address : /^[a-z]+:\/\/[^/?#]*/i.exec(base)?.[0] + (address.startsWith('/') ? '' : '/') + address)
        const [, pathname, search = ''] = /^([^?#]*)(\?[^#]*)?/.exec(rest)
        Object.assign(this, { origin, pathname: pathname || '/', search, href: origin + rest })
    }
    toString() { return this.href }
}

const letters = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/'
const values = Object.fromEntries([...letters].map((letter, index) => [letter, index]))
const binary = {
    utf8: text => unescape(encodeURIComponent(text)),
    latin1: text => text,
    hex: text => text.replace(/../g, pair => String.fromCharCode(parseInt(pair, 16))),
    base64(text) {
        let result = '', bits = 0, count = 0
        for (const letter of text) {
            if (values[letter] === undefined) continue
            bits = (bits << 6 | values[letter]) & 0xffffff
            count += 6
            if (count >= 8) { count -= 8; result += String.fromCharCode(bits >> count & 255) }
        }
        return result
    },
}
/** As much of Node's buffer as the driver uses. */
export class Buffer extends Uint8Array {
    static alloc(size, fill = 0) { return new Buffer(size).fill(fill) }
    static from(value, encoding = 'utf8') {
        if (typeof value !== 'string') return super.from(value)
        const text = binary[encoding](value), bytes = new Buffer(text.length)
        for (let index = 0; index < text.length; index++) bytes[index] = text.charCodeAt(index)
        return bytes
    }
    static concat(list) {
        const filled = list.filter(({ length }) => length)
        // A text from a socket stays a text.
        if (filled.length === 1 && filled[0] instanceof Text) return filled[0]
        const bytes = new Buffer(filled.reduce((sum, { length }) => sum + length, 0))
        let at = 0
        for (const part of filled) { bytes.set(part, at); at += part.length }
        return bytes
    }
    static byteLength(text) { return binary.utf8(text).length }
    toString(encoding = 'utf8', from = 0, to = this.length) {
        let text = ''
        for (let at = from; at < to; at += 8192) text += String.fromCharCode(...super.subarray(at, Math.min(to, at + 8192)))
        if (encoding === 'latin1') return text
        if (encoding === 'hex') return [...text].map(char => char.charCodeAt(0).toString(16).padStart(2, '0')).join('')
        if (encoding !== 'base64') return decodeURIComponent(escape(text))
        let result = ''
        for (let at = 0; at < text.length; at += 3) {
            const [a, b, c] = [0, 1, 2].map(step => text.charCodeAt(at + step)), bits = a << 16 | (b || 0) << 8 | (c || 0)
            result += letters[bits >> 18] + letters[bits >> 12 & 63] + (at + 1 < text.length ? letters[bits >> 6 & 63] : '=') + (at + 2 < text.length ? letters[bits & 63] : '=')
        }
        return result
    }
    get view() { return new DataView(this.buffer, this.byteOffset, this.byteLength) }
    readUInt32BE(at = 0) { return this.view.getUint32(at) }
    readUInt32LE(at = 0) { return this.view.getUint32(at, true) }
    writeUInt32BE(value, at = 0) { this.view.setUint32(at, value); return at + 4 }
    copy(target, at = 0) { target.set(this, at); return this.length }
}
globalThis.Buffer = Buffer
/** A whole text that came from a socket, with its length in bytes. */
class Text {
    constructor(text, length) { Object.assign(this, { text, length }) }
    includes() { return true }
    toString() { return this.text }
}

class Emitter {
    listeners = {}
    on(name, run) { (this.listeners[name] ??= []).push(run); return this }
    once(name, run) { const once = (...values) => { this.off(name, once); run(...values) }; return this.on(name, once) }
    off(name, run) { this.listeners[name] = this.listeners[name]?.filter(known => known !== run) }
    emit(name, ...values) { for (const run of [...this.listeners[name] ?? []]) run(...values) }
}

const servers = new Map(), peers = new Map()
class Server extends Emitter {
    constructor(kind) { super(); this.kind = kind }
    listen(_, __, ready) { const [id, port] = native.listen(this.kind); this.id = id; this.port = port; servers.set(id, this); setTimeout(() => ready?.()) ; return this }
    address() { return { port: this.port } }
    close(done) { if (this.id) native.unlisten(this.id); servers.delete(this.id); setTimeout(() => done?.()); return this }
    closeAllConnections() { for (const [id, { server }] of peers) if (server === this) native.close(id) }
}
class Socket extends Emitter {
    constructor(server, id) { super(); Object.assign(this, { server, id, closed: false }) }
    write(text) { native.send(this.id, text, 'raw') }
    close() { native.close(this.id) }
    destroy() { native.close(this.id) }
}
class Response extends Emitter {
    destroyed = false
    writableFinished = false
    constructor(peer) { super(); this.peer = peer }
    writeHead(status, headers = {}) { this.head = { status, headers } }
    flushHeaders() { this.write('') }
    begin(extra) {
        if (this.begun) return
        this.begun = true
        const { status, headers } = this.head ?? { status: 200, headers: {} }
        native.send(this.peer.id, `HTTP/1.1 ${status} Answer\r\n${Object.entries({ ...headers, ...extra }).map(([name, value]) => `${name}: ${value}\r\n`).join('')}\r\n`, 'raw')
    }
    write(text) {
        if (this.destroyed) return
        this.begin({ 'transfer-encoding': 'chunked' })
        if (text) native.send(this.peer.id, text, 'chunk')
    }
    end(text = '') {
        if (this.destroyed) return
        if (this.begun) { if (text) this.write(text); native.send(this.peer.id, '', 'last') }
        else { this.begin(this.head?.status === 204 ? {} : { 'content-length': Buffer.byteLength(text) }); if (text) native.send(this.peer.id, text, 'raw') }
        this.writableFinished = true
        this.peer.response = undefined
        setTimeout(() => this.emit('close'))
    }
    destroy() { native.close(this.peer.id) }
    gone() { if (this.writableFinished) return; this.destroyed = true; this.emit('close') }
}

/** Everything that happens outside comes in here, one thing after another. */
globalThis.__fire = id => timers.get(id)?.()
globalThis.__socket = (event, serverId, id, value, length) => {
    const server = servers.get(serverId)
    if (event === 'open') {
        const peer = server?.kind === 'lines' ? new Socket(server, id) : { server, id }
        peers.set(id, peer)
        if (!server) native.close(id)
        else if (server.kind === 'lines') server.emit('connection', peer)
        return
    }
    const peer = peers.get(id)
    if (!peer) return
    if (event === 'lines') peer.emit('data', new Text(value, length))
    if (event === 'request') {
        const response = peer.response = new Response(peer), { length: size, ...request } = JSON.parse(length)
        server?.answer({ ...request, async *[Symbol.asyncIterator]() { if (value) yield new Text(value, size) } }, response)
    }
    if (event === 'closed') {
        peers.delete(id)
        if (peer instanceof Socket) { peer.closed = true; peer.emit('close') } else peer.response?.gone()
    }
}

const same = (a, b) => {
    if (Object.is(a, b)) return true
    if (typeof a !== 'object' || typeof b !== 'object' || !a || !b || Object.getPrototypeOf(a) !== Object.getPrototypeOf(b)) return false
    if (a instanceof Date) return a.getTime() === b.getTime()
    if (a instanceof RegExp) return String(a) === String(b)
    if (a instanceof Set) return a.size === b.size && [...a].every(value => b.has(value) || [...b].some(other => same(value, other)))
    if (a instanceof Map) return a.size === b.size && [...a].every(([key, value]) => b.has(key) && same(value, b.get(key)))
    const keys = Object.keys(a)
    return keys.length === Object.keys(b).length && keys.every(key => Object.hasOwn(b, key) && same(a[key], b[key]))
}
const told = value => { const text = JSON.stringify(value) ?? String(value); return text.length > 500 ? `${text.slice(0, 500)}...` : text }
const fail = (message, otherwise) => {
    if (message instanceof Error) throw message
    throw Object.assign(new Error(message ?? otherwise), { code: 'ERR_ASSERTION' })
}
export const assert = Object.assign((value, message) => { if (!value) fail(message, `${told(value)} is not true`) }, {
    ok(value, message) { if (!value) fail(message, `${told(value)} is not true`) },
    equal(a, b, message) { if (!Object.is(a, b)) fail(message && `${message}: ${told(a)}, expected ${told(b)}`, `${told(a)}, expected ${told(b)}`) },
    notEqual(a, b, message) { if (Object.is(a, b)) fail(message, `both are ${told(a)}`) },
    deepEqual(a, b, message) { if (!same(a, b)) fail(message && `${message}: ${told(a)}, expected ${told(b)}`, `${told(a)}, expected ${told(b)}`) },
    match(text, pattern, message) { if (!pattern.test(text)) fail(message, `${told(text)} does not match ${pattern}`) },
})

/** Leaves the script where Node would end the process. */
export class Exit extends Error {}
export const process = globalThis.process = {
    platform: 'ios', env: {}, argv: [], exitCode: 0,
    exit(code = process.exitCode) { native.finish(code); throw new Exit('the end of the driver') },
}

const parts = path => path.split('/').filter(part => part && part !== '.')
const join = (...paths) => {
    const found = []
    for (const part of parts(paths.join('/'))) if (part === '..') found.pop(); else found.push(part)
    return `${paths[0]?.startsWith('/') ? '/' : ''}${found.join('/')}`
}
const crcs = Array.from({ length: 256 }, (_, index) => { for (let bit = 0; bit < 8; bit++) index = index & 1 ? index >>> 1 ^ 0xedb88320 : index >>> 1; return index >>> 0 })
/** A stream of the kind that holds its content as it is. */
function deflateSync(data) {
    const blocks = [Buffer.from([0x78, 0x01])]
    let a = 1, b = 0
    for (const byte of data) { a = (a + byte) % 65521; b = (b + a) % 65521 }
    for (let at = 0; at === 0 || at < data.length; at += 65535) {
        const part = data.subarray(at, at + 65535), size = part.length
        blocks.push(Buffer.from([at + 65535 >= data.length ? 1 : 0, size & 255, size >> 8, ~size & 255, ~size >> 8 & 255]), part)
    }
    const sum = Buffer.alloc(4)
    sum.writeUInt32BE((b * 65536 + a) >>> 0)
    return Buffer.concat([...blocks, sum])
}
/** Stands for what a phone does not have. */
export const absent = name => function () { throw new Error(`${name} is not there on a phone`) }

/** What a phone has of the modules of Node. */
export const modules = {
    'node:assert/strict': { default: assert },
    'node:timers/promises': { setTimeout: (ms, value) => new Promise(accept => setTimeout(accept, ms, value)) },
    'node:http': { createServer: answer => Object.assign(new Server('http'), { answer }) },
    'node:net': { createServer: () => new Server('lines') },
    'node:crypto': {
        createHash: () => { let held = ''; return { update(value) { held += typeof value === 'string' ? binary.utf8(value) : value.toString('latin1'); return this }, digest: () => native.sha256(held) } },
        webcrypto: {},
    },
    'node:zlib': { crc32: bytes => { let sum = 0xffffffff; for (const byte of bytes) sum = crcs[(sum ^ byte) & 255] ^ sum >>> 8; return (sum ^ 0xffffffff) >>> 0 }, deflateSync },
    'node:fs': {
        mkdirSync: path => native.makeFolder(path),
        writeFileSync: (path, data) => typeof data === 'string' ? native.write(path, data, false) : native.write(path, data.toString('base64'), true),
        // A file that belongs to the checkout stays there.
        readFileSync: path => path instanceof URL ? Buffer.alloc(0) : native.read(path),
        existsSync: path => native.size(path) >= 0,
        statSync: path => ({ size: native.size(path) }),
        readdirSync: path => native.files(path).map(file => ({ name: file.split('/').at(-1), parentPath: join(path, file, '..'), isFile: () => true, isDirectory: () => false })),
        realpathSync: path => path,
    },
    'node:path': { join, resolve: (...paths) => join('/', ...paths), dirname: path => join(path, '..'), basename: path => parts(path).at(-1) ?? '' },
    'node:util': {
        isDeepStrictEqual: same, promisify: () => absent('a process'),
        parseArgs({ options }) {
            const values = Object.fromEntries(Object.entries(options).filter(([, { default: value }]) => value !== undefined).map(([name, { default: value }]) => [name, value]))
            for (const entry of process.argv) { const [, name, value] = /^--([^=]+)=?(.*)$/s.exec(entry); if (!options[name]) throw new Error(`unknown option ${name}`); values[name] = options[name].type === 'boolean' || value }
            return { values }
        },
    },
    'node:url': { fileURLToPath: String, pathToFileURL: path => new URL(`file://${path}`) },
    'node:os': { homedir: () => '/', tmpdir: () => '/tmp' },
}
