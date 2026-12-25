import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { DBState } from 'src/ts/stores.svelte'
import type { Database } from 'src/ts/storage/database.svelte'
import type { NativeHostExchange } from 'src/ts/storage/nativeGeneration'
import { deferred } from 'src/ts/storage/saveCoordinator.testSupport'
import * as engine from './hypamemory'
import { HypaProcesser } from './hypamemory.native'
import { EmbeddingIndex } from 'src/ts/plugins/apiV3/embeddingIndex'

const boundary = vi.hoisted(() => ({ invoke: vi.fn(), runEmbedding: vi.fn() }))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), invoke: boundary.invoke,
}))
vi.mock('../transformers', () => ({ runEmbedding: boundary.runEmbedding }))

// The page host boots against the same fully initialized store graph as an app test.
vi.hoisted(() => vi.useFakeTimers({ toFake: ['queueMicrotask'] }))
vi.runAllTicks()
vi.useRealTimers()

type Request = { operation: string, settings: Record<string, unknown>, input: string }
type Exchange = { operation: string, serve: boolean, holding: string | null, answer: { text: string } | null, close: boolean }

let requests: Request[]
/** How many of the calls that end the search are lost. */
let lostCloses: number
/** Answers the search. `page` offers the page a call and gives its answer, and `closed` settles once the page ends the call. */
let native: (request: Request, page: (call: unknown) => Promise<string>, closed: Promise<void>) => unknown

beforeEach(() => {
    requests = []
    lostCloses = 0
    let offer: ((exchange: NativeHostExchange) => void) | undefined
    let answered: (text: string) => void
    const queue: NativeHostExchange[] = []
    const closed = deferred<void>()
    const page = (call: unknown) => new Promise<string>(resolve => {
        answered = resolve
        const exchange = { state: 'call', id: '1', call } as NativeHostExchange
        if (offer) offer(exchange)
        else queue.push(exchange)
    })
    boundary.invoke.mockImplementation(async (command: string, args: unknown) => {
        // What a command receives is what JSON keeps.
        const sent = JSON.parse(JSON.stringify(args))
        if (command === 'native_embedding_search') {
            requests.push(sent.request)
            return await native(sent.request, page, closed.promise)
        }
        expect(command).toBe('native_embedding_host_exchange')
        const { operation, serve, answer, close } = sent as Exchange
        if (requests.length) expect(operation).toBe(requests.at(-1).operation)
        if (close) {
            if (lostCloses-- > 0) throw new Error('Synthetic lost close')
            closed.resolve()
            return { state: 'closed' }
        }
        if (answer) answered(answer.text)
        const next = serve && queue.shift()
        return next || await new Promise<NativeHostExchange>(resolve => { if (serve) offer = resolve })
    })
    DBState.db = {
        hypaModel: 'custom', supaMemoryKey: 'synthetic-memory-key', voyageApiKey: 'synthetic-voyage-key',
        hypaCustomSettings: { url: ' https://stored.invalid/v1 ', model: 'synthetic-model', key: 'synthetic-custom-key' },
    } as Database
})

afterEach(() => {
    boundary.invoke.mockReset()
    boundary.runEmbedding.mockReset()
})

it('searches the added texts with the settings the web build reads', async () => {
    native = ({ input }) => 'query' in JSON.parse(input) ? { scored: [['b\ud800', 6], ['a', 2], [null, null]] } : 'prepared'
    const processer = new HypaProcesser()
    await processer.addText(['a'])
    await processer.addText(['b\ud800'])
    await processer.addText([])
    expect(await processer.similaritySearch('q')).toEqual(['b\ud800', 'a', undefined])
    expect(await processer.similaritySearchScored('q')).toEqual([['b\ud800', 6], ['a', 2], [undefined, NaN]])
    expect(requests[0].settings).toEqual({
        hypaModel: 'custom', supaMemoryKey: 'synthetic-memory-key', voyageApiKey: 'synthetic-voyage-key',
        hypaCustomSettings: { url: 'https://stored.invalid/v1', model: 'synthetic-model', key: 'synthetic-custom-key' },
    })
    expect(requests.map(({ input }) => JSON.parse(input))).toEqual([
        { documents: ['a'] }, { documents: ['b\ud800'] }, ...Array(2).fill({ documents: ['a', 'b\ud800'], query: 'q' }),
    ])
})

it('adds no text whose embedding failed', async () => {
    const processer = new HypaProcesser()
    const index = new EmbeddingIndex(processer as unknown as engine.HypaProcesser, async () => true)
    native = () => ({ failed: { message: '{"error":"refused"}', thrownText: true } })
    await expect(index.addText(['a', 'b'])).rejects.toBe('{"error":"refused"}')
    native = ({ input }) => 'query' in JSON.parse(input) ? { scored: [] } : 'prepared'
    await index.addText(['b'])
    await index.similaritySearchScored('q')
    expect(JSON.parse(requests.at(-1).input)).toEqual({ documents: ['b'], query: 'q' })
})

it.each<[engine.HypaModel | 'auto', string | undefined, string | undefined]>([
    ['auto', undefined, undefined], ['auto', ' https://given.invalid ', undefined], ['openai3small', undefined, ' own-key '], ['ada', '', ' '],
])('takes the model, URL and key the web build takes for (%s, %s, %s)', async (model, url, key) => {
    native = () => ({ scored: [] })
    const [ours, theirs] = [new HypaProcesser(model, url), new engine.HypaProcesser(model, url)]
    expect([ours.model, ours.customEmbeddingUrl]).toEqual([theirs.model, theirs.customEmbeddingUrl])
    // Settings changed after the construction can belong to another server.
    DBState.db.hypaCustomSettings = { url: 'https://later.invalid', model: 'later-model', key: 'later-key' }
    ours.oaikey = key
    await ours.similaritySearch('q')
    expect(requests[0].settings).toMatchObject({
        hypaModel: theirs.model, supaMemoryKey: key?.trim() || 'synthetic-memory-key',
        hypaCustomSettings: { url: theirs.customEmbeddingUrl, model: 'synthetic-model', key: 'synthetic-custom-key' },
    })
})

it('runs a local model for the added texts in the page', async () => {
    DBState.db.hypaModel = 'MiniLMGPU'
    boundary.runEmbedding.mockResolvedValue([Float32Array.of(0.5, 1)])
    native = async ({ input }, page) => {
        if ('query' in JSON.parse(input)) return { scored: [['a', 1]] }
        const { value } = JSON.parse(await page({ kind: 'embed', model: 'MiniLMGPU', texts: ['a'] }))
        expect(value).toEqual({ dimensions: 2, data: btoa(String.fromCharCode(...new Uint8Array(Float32Array.of(0.5, 1).buffer))) })
        return 'prepared'
    }
    const processer = new HypaProcesser()
    await processer.addText(['a'])
    expect(await processer.similaritySearch('q')).toEqual(['a'])
    expect(boundary.runEmbedding).toHaveBeenCalledExactlyOnceWith(['a'], 'Xenova/all-MiniLM-L6-v2', 'webgpu', expect.any(AbortSignal))
})

it('throws what the web build throws', async () => {
    const processer = new HypaProcesser()
    native = () => ({ failed: { message: '{"error":"refused"}', thrownText: true } })
    await expect(processer.similaritySearch('q')).rejects.toBe('{"error":"refused"}')
    native = () => ({ failed: { message: 'Custom model requires a Custom Server URL', thrownText: false } })
    await expect(processer.similaritySearch('q')).rejects.toEqual(new Error('Custom model requires a Custom Server URL'))
})

it('ends the search when its signal aborts', async () => {
    const processer = new HypaProcesser()
    const controller = new AbortController()
    processer.signal = controller.signal
    native = async (_request, _page, closed) => {
        controller.abort(new Error('stopped'))
        await closed
        return 'cancelled'
    }
    await expect(processer.similaritySearch('q')).rejects.toThrow('stopped')
    await expect(processer.similaritySearch('q')).rejects.toThrow('stopped')
    expect(requests).toHaveLength(1)
})

it('fails the search when the page cannot serve it, also when the first calls that end it are lost', async () => {
    lostCloses = 3
    native = async (_request, page, closed) => {
        void page({ kind: 'embed', model: 'unknown', texts: ['a'] })
        await closed
        return 'cancelled'
    }
    await expect(new HypaProcesser().similaritySearch('q')).rejects.toThrow('Invalid native preparation embedding call')
})

it('gives the vectors alone', async () => {
    native = () => ({ vectors: [[0.5, 1], [2, 0]] })
    const remote = new HypaProcesser()
    expect(await remote.embedDocuments([])).toEqual([])
    expect(requests).toEqual([])
    expect(await remote.embedDocuments(['a', 'b'])).toEqual([[0.5, 1], [2, 0]])
    expect(await new HypaProcesser('MiniLM').getEmbeds('q')).toEqual([Float32Array.of(0.5, 1), Float32Array.of(2, 0)])
    expect(requests.map(({ input }) => JSON.parse(input))).toEqual([{ texts: ['a', 'b'], purpose: 'document' }, { texts: 'q', purpose: 'query' }])
})
