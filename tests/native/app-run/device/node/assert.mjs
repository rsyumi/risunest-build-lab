import { inspect } from './globals.mjs'
import { isDeepStrictEqual } from './util.mjs'

export class AssertionError extends Error {
    name = 'AssertionError'
    code = 'ERR_ASSERTION'
}
const fail = (message, text) => { if (message instanceof Error) throw message; throw new AssertionError(message === undefined ? text() : `${message}`) }
const short = value => { const text = JSON.stringify(value) ?? String(value); return text.length > 600 ? `${text.slice(0, 600)}…` : text }

export const ok = (value, message) => { if (!value) fail(message, () => `${inspect(value)} is not true`) }
export const equal = (value, wanted, message) => { if (!Object.is(value, wanted)) fail(message && `${message}: ${short(value)} instead of ${short(wanted)}`, () => `${short(value)} instead of ${short(wanted)}`) }
export const notEqual = (value, other, message) => { if (Object.is(value, other)) fail(message, () => `${short(value)} twice`) }
export const deepEqual = (value, wanted, message) => { if (!isDeepStrictEqual(value, wanted)) fail(message, () => `${short(value)} instead of ${short(wanted)}`) }
export const notDeepEqual = (value, other, message) => { if (isDeepStrictEqual(value, other)) fail(message, () => `${short(value)} twice`) }
export const match = (value, pattern, message) => { if (!pattern.test(value)) fail(message, () => `${short(value)} does not match ${pattern}`) }
export const doesNotMatch = (value, pattern, message) => { if (pattern.test(value)) fail(message, () => `${short(value)} matches ${pattern}`) }
export const rejects = async (run, message) => {
    try { await (typeof run === 'function' ? run() : run) } catch { return }
    fail(message, () => 'nothing was refused')
}
export const throws = (run, message) => {
    try { run() } catch { return }
    fail(message, () => 'nothing was thrown')
}
export default Object.assign((value, message) => ok(value, message), { ok, equal, strictEqual: equal, notEqual, deepEqual, deepStrictEqual: deepEqual, notDeepEqual, match, doesNotMatch, rejects, throws, AssertionError, fail: message => fail(message, () => 'failed') })
