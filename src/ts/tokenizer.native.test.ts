import { afterEach, beforeEach, expect, it, vi } from 'vitest'

const harness = vi.hoisted(() => ({ invoke: vi.fn(), db: {} as Record<string, unknown>, modelTokenizer: 0 }))

vi.mock('./platform', async () => (await import('./platform.testSupport')).platformModule(() => ({ runtime: 'tauri', os: 'windows' })))
vi.mock('@tauri-apps/api/core', () => ({ invoke: harness.invoke }))
vi.mock('./storage/database.svelte', () => ({ getCurrentCharacter: vi.fn(), getDatabase: () => harness.db }))
vi.mock('./process/transformers', () => ({ tokenizeTransformers: vi.fn() }))
vi.mock('./model/modellist', async () => ({
    LLMTokenizer: (await import('./model/types')).LLMTokenizer,
    getModelInfo: () => ({ tokenizer: harness.modelTokenizer, internalID: 'synthetic' }),
}))
vi.mock('./plugins/plugins.svelte', () => ({ pluginV2: { providerOptions: new Map() } }))
vi.mock('./process/files/inlays', () => ({ supportsInlayImage: () => false }))
vi.mock('./parser/parser.svelte', async () => (await import('./parser/parser.testSupport')).parserStubModule({}))
vi.mock('./globalApi.svelte', () => ({ globalFetch: vi.fn() }))
// `text/expandTexts.test.ts` counts the texts with CBS, which need the app's records.
vi.mock('./text/expandTexts', () => ({}))
vi.mock('./text/textService', () => ({}))
vi.mock('./alert', () => ({ alertError: vi.fn(), alertNormal: vi.fn() }))

import { LLMTokenizer } from './model/types'
import { pluginV2 } from './plugins/plugins.svelte'
import type { character, Chat } from './storage/database.svelte'
import { nativeTokenizeAnswer } from './tokenizer.testSupport'
import * as engine from './tokenizer'
import { countTogether, encodeWithTokenizer, getCharToken, getChatToken, tokenize, tokenizerList } from './tokenizer.native'

type Request = Parameters<typeof nativeTokenizeAnswer>[0] & { tokenizer_id: string }
const requests = () => harness.invoke.mock.calls.map(([, { request }]) => request as Request)

beforeEach(() => {
    harness.db = { aiModel: 'reverse_proxy', customTokenizer: 'cohere', currentPluginProvider: 'synthetic' }
    harness.invoke.mockImplementation(async (_command: string, { request }: { request: Request }) => nativeTokenizeAnswer(request))
})

afterEach(() => {
    pluginV2.providerOptions.clear()
    vi.unstubAllGlobals()
    harness.invoke.mockReset()
})

it('lists the tokenizers the web build lists', () => {
    expect(tokenizerList).toEqual(engine.tokenizerList)
})

it.each([...tokenizerList.map(([id]) => id), 'o200k_base', 'unknown'])('encodes with the %s tokenizer the web build encodes with', async id => {
    const encoded = await encodeWithTokenizer('text', id)
    expect(encoded).toEqual(await engine.encodeWithTokenizer('text', id))
    const [ours, theirs] = requests().map(({ tokenizer_id }) => tokenizer_id)
    expect(ours).toBe(theirs)
})

// A local model's tokenizer runs in the page and never reaches the native one.
it.each(Object.entries(LLMTokenizer).filter(([name, value]) => typeof value === 'number' && name !== 'Local'))(
    'counts for a %s model with the tokenizer the web build counts with', async (_name, value) => {
        harness.db = { aiModel: 'synthetic-model', currentPluginProvider: '' }
        harness.modelTokenizer = value as number
        await tokenize('text')
        await engine.tokenize('text')
        const [ours, theirs] = requests().map(({ tokenizer_id }) => tokenizer_id)
        expect(ours).toBe(theirs)
    },
)

it('counts a Gemini text with Google\'s API when that is on, and natively when it fails', async () => {
    harness.db = { aiModel: 'synthetic-model', currentPluginProvider: '', googleClaudeTokenizing: true, google: { accessToken: 'synthetic' } }
    harness.modelTokenizer = LLMTokenizer.GoogleCloud
    const answers = [new Response('{"totalTokens":17}'), new Response('', { status: 500 })]
    const request = vi.fn(async (_url: string, _init: RequestInit) => answers.shift()!)
    vi.stubGlobal('fetch', request)
    await expect(tokenize('first')).resolves.toBe(17)
    await expect(tokenize('first')).resolves.toBe(17)
    await expect(tokenize('second')).resolves.toBe('second'.length)
    expect(request.mock.calls.map(([, init]) => JSON.parse(init.body as string).contents[0].parts[0].text)).toEqual(['first', 'second'])
    expect(requests().map(({ tokenizer_id }) => tokenizer_id)).toEqual(['gemma'])
})

it('counts a character, a chat and a text with the model\'s tokenizer in one request', async () => {
    const char = {
        name: 'Aki', desc: '{{char}} sings', personality: 'calm', scenario: '',
        globalLore: [{ content: '@@depth 1\n<char> hides' }, { content: 'a lake' }],
    } as unknown as character
    const chat = { message: [{ data: 'hello' }, { data: 'good night' }] } as unknown as Chat
    const ours = await countTogether(harness.db as never, () => getCharToken(char), () => getChatToken(chat), () => tokenize('one text'))
    expect(requests().map(({ tokenizer_id, texts }) => [tokenizer_id, texts])).toEqual([
        ['cohere', ['Aki sings', 'calm', '', 'Aki hides', 'a lake', 'hello', 'good night', 'one text']],
    ])
    expect(ours).toEqual([await engine.getCharToken(char), await engine.getChatToken(chat), await engine.tokenize('one text')])
})

it('counts a lone surrogate as the replacement character', async () => {
    await expect(tokenize('a\ud800b')).resolves.toBe(await tokenize('a\ufffdb'))
})

it('fails a text the native tokenizer refuses', async () => {
    harness.invoke.mockRejectedValue({ code: 'tokenizer_regex_limit', index: 0, message: 'synthetic' })
    await expect(encodeWithTokenizer('text', 'claude')).rejects.toThrow('The tokenizer could not read this text')
})

it('counts with the tokenizer a provider plugin brings', async () => {
    harness.db = { aiModel: 'custom', currentPluginProvider: 'synthetic' }
    pluginV2.providerOptions.set('synthetic', { tokenizer: 'custom', tokenizerFunc: (text: string) => [...text].map((_, index) => index) })
    await expect(tokenize('four')).resolves.toBe(4)
    expect(harness.invoke).not.toHaveBeenCalled()
})
