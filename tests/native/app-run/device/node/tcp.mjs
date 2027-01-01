import { bytesOf, noEvents, onEvents, plain } from './globals.mjs'
const host = globalThis.__host

/** One connection of the host. `take` gets the events `data`, `end`, `sent` and `fail`, and after any of the last ones nothing more needs to be freed but the connection itself. */
export class Connection {
    constructor(id, take) {
        this.id = id
        onEvents(id, take)
    }
    write(value) { return host.send(this.id, bytesOf(value)) }
    finish() { host.finish(this.id) }
    destroy() { host.destroy(this.id); noEvents(this.id) }
}

/** Bytes that come in pieces. */
export class Pieces {
    #parts = []
    length = 0
    push(part) { this.#parts.push(part); this.length += part.length }
    #whole() {
        if (this.#parts.length !== 1) {
            const whole = new Uint8Array(this.length)
            let at = 0
            for (const part of this.#parts) { whole.set(part, at); at += part.length }
            this.#parts = [whole]
        }
        return this.#parts[0]
    }
    /** The first bytes without taking them. */
    peek(count) { return this.#parts[0]?.length >= count ? this.#parts[0].subarray(0, count) : this.#whole().subarray(0, count) }
    take(count) {
        const whole = this.#parts[0]?.length >= count ? this.#parts.shift() : this.#whole()
        if (this.#parts[0] === whole) this.#parts.shift()
        if (whole.length > count) this.#parts.unshift(whole.subarray(count))
        this.length -= count
        return whole.subarray(0, count)
    }
    /** Everything up to and with the empty line behind the head of a message, as text. */
    head() {
        const whole = this.#whole()
        for (let at = 3; at < whole.length; at++) {
            if (whole[at] !== 10 || whole[at - 1] !== 13 || whole[at - 2] !== 10) continue
            const [first, ...lines] = host.decode(plain(this.take(at + 1)).slice()).trimEnd().split('\r\n')
            return { first, headers: Object.fromEntries(lines.map(line => { const at = line.indexOf(':'); return [line.slice(0, at).toLowerCase(), line.slice(at + 1).trim()] })) }
        }
        return undefined
    }
}
