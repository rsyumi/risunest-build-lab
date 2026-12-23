import { invoke } from '@tauri-apps/api/core'
import type { RisunestLuaSyntaxResult } from './risunestLuaSyntaxCheck'

const MAX_SOURCE_LENGTH = 1_000_000

let previous: Promise<unknown> = Promise.resolve()

async function check(source: unknown): Promise<RisunestLuaSyntaxResult> {
    if (typeof source !== 'string') throw new TypeError('source must be a string')
    if (source.length > MAX_SOURCE_LENGTH) {
        throw new RangeError(`source must be at most ${MAX_SOURCE_LENGTH} UTF-16 code units`)
    }
    try {
        // A command string cannot carry isolated surrogates. Their JSON escapes can.
        return await invoke<RisunestLuaSyntaxResult>('native_script_check_syntax', { source: JSON.stringify(source) })
    } catch (error) {
        throw new Error(String(error))
    }
}

/** Answers checks one at a time in arrival order. */
export function checkRisunestLuaSyntax(source?: unknown): Promise<RisunestLuaSyntaxResult> {
    const result = previous.then(() => check(source))
    previous = result.catch(() => undefined)
    return result
}
