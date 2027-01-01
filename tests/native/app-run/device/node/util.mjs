import { inspect } from './globals.mjs'
export { inspect }

export function isDeepStrictEqual(a, b) {
    if (Object.is(a, b)) return true
    if (typeof a !== 'object' || typeof b !== 'object' || !a || !b || Object.getPrototypeOf(a) !== Object.getPrototypeOf(b)) return false
    if (a instanceof Date) return a.getTime() === b.getTime()
    if (a instanceof Map) return a.size === b.size && [...a].every(([key, value]) => b.has(key) && isDeepStrictEqual(value, b.get(key)))
    if (a instanceof Set) return a.size === b.size && [...a].every(value => b.has(value))
    const keys = Object.keys(a)
    return keys.length === Object.keys(b).length && keys.every(key => Object.hasOwn(b, key) && isDeepStrictEqual(a[key], b[key]))
}

const custom = Symbol('promisify')
export const promisify = Object.assign(run => run[custom] ?? ((...values) => new Promise((resolve, reject) => run(...values, (error, value) => error ? reject(error) : resolve(value)))), { custom })

/** Options as `--name=value`, `--name value` and `--name`. */
export function parseArgs({ args = process.argv.slice(2), options }) {
    const values = Object.fromEntries(Object.entries(options).filter(([, option]) => option.default !== undefined).map(([name, option]) => [name, option.default]))
    for (let index = 0; index < args.length; index++) {
        const [, name, value] = /^--([^=]+)(?:=([^]*))?$/.exec(args[index]) ?? [], option = options[name]
        if (!option) throw new Error(`Unknown option ${args[index]}`)
        values[name] = option.type === 'boolean' ? true : value ?? args[++index]
    }
    return { values, positionals: [] }
}
