import { Connection, Pieces } from './tcp.mjs'
const host = globalThis.__host

function open(address, take) {
    const { host: name, port, pathname, search } = new URL(address)
    const connection = new Connection(host.connect(Number(port)), take)
    return { connection, name, path: pathname + search }
}

/** One GET with a body of a known length, as the debugger's list of pages is. */
globalThis.fetch = (address, { signal } = {}) => new Promise((resolve, reject) => {
    const pieces = new Pieces()
    let head, settled = false
    const settle = (run, value) => { if (settled) return; settled = true; clearTimeout(timer); connection.destroy(); run(value) }
    const timer = signal?.ms && setTimeout(() => settle(reject, new Error('The operation was aborted due to timeout')), signal.ms)
    const { connection, name, path } = open(address, (kind, value) => {
        if (kind === 'open') connection.write(`GET ${path} HTTP/1.1\r\nHost: ${name}\r\nConnection: close\r\n\r\n`)
        else if (kind === 'fail') settle(reject, new Error(`fetch failed: ${value}`))
        else if (kind === 'data' || kind === 'end') {
            if (kind === 'data') pieces.push(value)
            head ??= pieces.length ? pieces.head() : undefined
            const size = head && Number(head.headers['content-length'] ?? pieces.length)
            if (head && (kind === 'end' || head.headers['content-length'] && pieces.length >= size)) {
                const text = host.decode(pieces.take(Math.min(size, pieces.length)).slice()), status = Number(head.first.split(' ')[1])
                settle(resolve, { ok: status < 400, status, text: async () => text, json: async () => JSON.parse(text) })
            } else if (kind === 'end') settle(reject, new Error('fetch failed: no answer'))
        }
    })
})

/** The side of a browser, for messages of text. */
globalThis.WebSocket = class WebSocket {
    #connection
    #pieces = new Pieces()
    #parts = []
    #open = false
    #closed = false
    constructor(address) {
        const { connection, name, path } = open(address, (kind, value) => {
            if (kind === 'open') connection.write(`GET ${path} HTTP/1.1\r\nHost: ${name}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: YXBwLXJ1bi1waG9uZS1rZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n`)
            else if (kind === 'data') { this.#pieces.push(value); this.#read() }
            else if (kind === 'end' || kind === 'fail') { if (!this.#open) this.onerror?.({ message: value }); this.#end() }
        })
        this.#connection = connection
    }
    #read() {
        if (!this.#open) {
            const head = this.#pieces.head()
            if (!head) return
            if (!/ 101 /.test(head.first)) { this.onerror?.({ message: head.first }); this.#end(); return }
            this.#open = true
            this.onopen?.({})
        }
        for (;;) {
            if (this.#pieces.length < 2) return
            const [first, second] = this.#pieces.peek(2), short = second & 127, extra = short === 126 ? 2 : short === 127 ? 8 : 0
            if (this.#pieces.length < 2 + extra) return
            const size = extra ? this.#pieces.peek(2 + extra).subarray(2).reduce((sum, byte) => sum * 256 + byte, 0) : short
            if (this.#pieces.length < 2 + extra + size) return
            this.#pieces.take(2 + extra)
            const data = size ? this.#pieces.take(size) : new Uint8Array(0), kind = first & 15
            if (kind === 8) { this.#end(); return }
            if (kind === 9) { this.#write(10, data); continue }
            if (kind === 10) continue
            this.#parts.push(data)
            if (!(first & 128)) continue
            const whole = Buffer.concat(this.#parts.splice(0))
            this.onmessage?.({ data: whole.toString() })
        }
    }
    /** A frame whose mask is zero, which leaves the bytes as they are. */
    #write(kind, data) {
        const size = data.length, head = size < 126 ? [size] : size < 65_536 ? [126, size >> 8, size & 255] : [127, 0, 0, 0, 0, size >>> 24, size >>> 16 & 255, size >>> 8 & 255, size & 255]
        head[0] |= 128
        this.#connection.write(Buffer.concat([Buffer.from([128 | kind, ...head, 0, 0, 0, 0]), data]))
    }
    send(text) { if (!this.#closed) this.#write(1, Buffer.from(text)) }
    close() { if (!this.#closed) { this.#write(8, new Uint8Array(0)); this.#end() } }
    #end() {
        if (this.#closed) return
        this.#closed = true
        this.#connection.destroy()
        this.onclose?.({})
    }
}
