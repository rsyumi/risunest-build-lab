import { get } from 'svelte/store'
import { afterEach, describe, expect, it, vi } from 'vitest'

const { alertNormal } = vi.hoisted(() => ({ alertNormal: vi.fn() }))
vi.mock('../alert', () => ({ alertNormal }))

import { language } from '../../lang'
import type { NativeGenerationRouteStatus } from '../storage/nativeGenerationPort'
import { BackgroundExecutionExpiredError, isBackgroundExpiryReason } from '../iosNative'
import { doingChat, generationCancellation, reserveGeneration, setGenerationBackground } from './generationState'
import { restoreGeneration } from './restoredGeneration'

const status = (phase: NativeGenerationRouteStatus['phase'], sequence = '1'): NativeGenerationRouteStatus => ({
    ticket: { epoch: '7', sequence }, characterId: 'character', conversationId: 'conversation',
    phase, dispatch: 'issued', pendingCommit: false, streaming: false, output: 'none',
})
const store = { readConversationWindow: vi.fn(async () => null) }

afterEach(() => {
    setGenerationBackground(undefined)
    alertNormal.mockClear()
})

describe('sends that outlived the page which started them', () => {
    it('share the busy state and one Stop until the last one ends', () => {
        const stops: string[] = []
        const first = restoreGeneration(store, () => stops.push('first'))
        const second = restoreGeneration(store, () => stops.push('second'))
        first.follow(status('running', '1'))
        second.follow(status('running', '2'))
        get(generationCancellation)!()
        expect(stops).toEqual(['first', 'second'])
        first.release()
        expect(get(doingChat)).toBe(true)
        second.release()
        expect(get(doingChat)).toBe(false)
        // A status read after the release does not bring the busy state back.
        second.follow(status('running', '2'))
        expect(get(doingChat)).toBe(false)
    })

    it('leave the page free when their process has ended', () => {
        const restored = restoreGeneration(store, () => {})
        restored.follow({ ...status('running'), recovering: true })
        expect(get(doingChat)).toBe(false)
        const other = reserveGeneration()
        expect(other).not.toBeNull()
        restored.release()
        expect(get(doingChat)).toBe(true)
        other!.release()
    })

    it('take the busy state over at a later status when another generation holds it', () => {
        const other = reserveGeneration()!
        const restored = restoreGeneration(store, () => {})
        restored.follow(status('running'))
        other.release()
        expect(get(doingChat)).toBe(false)
        restored.follow(status('running'))
        expect(get(doingChat)).toBe(true)
        restored.release()
        expect(get(doingChat)).toBe(false)
    })

    it.each(['expired', 'completed'] as const)('hold background work and report when its time ran out (%s)', async (end) => {
        const allowance = new AbortController()
        const settled: boolean[] = []
        setGenerationBackground(() => ({
            signal: allowance.signal, progress() {}, settle: (success) => { settled.push(success) },
            takeExpiry: () => isBackgroundExpiryReason(allowance.signal.reason), async end() {},
        }))
        const stop = vi.fn()
        const restored = restoreGeneration(store, stop)
        restored.follow(status('running'))
        if (end === 'expired') allowance.abort(new BackgroundExecutionExpiredError())
        expect(stop).toHaveBeenCalledTimes(end === 'expired' ? 1 : 0)
        restored.follow(status(end === 'expired' ? 'cancelled' : 'completed'))
        restored.release()
        expect(settled).toEqual(end === 'expired' ? [] : [true])
        if (end === 'expired') {
            await vi.waitFor(() => expect(alertNormal).toHaveBeenCalledExactlyOnceWith(language.generationInterruptedInBackground))
        } else {
            await Promise.resolve()
            expect(alertNormal).not.toHaveBeenCalled()
        }
    })
})
