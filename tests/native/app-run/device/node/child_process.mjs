import { EventEmitter } from './events.mjs'
import { noEvents, onEvents } from './globals.mjs'
import { promisify } from './util.mjs'
const host = globalThis.__host

/** A program. Where its output goes is settled in the turn that starts it, by `stdout.pipe`. */
class Child extends EventEmitter {
    exitCode = null
    stderr = new EventEmitter()
    #id
    #killed
    constructor(words, file) {
        super()
        this.stdout = Object.assign(new EventEmitter(), { pipe: stream => { file = stream.path; return stream } })
        this.stderr.pipe = stream => stream
        queueMicrotask(() => {
            try { this.#id = host.start(words, file ?? '') } catch (error) { this.emit('error', error); return }
            onEvents(this.#id, (kind, ...values) => {
                if (kind === 'data') this.stdout.emit('data', values[0])
                else if (kind === 'errors') this.stderr.emit('data', values[0])
                else if (kind === 'exit') {
                    noEvents(this.#id)
                    this.exitCode = values[0]
                    this.emit('exit', values[1] ? null : values[0], values[1] || null)
                }
            })
            if (this.#killed) this.kill()
        })
    }
    kill() { this.#killed = true; if (this.#id !== undefined) host.stop(this.#id, 15) }
}
export const spawn = (file, words = []) => new Child([file, ...words])
export function execFile(file, words, options, done) {
    const child = new Child([file, ...words]), parts = [], errors = []
    const timer = options?.timeout ? setTimeout(() => child.kill(), options.timeout) : undefined
    child.stdout.on('data', part => parts.push(part))
    child.stderr.on('data', part => errors.push(part))
    child.once('error', error => { clearTimeout(timer); done(error) })
    child.once('exit', (code, signal) => {
        clearTimeout(timer)
        const stdout = Buffer.concat(parts).toString(), stderr = Buffer.concat(errors).toString()
        done(code === 0 ? null : Object.assign(new Error(`${words.join(' ').slice(0, 300)} ended with ${signal ? `signal ${signal}` : code}: ${(stderr || stdout).trim().slice(0, 400)}`), { code, signal, stdout, stderr }), stdout, stderr)
    })
    return child
}
execFile[promisify.custom] = (file, words, options) => new Promise((resolve, reject) => execFile(file, words, options, (error, stdout, stderr) => error ? reject(error) : resolve({ stdout, stderr })))
export function spawnSync(file, words = []) {
    const { status, stdout, stderr } = host.run([file, ...words])
    return { status: status ?? null, stdout: Buffer.from(stdout.buffer), stderr: Buffer.from(stderr.buffer) }
}
export function execFileSync(file, words, options) {
    const { status, stdout } = spawnSync(file, words)
    if (status !== 0) throw new Error(`${file} ended with ${status}`)
    return options?.encoding ? stdout.toString(options.encoding) : stdout
}
