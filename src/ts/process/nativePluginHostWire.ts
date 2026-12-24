import { language } from 'src/lang'
import type { NativeGenerationDecimal, NativeHostAnswerPart, NativeHostCall, NativeHostExchange } from '../storage/nativeGeneration'

const PART_UNITS = 262_144
export const ANSWER_BYTES = 16 * 1024 * 1024
const REQUEST_ANSWER_BYTES = 64 * 1024 * 1024
export const DIAGNOSTIC_UNITS = 4_096

let consumer: string | undefined
export const documentConsumer = () => consumer ??= crypto.randomUUID()

export function safeEnd(text: string, start: number, size: number): number {
    const end = Math.min(start + size, text.length)
    const left = text.charCodeAt(end - 1)
    const right = text.charCodeAt(end)
    return left >= 0xd800 && left <= 0xdbff && right >= 0xdc00 && right <= 0xdfff ? end - 1 : end
}

export function failureAnswer(message: string): string {
    return JSON.stringify({ ok: false, message: message.slice(0, safeEnd(message, 0, DIAGNOSTIC_UNITS)) })
}

export function encodeAnswer(id: NativeGenerationDecimal, kind: NativeHostCall['kind'], json: string): NativeHostAnswerPart[] {
    // These calls can return a complete request or one of its inline images.
    const limit = kind === 'inlayImage' || kind === 'assetImage' || kind === 'replacerBeforeRequest'
        || kind === 'bodyIntercepter' || kind === 'toolRoundIntercepter'
        ? REQUEST_ANSWER_BYTES : ANSWER_BYTES
    if (json.length <= limit) {
        const encoder = new TextEncoder()
        const parts: NativeHostAnswerPart[] = []
        let bytes = 0
        for (let start = 0; start < json.length;) {
            const end = safeEnd(json, start, PART_UNITS)
            const text = json.slice(start, end)
            bytes += encoder.encode(text).byteLength
            if (bytes > limit) break
            parts.push({ id, index: parts.length, last: end === json.length, text })
            start = end
        }
        if (parts.at(-1)?.last) return parts
    }
    const text = kind === 'mcp' ? JSON.stringify({ ok: false, limit: true }) : failureAnswer(language.risuNest.plugins.generationTooLarge)
    return [{ id, index: 0, last: true, text }]
}

export function waitWhileLive<T>(operation: Promise<T>, signal: AbortSignal, assertTarget?: () => void): Promise<T> {
    return new Promise((resolve, reject) => {
        const cleanup = () => {
            signal.removeEventListener('abort', abort)
            if (watch !== undefined) clearInterval(watch)
        }
        const abort = () => { cleanup(); reject(signal.reason) }
        // A preview hook can outlive its page selection and the native command. Only loss of ownership ends the wait.
        const watch = assertTarget && setInterval(() => {
            try { assertTarget() }
            catch (error) { cleanup(); reject(error) }
        }, 100)
        signal.addEventListener('abort', abort, { once: true })
        operation.then(resolve, reject).finally(cleanup)
        if (signal.aborted) abort()
    })
}

export function replacerAnswer(value: unknown): string {
    try {
        const json = JSON.stringify(value)
        if (json !== undefined) return `{"ok":true,"value":${json}}`
    } catch { /* The native owner rejects values that cannot cross JSON. */ }
    return '{"ok":true,"value":null}'
}

export function textReplacerAnswer(value: unknown): string {
    if (typeof value === 'string') return replacerAnswer(value)
    // A failed buffered Send stores the primitive text before surfacing its invalid-result error.
    if (value === null || value === undefined || typeof value === 'boolean' || typeof value === 'number') {
        return JSON.stringify({ ok: false, fallbackText: String(value) })
    }
    return '{"ok":true,"value":null}'
}

export type Exchange = (serve: boolean, answer?: NativeHostAnswerPart, waitMs?: number, heldId?: NativeGenerationDecimal) => Promise<NativeHostExchange>

/** One exchange with a native host port. */
export type HostSend = (request: { consumer: string; serve: boolean; holding?: NativeGenerationDecimal; answer?: NativeHostAnswerPart;
    waitMs: number }) => Promise<NativeHostExchange>
