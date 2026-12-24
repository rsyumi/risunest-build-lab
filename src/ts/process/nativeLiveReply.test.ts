// @vitest-environment happy-dom

import { readFileSync } from 'node:fs'
import { afterEach, expect, it, vi } from 'vitest'
import type { NativeGenerationPort } from '../storage/nativeGenerationPort'
import {
    acknowledgeNativeLiveReply, getNativeLiveReply, isNativeLiveReplyOnScreen, startNativeLiveReply, watchNativeLiveReplyTarget,
} from './nativeLiveReply.svelte'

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

it('tells the reply on screen from one whose chat was left or hidden and shows no update since', async () => {
    const visibility = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
    const show = (value: DocumentVisibilityState) => {
        visibility.mockReturnValue(value)
        document.dispatchEvent(new Event('visibilitychange'))
    }
    const target = { characterId: 'character', conversationId: 'conversation' }
    const ticket = { epoch: '1', sequence: '2' }
    const reads: ((text: string) => void)[] = []
    const read: NativeGenerationPort['stream'] = () => new Promise(resolve => {
        const sequence = String(reads.length + 1)
        reads.push(append => resolve({ sequence, keep: 0, append, closed: false }))
    })
    const update = async (index: number, text: string) => {
        await vi.waitFor(() => expect(reads).toHaveLength(index + 1))
        reads[index](text)
        await vi.waitFor(() => expect(getNativeLiveReply('character', 'conversation')?.text).toBe(text))
        acknowledgeNativeLiveReply('character', 'conversation', ticket, String(index + 1))
    }
    const watch = () => watchNativeLiveReplyTarget('character', 'conversation')
    expect(isNativeLiveReplyOnScreen(target)).toBe(false)
    let unwatch = watch()
    show('hidden')
    expect(isNativeLiveReplyOnScreen(target)).toBe(false)
    show('visible')
    const release = startNativeLiveReply({ ...target, ticket, messageId: 'reply', deferDisplay: false, time: 0 }, 'off', read)
    try {
        expect(isNativeLiveReplyOnScreen(target)).toBe(true)
        expect(isNativeLiveReplyOnScreen({ ...target, conversationId: 'other' })).toBe(false)
        await update(0, 'one')
        expect(isNativeLiveReplyOnScreen(target)).toBe(true)

        // The read that the page started before it was hidden still waits, and its answer is not shown.
        await vi.waitFor(() => expect(reads).toHaveLength(2))
        show('hidden')
        expect(isNativeLiveReplyOnScreen(target)).toBe(false)
        show('visible')
        expect(isNativeLiveReplyOnScreen(target)).toBe(false)
        reads[1]('late')
        await update(2, 'two')
        expect(isNativeLiveReplyOnScreen(target)).toBe(true)

        await vi.waitFor(() => expect(reads).toHaveLength(4))
        unwatch()
        expect(isNativeLiveReplyOnScreen(target)).toBe(false)
        unwatch = watch()
        expect(isNativeLiveReplyOnScreen(target)).toBe(false)
        reads[3]('late')
        await update(4, 'three')
        expect(isNativeLiveReplyOnScreen(target)).toBe(true)
    } finally {
        release()
        unwatch()
    }
})
