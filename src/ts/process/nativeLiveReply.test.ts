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

it('reads a text before the rows above it are in place, and shows it after them unless its chat was left', async () => {
    vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
    const start = (conversationId: string, sequence: string, ready?: Promise<void>) => {
        const reads: (string | undefined)[] = []
        const release = startNativeLiveReply({
            ticket: { epoch: '1', sequence }, characterId: 'character', conversationId, messageId: 'reply', deferDisplay: false, time: 0,
        }, 'off', (_ticket, have) => {
            reads.push(have)
            if (have === '1') return new Promise(() => {})
            return Promise.resolve({ sequence: have ? '1' : '0', keep: 0, append: have ? conversationId : '', closed: false })
        }, undefined, ready)
        return { reads, release, text: () => getNativeLiveReply('character', conversationId)?.text }
    }
    let placed!: () => void
    const waiting = start('waiting', '3', new Promise(resolve => { placed = resolve }))
    const other = start('other', '4')
    let unwatch = watchNativeLiveReplyTarget('character', 'waiting')
    const settled = () => new Promise(resolve => setTimeout(resolve, 20))
    try {
        await settled()
        expect(waiting.reads).toEqual([undefined, '0'])
        expect(waiting.text()).toBe('')

        // The wait of a chat that was left holds up no other one.
        unwatch()
        unwatch = watchNativeLiveReplyTarget('character', 'other')
        await vi.waitFor(() => expect(other.text()).toBe('other'))
        placed()
        await settled()
        expect(waiting.text()).toBe('')

        other.release()
        unwatch()
        unwatch = watchNativeLiveReplyTarget('character', 'waiting')
        await vi.waitFor(() => expect(waiting.text()).toBe('waiting'))
        expect(waiting.reads).toEqual([undefined, '0', '0'])
    } finally {
        waiting.release()
        other.release()
        unwatch()
    }
})

it('tells the reply on screen from one whose chat was left or hidden and has not caught up since', async () => {
    const visibility = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
    const show = (value: DocumentVisibilityState) => {
        visibility.mockReturnValue(value)
        document.dispatchEvent(new Event('visibilitychange'))
    }
    const target = { characterId: 'character', conversationId: 'conversation' }
    const ticket = { epoch: '1', sequence: '2' }
    const reads: ((text: string, more?: { behind?: boolean, sequence?: string }) => void)[] = []
    const read: NativeGenerationPort['stream'] = () => new Promise(resolve => {
        const sequence = String(reads.length + 1)
        reads.push((append, more) => resolve({ sequence, keep: 0, append, closed: false, ...more }))
    })
    const update = async (index: number, text: string, behind?: boolean) => {
        await vi.waitFor(() => expect(reads).toHaveLength(index + 1))
        reads[index](text, { behind })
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
        // The text of the last pass comes at once, before the one for all that arrived in the meantime.
        await update(4, 'three', true)
        expect(isNativeLiveReplyOnScreen(target)).toBe(false)
        await update(5, 'four')
        expect(isNativeLiveReplyOnScreen(target)).toBe(true)

        // Handlers can hide all that arrived. The answer of a read that waited in vain is as new as the reply.
        await vi.waitFor(() => expect(reads).toHaveLength(7))
        show('hidden')
        show('visible')
        reads[6]('late')
        await vi.waitFor(() => expect(reads).toHaveLength(8))
        expect(isNativeLiveReplyOnScreen(target)).toBe(false)
        reads[7]('', { sequence: '6' })
        await vi.waitFor(() => expect(isNativeLiveReplyOnScreen(target)).toBe(true))
        expect(getNativeLiveReply('character', 'conversation')?.text).toBe('four')
    } finally {
        release()
        unwatch()
    }
})
