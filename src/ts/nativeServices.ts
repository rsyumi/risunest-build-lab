import { invoke } from '@tauri-apps/api/core'

/** A string as the app core takes and returns it: UTF-16 units when it holds an isolated surrogate. */
export type WireText = string | { u: number[] }

export type WireFetchNeed = {
    kind: 'fetch', url: string, method: string, headers: [string, string][], body: { text: string } | { base64: string } | null,
    maxResponseBytes: number, readBody: 'always' | 'whenOk',
}

export type WireNeed = WireFetchNeed | { kind: 'selectText', html: WireText, selector: string }

export type WireReply =
    | { kind: 'response', status: number, headers: [string, string][], body: string }
    | { kind: 'failed', error: WireText }
    | { kind: 'selectedText', text: WireText | null }

/** What a services command answers: the result, a need the page answers before it resumes the session, or why it stopped. */
export type ServiceResponse<T> = { done: T } | { session: number, need: WireNeed } | { declined: string } | { failed: string }

const isolatedSurrogate = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/

export function wire(value: string): WireText {
    if (!isolatedSurrogate.test(value)) return value
    const u = new Array<number>(value.length)
    for (let index = 0; index < value.length; index++) u[index] = value.charCodeAt(index)
    return { u }
}

export function read(value: WireText): string {
    if (typeof value === 'string') return value
    let text = ''
    for (let index = 0; index < value.u.length; index += 8192) text += String.fromCharCode(...value.u.slice(index, index + 8192))
    return text
}

function base64(bytes: Uint8Array): string {
    let binary = ''
    for (let index = 0; index < bytes.length; index += 0x8000) binary += String.fromCharCode(...bytes.subarray(index, index + 0x8000))
    return btoa(binary)
}

function bytes(encoded: string): Uint8Array<ArrayBuffer> {
    const binary = atob(encoded)
    const result = new Uint8Array(binary.length)
    for (let index = 0; index < binary.length; index++) result[index] = binary.charCodeAt(index)
    return result
}

/**
 * The body, or its first `max + 1` bytes when it is longer, which the app core fails as too large, after `room` bytes
 * left free for what the caller puts in front of it.
 */
async function readBody(response: Response, max: number, room: number): Promise<Uint8Array> {
    const reader = response.body?.getReader()
    if (!reader) return new Uint8Array(room)
    const chunks: Uint8Array[] = []
    let length = 0
    for (;;) {
        const { done, value } = await reader.read()
        if (done) break
        chunks.push(value)
        length += value.byteLength
        if (length > max) {
            await reader.cancel().catch(() => {})
            break
        }
    }
    const body = new Uint8Array(room + Math.min(length, max + 1))
    let offset = room
    for (const chunk of chunks) {
        if (offset === body.length) break
        const part = chunk.subarray(0, body.length - offset)
        body.set(part, offset)
        offset += part.length
    }
    return body
}

type Answered = { status: number, headers: [string, string][], body: Uint8Array } | { error: WireText }

/**
 * The WebView's own `fetch` of a need, with the body after the bytes `room` gives for the response head. A refused
 * response whose body the call does not read is cancelled unread.
 */
async function fetchNeed(need: WireFetchNeed, room: (status: number, headers: [string, string][]) => number, signal?: AbortSignal): Promise<Answered> {
    const body = need.body === null ? undefined : 'text' in need.body ? need.body.text : bytes(need.body.base64)
    try {
        const response = await fetch(need.url, { method: need.method, headers: need.headers, body, ...(signal && { signal }) })
        const headers = [...response.headers]
        const free = room(response.status, headers)
        if (need.readBody === 'whenOk' && !response.ok) {
            await response.body?.cancel().catch(() => {})
            return { status: response.status, headers, body: new Uint8Array(free) }
        }
        return { status: response.status, headers, body: await readBody(response, need.maxResponseBytes, free) }
    } catch (error) {
        return { error: wire(`${error}`) }
    }
}

function replied(answered: Answered, skip: number): WireReply {
    if ('error' in answered) return { kind: 'failed', error: answered.error }
    return { kind: 'response', status: answered.status, headers: answered.headers, body: base64(answered.body.subarray(skip)) }
}

/** Answers a need with the WebView's own `fetch` and `DOMParser`, with a response body in base64. */
export async function answerNeed(need: WireNeed, signal?: AbortSignal): Promise<WireReply> {
    if (need.kind === 'selectText') {
        const value = new DOMParser().parseFromString(read(need.html), 'text/html').querySelector(need.selector)?.textContent?.trim()
        return { kind: 'selectedText', text: value === undefined ? null : wire(value) }
    }
    return replied(await fetchNeed(need, () => 0, signal), 0)
}

let rawBodies: Promise<boolean> | undefined

/** Whether the app core receives raw request bodies here; Android's IPC delivers them as number arrays. */
function rawBodiesArrive(): Promise<boolean> {
    rawBodies ??= invoke('native_asset_bytes_probe', new Uint8Array()).then(value => value === true, () => {
        rawBodies = undefined
        return false
    })
    return rawBodies
}

/** A family's commands that take the page's reply to a need: as JSON, and with a response body as raw bytes. */
export interface ResumeCommands {
    resume: string
    resumeRaw: string
}

const encoder = new TextEncoder()

/**
 * Answers the need a session waits for and resumes the session. A response goes to `resumeRaw` as one raw body (the
 * session and the length of the head as little-endian 32-bit integers, the head `{ status, headers }` as JSON, then the
 * body) where the IPC carries raw bodies; every other reply goes to `resume` as JSON.
 */
export async function resumeWithAnswer<T>(commands: ResumeCommands, session: number, need: WireNeed, signal?: AbortSignal): Promise<ServiceResponse<T>> {
    if (need.kind === 'fetch' && await rawBodiesArrive()) {
        let head = new Uint8Array(0)
        const answered = await fetchNeed(need, (status, headers) => {
            head = encoder.encode(JSON.stringify({ status, headers }))
            return 8 + head.length
        }, signal)
        signal?.throwIfAborted()
        if (!('error' in answered)) {
            const frame = answered.body
            const view = new DataView(frame.buffer, frame.byteOffset, frame.byteLength)
            view.setUint32(0, session, true)
            view.setUint32(4, head.length, true)
            frame.set(head, 8)
            try {
                return await invoke<ServiceResponse<T>>(commands.resumeRaw, frame)
            } catch (error) {
                if ((error as { code?: string } | null)?.code !== 'raw-body-unavailable') throw error
                // The command never ran, so the session still waits for this reply.
                rawBodies = Promise.resolve(false)
            }
        }
        return invoke<ServiceResponse<T>>(commands.resume, { session, reply: replied(answered, 8 + head.length) })
    }
    const reply = await answerNeed(need, signal)
    signal?.throwIfAborted()
    return invoke<ServiceResponse<T>>(commands.resume, { session, reply })
}

/** The bytes the app core kept for a session's result, which leave it with this call. */
export async function takeKept(command: string, session: number): Promise<Uint8Array> {
    const taken = await invoke<unknown>(command, { session })
    if (taken instanceof ArrayBuffer) return new Uint8Array(taken)
    if (Array.isArray(taken)) return Uint8Array.from(taken as number[])
    throw new TypeError('The app core returned no bytes')
}
