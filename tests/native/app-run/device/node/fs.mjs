import { bytesOf } from './globals.mjs'
import { join } from './path.mjs'
const host = globalThis.__host

const pathOf = path => path instanceof URL ? path.pathname : path
const missing = path => Object.assign(new Error(`ENOENT: ${path}`), { code: 'ENOENT' })
export const existsSync = path => host.size(pathOf(path)) !== -2
export function readFileSync(path, options) {
    path = pathOf(path)
    if (!existsSync(path)) throw missing(path)
    const bytes = Buffer.from(host.read(path).buffer), encoding = typeof options === 'string' ? options : options?.encoding
    return encoding ? bytes.toString(encoding) : bytes
}
export const writeFileSync = (path, data) => host.write(pathOf(path), bytesOf(data), false)
export const appendFileSync = (path, data) => host.write(pathOf(path), bytesOf(data), true)
export const mkdirSync = path => host.folder(pathOf(path))
export const rmSync = path => host.remove(pathOf(path))
export function statSync(path) {
    const size = host.size(pathOf(path))
    if (size === -2) throw missing(path)
    return { size: Math.max(0, size), isFile: () => size >= 0, isDirectory: () => size === -1 }
}
export function readdirSync(path, { withFileTypes, recursive } = {}) {
    const found = []
    const look = folder => {
        for (const name of host.list(folder)) {
            const whole = join(folder, name), size = host.size(whole)
            found.push(withFileTypes ? { name, parentPath: folder, isFile: () => size >= 0, isDirectory: () => size === -1 } : whole.slice(path.length + 1))
            if (recursive && size === -1) look(whole)
        }
    }
    look(path)
    return found
}
let folders = 0
export const mkdtempSync = start => { const path = `${start}${Date.now()}-${++folders}`; mkdirSync(path); return path }
/** Only as the end of a program's output, which the host writes itself. */
export const createWriteStream = path => ({ path })
