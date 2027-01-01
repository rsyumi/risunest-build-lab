import { EventEmitter } from './events.mjs'
import { onEvents } from './globals.mjs'
import { Connection, Pieces } from './tcp.mjs'
const host = globalThis.__host

/** One request with its whole body. */
class Request extends EventEmitter {
    constructor(method, url, headers, body) {
        super()
        Object.assign(this, { method, url, headers, body })
    }
    async *[Symbol.asyncIterator]() { if (this.body.length) yield Buffer.from(this.body) }
}

/** An answer with its length or in chunks, after which the connection ends. */
class Response extends EventEmitter {
    destroyed = false
    writableFinished = false
    headersSent = false
    #head
    #chunked = false
    #ended = false
    constructor(connection) { super(); this.connection = connection }
    writeHead(status, headers = {}) { this.#head = { status, headers }; return this }
    flushHeaders() {
        if (this.headersSent) return
        this.headersSent = true
        const { status, headers } = this.#head ?? { status: 200, headers: {} }
        this.#chunked = headers['content-length'] === undefined
        this.connection.write(`HTTP/1.1 ${status} Status\r\n${Object.entries({ ...headers, ...(this.#chunked ? { 'transfer-encoding': 'chunked' } : {}), connection: 'close' }).map(([name, value]) => `${name}: ${value}\r\n`).join('')}\r\n`)
    }
    write(data) {
        if (this.destroyed) return false
        this.flushHeaders()
        const bytes = Buffer.from(data)
        return !bytes.length || this.connection.write(this.#chunked ? Buffer.concat([Buffer.from(`${bytes.length.toString(16)}\r\n`), bytes, Buffer.from('\r\n')]) : bytes)
    }
    end(data) {
        if (this.destroyed || this.#ended) return this
        this.#ended = true
        if (!this.headersSent) this.writeHead(this.#head?.status ?? 200, { ...this.#head?.headers, 'content-length': data ? Buffer.byteLength(data) : 0 })
        if (data) this.write(data)
        else this.flushHeaders()
        if (this.#chunked) this.connection.write('0\r\n\r\n')
        this.connection.finish()
        return this
    }
    destroy() { this.close(); return this }
    close() {
        if (this.destroyed) return
        this.destroyed = true
        this.connection.destroy()
        this.emit('close')
    }
}

class Server extends EventEmitter {
    #responses = new Set()
    #closed = false
    constructor(answer) { super(); this.answer = answer }
    listen(port, address, ready) {
        const [id, at] = host.listen(Number(port) || 0)
        this.port = at
        onEvents(id, (_, connection) => this.#accept(connection))
        setTimeout(ready, 0)
        return this
    }
    address() { return { address: '127.0.0.1', port: this.port, family: 'IPv4' } }
    #accept(id) {
        const pieces = new Pieces()
        let head, response
        const connection = new Connection(id, (kind, value) => {
            if (this.#closed) { connection.destroy(); return }
            if (kind === 'data') {
                pieces.push(value)
                if (response) return
                head ??= pieces.head()
                const size = Number(head?.headers['content-length'] ?? 0)
                if (!head || pieces.length < size) return
                const [method, url] = head.first.split(' ')
                response = new Response(connection)
                this.#responses.add(response)
                response.once('close', () => this.#responses.delete(response))
                this.answer(new Request(method, url, head.headers, size ? pieces.take(size) : new Uint8Array(0)), response)
                return
            }
            if (kind === 'sent') response.writableFinished = true
            if (response) response.close()
            else connection.destroy()
        })
    }
    closeAllConnections() { for (const response of [...this.#responses]) response.close() }
    close(done) { this.#closed = true; setTimeout(() => done?.(), 0); return this }
}
export const createServer = answer => new Server(answer)
export const request = () => { throw new Error('not available on a phone') }
