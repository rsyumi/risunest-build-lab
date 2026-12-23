// @vitest-environment happy-dom

import { readFileSync } from 'node:fs'
import { afterEach, expect, it, vi } from 'vitest'
import type { NativeGenerationPort } from '../storage/nativeGenerationPort'
import { acknowledgeNativeLiveReply, getNativeLiveReply, startNativeLiveReply, watchNativeLiveReplyTarget } from './nativeLiveReply.svelte'

afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
})

const load = (name: string) => JSON.parse(readFileSync(`tests/fixtures/rust-core/render/display-listeners.${name}.json`, 'utf8'))
const recorded = load('expected').cases as { id: string, result: { runs: { text: string }[] } }[]
const streams = (load('cases').cases as { id: string, stream?: [at: number, text: string][] }[]).flatMap(({ id, stream }) =>
    stream ? [{ id, stream, texts: recorded.find((entry) => entry.id === id)!.result.runs.map(({ text }) => text) }] : [])

it.each(streams)('displays the texts of $id that the scripts of the page would get', async ({ stream, texts }) => {
    vi.useFakeTimers()
    vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
    const ticket = { epoch: '1', sequence: '1' }
    const started = performance.now()
    const arrived = () => stream.filter(([at]) => at <= performance.now() - started).length
    const read: NativeGenerationPort['stream'] = async (_ticket, have) => {
        while (arrived() === Number(have ?? 0)) await new Promise(resolve => setTimeout(resolve, 1))
        const sequence = arrived()
        return { sequence: String(sequence), keep: 0, append: stream[sequence - 1][1], closed: sequence === stream.length }
    }
    const unwatch = watchNativeLiveReplyTarget('character', 'conversation')
    const release = startNativeLiveReply({
        ticket, characterId: 'character', conversationId: 'conversation', messageId: 'reply', deferDisplay: false, time: 0,
    }, 'balanced', read)
    try {
        const displayed: string[] = []
        for (let sequence = '0'; displayed.at(-1) !== stream.at(-1)![1]; await vi.advanceTimersByTimeAsync(1)) {
            const reply = getNativeLiveReply('character', 'conversation')!
            if (reply.sequence === sequence) continue
            sequence = reply.sequence
            displayed.push(reply.text)
            acknowledgeNativeLiveReply('character', 'conversation', ticket, sequence)
        }
        expect(displayed).toEqual(texts)
    } finally {
        release()
        unwatch()
    }
})
