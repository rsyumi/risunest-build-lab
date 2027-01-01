import { Connection } from './tcp.mjs'

/** One connection with the callbacks `open`, `data`, `end` and `fail` instead of the events of Node.js. */
export function connect(port, { open, data, end, fail }) {
    const connection = new Connection(globalThis.__host.connect(port), (kind, value) => {
        if (kind === 'open') open()
        else if (kind === 'data') data(value)
        else if (kind === 'end') { connection.destroy(); end() }
        else if (kind === 'fail') { connection.destroy(); fail(value) }
    })
    return connection
}
export const createServer = () => { throw new Error('not available on a phone') }
