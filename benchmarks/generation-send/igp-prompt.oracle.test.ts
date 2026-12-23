import { readFileSync, writeFileSync } from 'node:fs'
import { expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import baseline from '../../tests/fixtures/native-generation/ollama-text.json'
import history from '../../tests/fixtures/native-generation/ollama-auto-continue.json'
import { startOllamaFixture } from '../../tests/native/ollamaFixture.mjs'
import { allowTestLoopbackOrigin } from '../../tests/support/testNetwork'
import { reserveGeneration } from '../../src/ts/process/generationState'
import { sendChat } from '../../src/ts/process/index.svelte'
import { databaseFor, installCase, storedConversation } from './openaiOracleSupport'

const startup = vi.hoisted(() => ({ roots: [] as (() => void)[], ready: false, dispose: [] as (() => void)[] }))
vi.mock('svelte/internal/client', async original => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (fn: () => void) => {
        if (startup.ready) return actual.effect_root(fn)
        let dispose: (() => void) | undefined
        startup.roots.push(() => { dispose = actual.effect_root(fn); startup.dispose.push(dispose) })
        return () => dispose?.()
    } } satisfies typeof actual
})

const messages = [...history.messages, { role: 'user', data: history.input, chatId: 'message-c' }]
const chatML = '<|im_start|>system<|im_sep|>Describe {{char}}.<|im_end|><|im_start|>user\nReply: {{lastmessage}}<|im_end|>'

async function capture(id: string) {
    const prompt = id === 'invalid' ? 'Reply: {{lastmessage}}' : id === 'empty' ? '{{#if 0}}hidden{{/if}}' : chatML
    const replies = id === 'continue' ? ['The moon rose', ' again.'] : ['The moon rose.']
    const primary = replies.join('')
    const aux = '[moonlight]'
    const hasAux = id !== 'invalid' && id !== 'empty'
    const controller = new AbortController()
    const server = await startOllamaFixture({ corsOrigin: location.origin })
    const revoke = allowTestLoopbackOrigin(server.origin)
    const notifications: (string | undefined)[] = []
    const forward = globalThis.fetch
    const notification = Object.getOwnPropertyDescriptor(globalThis, 'Notification')
    const snapshots: (string | undefined)[] = []
    try {
        const database = databaseFor(baseline, {
            root: { ollamaURL: server.origin, igpPrompt: prompt, notification: true,
                autoContinueChat: id === 'continue', autoContinueMinTokens: 0 },
            preset: { subModel: 'ollama-hosted' }, messages,
        })
        await installCase(database, 'igp-' + id, () => {
            startup.ready = true
            for (const start of startup.roots.splice(0)) start()
        })
        Object.defineProperty(globalThis, 'Notification', { configurable: true, value: class {
            static permission = 'granted'
            constructor(_title: string, options?: NotificationOptions) { notifications.push(options?.body) }
        } })
        globalThis.fetch = async (input, init) => {
            const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
            const index = snapshots.length
            if (url !== server.origin + '/api/chat' || index > replies.length) throw new Error('Unexpected IGP request')
            snapshots.push((await storedConversation()).message.at(-1)?.data)
            if (index === replies.length && id === 'failure') server.setReply({ status: 400, body: { error: 'Synthetic failure' } })
            else server.setReply({ content: replies[index] ?? aux })
            if (index === replies.length && id === 'stop') {
                server.hold()
                const response = forward(input, init)
                await server.waitForRequests(index + 1)
                controller.abort()
                return response
            }
            return forward(input, init)
        }
        // Like the chat screen, release the caller's reservation even when sendChat rejects.
        const reservation = reserveGeneration(() => controller.abort())
        expect(reservation, id).not.toBeNull()
        const pending = sendChat({ signal: controller.signal }, reservation!).finally(() => reservation!.release())
        if (id === 'invalid') await expect(pending, id).rejects.toBeInstanceOf(TypeError)
        // Ollama throws on HTTP errors. Native IGP deliberately completes with the same stored primary reply.
        if (id === 'failure') await expect(pending, id).rejects.toThrow('Synthetic failure')
        const sent = id === 'invalid' || id === 'failure' ? false : await pending
        const rows = (await storedConversation()).message
        const stored = rows.at(-1)?.data
        const requests = server.requests.map(request => request.json)
        expect(rows.slice(0, -1), `${id} sent=${sent} requests=${requests.length}`).toMatchObject(messages)
        expect(requests, id).toHaveLength(replies.length + Number(hasAux))
        if (hasAux) {
            expect(snapshots.at(-1), id).toBe(primary)
            expect(requests.at(-1), id).toMatchObject({ messages: [
                { role: 'system', content: 'Describe Synthetic character.' },
                { role: 'user', content: 'Reply: ' + primary },
            ] })
        }
        expect(stored, id).toBe(primary + (id === 'success' || id === 'continue' ? aux : ''))
        const completed = id === 'success' || id === 'continue' || id === 'empty'
        expect(sent, id).toBe(completed)
        expect(notifications, id).toEqual(completed ? [primary] : [])
        return { id, prompt, replies, aux, requests, stored, sent, notifications }
    } finally {
        if (notification) Object.defineProperty(globalThis, 'Notification', notification)
        else Reflect.deleteProperty(globalThis, 'Notification')
        globalThis.fetch = forward
        server.release()
        revoke()
        await server.close()
    }
}

it('records IGP after the final primary commit, including malformed ChatML, failure and Stop', async () => {
    try {
        const results = []
        for (const id of ['invalid', 'success', 'failure', 'stop', 'continue', 'empty']) results.push(await capture(id))
        const path = 'tests/fixtures/native-generation/igp-prompt.json'
        if (process.env.RUST_CORE_ORACLE_WRITE === '1') writeFileSync(path, JSON.stringify(results, null, 2) + '\n')
        else expect(results).toEqual(JSON.parse(readFileSync(path, 'utf8')))
    } finally {
        for (const dispose of startup.dispose.splice(0)) dispose()
        vi.restoreAllMocks()
    }
}, 120000)
