import { beforeEach, describe, expect, it, vi } from 'vitest'

const app = vi.hoisted(() => ({ request: vi.fn(), webllm: vi.fn() }))
vi.mock('../request/request', () => ({ requestChatData: app.request }))
vi.mock('../webllm', () => ({ chatCompletion: app.webllm }))
vi.mock('src/ts/parser/parser.svelte', async () => (await import('src/ts/parser/parser.testSupport')).parserStubModule({
    risuChatParser: (text: string) => text.replaceAll('{{user}}', 'Rin'),
}))
vi.mock('src/ts/text/expandTexts', () => ({ expandTexts: async (texts: string[]) => texts.map((text) => text.replaceAll('{{user}}', 'Rin')) }))
vi.mock('../modules', async () => (await import('../tests/sendChatTestHarness')).modulesModule())

import { setDatabaseLite, type Database } from 'src/ts/storage/database.svelte'
import type { OpenAIChat } from '../index.svelte'
import * as engine from './hypav3'
import * as sibling from './hypav3.native'

const chats: OpenAIChat[] = [
    { role: 'user', content: 'Hello {{user}} {{inlay::a}}' }, { role: 'assistant', content: 'Hi {{inlayeddata::b}}{{inlayed::c}}' },
]

function load(settings: Record<string, unknown>) {
    setDatabaseLite({ hypaV3PresetId: 0, hypaV3Presets: [engine.createHypaV3Preset('Synthetic', settings)] } as unknown as Database)
}

/** What a summary sends and gives, on the web build and here. */
async function both(isResummarize: boolean, signal?: () => AbortSignal) {
    const results = []
    for (const { summarize } of [engine, sibling]) {
        app.request.mockClear()
        app.webllm.mockClear()
        const result = await summarize(structuredClone(chats), isResummarize, signal?.(), true).catch((error: Error) => `${error.name}: ${error.message}`)
        const sent = [...app.request.mock.calls, ...app.webllm.mock.calls].map((args) => args.map((arg) => arg instanceof AbortSignal ? 'signal' : arg))
        results.push(structuredClone({ result, sent }))
    }
    // Only the app has a switch for the MCP tools of a request.
    for (const [request] of results[1].sent) if (request.nativeAux) {
        expect(request.toolUse).toBe('memory')
        delete request.toolUse
    }
    expect(results[1]).toEqual(results[0])
    return results[1]
}

beforeEach(() => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    app.request.mockReset().mockResolvedValue({ type: 'success', result: ' <Thoughts>a\nb</Thoughts>Summary ' })
    app.webllm.mockReset().mockResolvedValue(' <think>a\nb</think>Summary ')
})

describe.each(['subModel', 'local-model'])('a summary by %s', (summarizationModel) => {
    it.each([
        ['the default prompts', {}],
        ['blank prompts', { summarizationPrompt: ' \n', reSummarizationPrompt: '\t' }],
        ['written prompts', { summarizationPrompt: 'First {{slot}}', reSummarizationPrompt: 'Again' }],
        ['ChatML prompts', {
            summarizationPrompt: '<|im_start|>user\nFor {{user}}: {{slot}}<|im_end|><|im_start|>system\nShort {{slot}}<|im_end|>',
            reSummarizationPrompt: '<|im_start|>system<|im_sep|>Again<|im_end|>',
        }],
    ])('sends what the web build sends for %s', async (_name, prompts) => {
        load({ summarizationModel, ...prompts })
        const [first, again] = [await both(false), await both(true)]
        expect([first.result, again.result]).toEqual(['Summary', 'Summary'])
        expect(first.sent).toHaveLength(1)
        expect(first.sent).not.toEqual(again.sent)
        expect(JSON.stringify(first.sent)).toContain('[Image]')
    })

    it('stops with its caller', async () => {
        load({ summarizationModel })
        expect(await both(false, () => AbortSignal.abort())).toEqual({ result: expect.stringContaining('AbortError'), sent: [] })
        const during = () => {
            const controller = new AbortController()
            app.request.mockImplementationOnce(async () => { controller.abort(); return { type: 'success', result: 'late' } })
            app.webllm.mockImplementationOnce(async () => { controller.abort(); return 'late' })
            return controller.signal
        }
        expect((await both(false, during)).result).toContain('AbortError')
    })
})

it.each([
    ['fail', 'refused'], ['streaming', ''], ['multiline', []], ['success', ' '], ['success', '<Thoughts>only</Thoughts>'],
])('fails as the web build does on a %s reply %j', async (type, result) => {
    load({})
    app.request.mockResolvedValue({ type, result })
    expect((await both(false)).result).toMatch(/^Error: ./)
})

it.each(['', '<think>only</think>'])('fails as the web build does on the local reply %j', async (reply) => {
    load({ summarizationModel: 'local-model' })
    app.webllm.mockResolvedValue(reply)
    expect((await both(false)).result).toMatch(/^Error: ./)
})
