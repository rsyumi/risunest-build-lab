// @vitest-environment happy-dom
import { afterEach, describe, expect, it, vi } from 'vitest'
import { bootChatInteractionApp, interactionCharacterId as characterId, interactionConversationId as conversationId } from '../../lib/ChatScreens/chatInteractionApp.testSupport'
import type { Message } from '../storage/database.svelte'
import { deferred } from '../storage/saveCoordinator.testSupport'
import { LLMFormat } from '../model/types'

const transformer = vi.hoisted(() => ({ pipeline: vi.fn(), env: {} }))
vi.mock('@huggingface/transformers', () => transformer)

// Each test boots the whole app, and a busy runner can stop this process for longer than the default second.
vi.setConfig({ testTimeout: 60_000 })

let app: Awaited<ReturnType<typeof bootChatInteractionApp>> | undefined
afterEach(() => {
    app?.restore()
    app = undefined
    transformer.pipeline.mockReset()
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
})

async function fixture(seed: Parameters<typeof bootChatInteractionApp>[0]) {
    const current = app = await bootChatInteractionApp(seed)
    const { runtime, raw } = current
    const database = current.database.getDatabase()
    Object.assign(database, { aiModel: 'ollama-hosted', notification: false, playMessage: false })
    await runtime.flushPendingDataLocally('web-send-fixture')
    const { sendChat } = await import('./index.svelte')
    const provider = vi.spyOn(globalThis, 'fetch').mockImplementation(async () => new Response(
        JSON.stringify({ model: 'synthetic-model', done: true, message: { role: 'assistant', content: 'Synthetic reply' } }) + '\n',
        { headers: { 'Content-Type': 'application/json' } }))
    return { current, runtime, database, sendChat, provider, async stored() {
        await runtime.flushPendingDataLocally('web-send-stored')
        return (await raw.readConversation(characterId, conversationId))!.value
    } }
}

describe('Send in the web build', () => {
    it('finishes HanuraiMemory inference and caches documents after Stop without requesting a reply', async () => {
        const { database, sendChat, provider } = await fixture({ messageCount: 6, hypaV3: true })
        Object.assign(database, { hypaV3: false, hanuraiEnable: true })
        const tensor = (texts: string[]) => ({ data: Float32Array.from(texts.flatMap(() => [1, 0])) })
        const inference = deferred<ReturnType<typeof tensor>>()
        const extract = vi.fn(async (texts: string[]) => tensor(texts)).mockImplementationOnce(() => inference.promise)
        transformer.pipeline.mockResolvedValue(extract)
        vi.stubGlobal('caches', { open: async () => ({}) })
        const controller = new AbortController()
        const sending = sendChat({ signal: controller.signal })
        void sending.catch(() => {})
        try {
            const documents = await vi.waitFor(() => {
                expect(extract).toHaveBeenCalledOnce()
                const texts = extract.mock.calls[0][0]
                expect(texts).not.toHaveLength(0)
                expect(texts.every(text => text.startsWith('search_document: '))).toBe(true)
                return texts
            }, 10_000)
            controller.abort()
            inference.resolve(tensor(documents))
            await expect(sending).resolves.toBe(false)

            const queries = extract.mock.calls.slice(1).flatMap(([texts]) => texts)
            expect(queries).toHaveLength(3)
            expect(queries.every(text => text.startsWith('search_query: '))).toBe(true)
            const { hypaCacheKeys, hypaEmbeddingIdentity } = await import('./memory/hypaCacheKey')
            const { getHypaEmbeddingCache } = await import('../storage/hypaEmbeddingCache')
            const identity = hypaEmbeddingIdentity('MiniLM')
            const keys = await hypaCacheKeys(documents.map(content => ({ producer: 'hypa-v1-text', content, identity })))
            const cached = await getHypaEmbeddingCache().read(keys)
            expect(keys.map(key => Array.from(cached.get(key)?.vector ?? []))).toEqual(documents.map(() => [1, 0]))
            expect(provider).not.toHaveBeenCalled()
        } finally {
            controller.abort()
            inference.resolve({ data: new Float32Array() })
            await sending.catch(() => {})
        }
    })

    it('uses the preset bound to the chat when the selected preset points to a different model', async () => {
        const { current, database, sendChat, provider, stored } = await fixture({ messageCount: 2 })
        const { addPresetFrom, getEffectivePresetId } = current.database
        const url = 'https://synthetic-openai.invalid/v1/chat/completions'
        const selected = database.botPresets[database.botPresetsId]
        const bound = await addPresetFrom(selected.id, preset => {
            Object.assign(preset, { aiModel: 'reverse_proxy', customAPIFormat: LLMFormat.OpenAICompatible,
                customProxyRequestModel: 'synthetic-model', forceReplaceUrl: url })
        })
        Object.assign(database, { usePlainFetch: true, presetChain: 'Ignored for a bound conversation' })
        current.selected().chats[0].promptPresetId = bound
        provider.mockImplementation(async () => Response.json({ choices: [{ message: { role: 'assistant', content: 'Synthetic bound reply' } }] }))
        expect(getEffectivePresetId()).toBe(selected.id)

        await expect(sendChat()).resolves.toBe(true)
        expect(getEffectivePresetId()).toBe(bound)
        expect(provider.mock.calls.map(([destination, request]) => [String(destination), request?.method])).toEqual([[url, 'POST']])
        expect((await stored()).message.at(-1)!.data).toBe('Synthetic bound reply')
    })

    it.each(['complete', 'limited', 'windowed'] as const)('ends an unfinished reroll and keeps its edited reply before a Continue (%s)', async history => {
        const { current, runtime, sendChat, provider, stored } = await fixture(history === 'windowed' ? {} : { messageCount: 2 })
        if (history === 'limited') {
            const device = await import('../storage/deviceSettings')
            device.updateDeviceSettings({ generationHistoryLimitEnabled: true, generationHistoryLimitMultiplier: 1.5 })
        }
        const lease = await runtime.acquireCompleteConversation('test-unfinished-reroll')
        let edited: Message
        try {
            const chat = current.selected().chats[current.selected().chatPage]
            const start = chat.message.length - 1
            edited = safeStructuredClone(chat.message[start])
            chat.rerollRecovery = {
                attemptId: 'synthetic-attempt', phase: 'generating', startIndex: start, anchorId: chat.message[start - 1].chatId,
                original: [{ role: 'char', data: 'Synthetic former reply', chatId: 'former' }], responseCount: 1,
                outputs: { [edited.chatId!]: { ...edited, data: 'Synthetic unfinished reply' } },
                firstOutput: { id: edited.chatId!, offset: 0 },
            }
            await runtime.flushPendingDataLocally('test-unfinished-reroll')
        } finally { lease.release() }

        await expect(sendChat({ historyLimit: history !== 'complete', continue: true })).resolves.toBe(true)
        expect(provider).toHaveBeenCalledOnce()
        const chat = await stored()
        expect(chat.rerollRecovery).toBeUndefined()
        const reply = chat.message.at(-1)!
        expect(reply.data).toBe(edited.data + 'Synthetic reply')
        expect(reply.responseVariants!.candidates.map(candidate => candidate.messages.map(row => row.data)))
            .toEqual([['Synthetic former reply'], [edited.data]])
    })
})
