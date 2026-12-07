import { afterEach, describe, expect, it, vi } from 'vitest'

vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), ...(await import('./globalApi.testSupport')).tauriCoreModule(),
}))

type Sent = [command: string, args: unknown]

/** A fresh module, whose app core commands `answer` answers; every command the page sends is kept in `sent`. */
async function load(answer: (command: string, args: unknown) => unknown) {
    vi.resetModules()
    const { invoke } = await import('@tauri-apps/api/core')
    const sent: Sent[] = []
    vi.mocked(invoke).mockImplementation((async (command: string, args?: unknown) => {
        sent.push([command, args])
        return answer(command, args)
    }) as typeof invoke)
    return { services: await import('./nativeServices'), sent }
}

const commands = { resume: 'synthetic_resume', resumeRaw: 'synthetic_resume_raw' }
const fetchNeed = (maxResponseBytes = 1024, readBody: 'always' | 'whenOk' = 'always') => ({
    kind: 'fetch' as const, url: 'https://synthetic.invalid/speech', method: 'POST', headers: [['Content-Type', 'application/json']] as [string, string][],
    body: { text: '{}' }, maxResponseBytes, readBody,
})
const base64 = (text: string) => Buffer.from(text).toString('base64')
const of = (sent: Sent[], name: string) => sent.filter(([command]) => command === name).map(([, args]) => args)

/** The session, head and body of a raw reply. */
function unframe(frame: unknown) {
    const bytes = frame as Uint8Array
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength)
    const length = view.getUint32(4, true)
    const head = JSON.parse(new TextDecoder().decode(bytes.subarray(8, 8 + length))) as { status: number, headers: [string, string][] }
    return {
        session: view.getUint32(0, true),
        head: { status: head.status, headers: head.headers.map(([name, value]) => [name.toLowerCase(), value]) },
        body: new TextDecoder().decode(bytes.subarray(8 + length)),
    }
}

afterEach(() => {
    vi.unstubAllGlobals()
})

describe('replies to the app core', () => {
    it('sends a response body as raw bytes after its session and head, read to one byte past what the need accepts', async () => {
        const { services, sent } = await load(command => command === 'native_asset_bytes_probe' ? true : { done: 'raw' })
        const release = vi.fn()
        const stopped = vi.fn()
        const pulled: string[] = []
        const long = () => new ReadableStream({
            pull(controller) {
                const chunk = ['abc', 'def', 'ghi'][pulled.length]
                if (chunk === undefined) return controller.close()
                pulled.push(chunk)
                controller.enqueue(new TextEncoder().encode(chunk))
            },
            cancel: stopped,
        }, { highWaterMark: 0 })
        vi.stubGlobal('fetch', vi.fn(async (url: string) => url.endsWith('/refused')
            ? new Response(new ReadableStream({ start(controller) { controller.enqueue(new TextEncoder().encode('refused')) }, cancel: release }), { status: 429 })
            : url.endsWith('/long') ? new Response(long())
            : new Response('audio bytes', { status: 201, headers: { 'X-Synthetic': 'yes' } })))

        await expect(services.resumeWithAnswer(commands, 0x01020304, fetchNeed(5))).resolves.toEqual({ done: 'raw' })
        await services.resumeWithAnswer(commands, 2, { ...fetchNeed(1024, 'whenOk'), url: 'https://synthetic.invalid/refused' })
        // A longer body is not read past the chunk that passes what the need accepts.
        await services.resumeWithAnswer(commands, 3, { ...fetchNeed(4), url: 'https://synthetic.invalid/long' })
        expect(of(sent, 'synthetic_resume_raw').map(unframe)).toEqual([
            { session: 0x01020304, head: { status: 201, headers: expect.arrayContaining([['x-synthetic', 'yes']]) }, body: 'audio ' },
            { session: 2, head: { status: 429, headers: expect.any(Array) }, body: '' },
            { session: 3, head: { status: 200, headers: expect.any(Array) }, body: 'abcde' },
        ])
        expect(release).toHaveBeenCalledOnce()
        expect([pulled, stopped.mock.calls.length]).toEqual([['abc', 'def'], 1])
        expect(sent.map(([command]) => command)).toEqual(['native_asset_bytes_probe', ...Array(3).fill('synthetic_resume_raw')])
    })

    it('sends a reply that is not a response, and every reply where raw bodies do not arrive, as JSON', async () => {
        const raw = await load(command => command === 'native_asset_bytes_probe' ? true : { done: 'json' })
        vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('Failed to fetch') }))
        await raw.services.resumeWithAnswer(commands, 5, fetchNeed())
        await raw.services.resumeWithAnswer(commands, 6, { kind: 'selectText', html: '<p class="x"> page text </p>', selector: '.x' })
        expect(of(raw.sent, 'synthetic_resume')).toEqual([
            { session: 5, reply: { kind: 'failed', error: 'TypeError: Failed to fetch' } },
            { session: 6, reply: { kind: 'selectedText', text: 'page text' } },
        ])
        expect(of(raw.sent, 'synthetic_resume_raw')).toEqual([])

        const android = await load(command => command === 'native_asset_bytes_probe' ? false : { done: 'json' })
        vi.stubGlobal('fetch', vi.fn(async () => new Response('body')))
        await android.services.resumeWithAnswer(commands, 7, fetchNeed())
        await android.services.resumeWithAnswer(commands, 8, fetchNeed())
        expect(android.sent.map(([command]) => command)).toEqual(['native_asset_bytes_probe', 'synthetic_resume', 'synthetic_resume'])
        expect(of(android.sent, 'synthetic_resume')).toEqual([7, 8].map(session => ({
            session, reply: { kind: 'response', status: 200, headers: expect.any(Array), body: base64('body') },
        })))
    })

    it('sends the reply again as JSON when the raw command was refused before it ran, and keeps to JSON', async () => {
        const { services, sent } = await load(command => {
            if (command === 'native_asset_bytes_probe') return true
            if (command === 'synthetic_resume_raw') throw { code: 'raw-body-unavailable' }
            return { done: 'json' }
        })
        vi.stubGlobal('fetch', vi.fn(async () => new Response('body')))
        await expect(services.resumeWithAnswer(commands, 3, fetchNeed())).resolves.toEqual({ done: 'json' })
        await services.resumeWithAnswer(commands, 4, fetchNeed())
        expect(sent.map(([command]) => command)).toEqual(['native_asset_bytes_probe', 'synthetic_resume_raw', 'synthetic_resume', 'synthetic_resume'])
        expect(of(sent, 'synthetic_resume')).toEqual([3, 4].map(session => ({
            session, reply: { kind: 'response', status: 200, headers: expect.any(Array), body: base64('body') },
        })))

        // Any other rejection is the caller's.
        const closing = await load(command => {
            if (command === 'synthetic_resume_raw') throw 'the page is closing'
            return true
        })
        await expect(closing.services.resumeWithAnswer(commands, 9, fetchNeed())).rejects.toBe('the page is closing')
        expect(of(closing.sent, 'synthetic_resume')).toEqual([])
    })

    it('takes the bytes the app core kept', async () => {
        const { services, sent } = await load(command => command === 'synthetic_take' ? new Uint8Array([1, 2, 3]).buffer : [4, 5])
        await expect(services.takeKept('synthetic_take', 1)).resolves.toEqual(new Uint8Array([1, 2, 3]))
        await expect(services.takeKept('synthetic_take_array', 2)).resolves.toEqual(new Uint8Array([4, 5]))
        expect(sent).toEqual([['synthetic_take', { session: 1 }], ['synthetic_take_array', { session: 2 }]])
    })
})
