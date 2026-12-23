import { expect, it, vi } from 'vitest'
import { get } from 'svelte/store'
import { allowNativeGenerationNavigation, isNativeGenerationNavigationAllowed, navigationReopened, bindGenerationRegexOwner, getGenerationRegexScope, doingChat, generationCancellation, reserveGeneration, setGenerationBackground } from './generationState'

it('scopes native navigation allowance to its reservation and release identity', () => {
    const first = reserveGeneration()!
    expect(isNativeGenerationNavigationAllowed()).toBe(false)
    const oldRelease = allowNativeGenerationNavigation(first)
    const currentRelease = allowNativeGenerationNavigation(first)
    oldRelease()
    expect(isNativeGenerationNavigationAllowed()).toBe(true)
    currentRelease()
    expect(isNativeGenerationNavigationAllowed()).toBe(false)
    const lateRelease = allowNativeGenerationNavigation(first)
    first.release()
    expect(isNativeGenerationNavigationAllowed()).toBe(false)
    const second = reserveGeneration()!
    try {
        allowNativeGenerationNavigation(first)
        expect(isNativeGenerationNavigationAllowed()).toBe(false)
        const release = allowNativeGenerationNavigation(second)
        lateRelease()
        expect(isNativeGenerationNavigationAllowed()).toBe(true)
        release()
        expect(isNativeGenerationNavigationAllowed()).toBe(false)
    } finally { second.release() }
})

it('stops waiting for navigation when it stays closed or a newer switch began', async () => {
    const reservation = reserveGeneration()!
    try {
        expect(await navigationReopened(() => true, 30)).toBe(false)
        let current = true
        const waiting = navigationReopened(() => current)
        current = false
        expect(await waiting).toBe(false)
    } finally { reservation.release() }
    expect(await navigationReopened(() => true)).toBe(true)
})

it('shares regex timeouts only with the owning generation and conversation', () => {
    const first = reserveGeneration()!
    bindGenerationRegexOwner(first, 'char', 'chat')
    first.regexScope!.skipped.add('rule')
    expect(getGenerationRegexScope('char', 'chat')?.skipped.has('rule')).toBe(true)
    expect(getGenerationRegexScope('other', 'chat')).toBeUndefined()
    first.release()
    expect(getGenerationRegexScope('char', 'chat')).toBeUndefined()
    const second = reserveGeneration()!
    try {
        bindGenerationRegexOwner(first, 'char', 'chat')
        expect(getGenerationRegexScope('char', 'chat')).toBeUndefined()
        bindGenerationRegexOwner(second, 'char', 'chat')
        expect(getGenerationRegexScope('char', 'chat')?.skipped.has('rule')).toBe(false)
    } finally { second.release() }
})

it('keeps ownership until cleanup after an idempotent cancellation request', () => {
    const cancel = vi.fn()
    const reservation = reserveGeneration(cancel)!
    try {
        const stop = get(generationCancellation)!
        stop()
        stop()
        expect(cancel).toHaveBeenCalledOnce()
        expect(get(doingChat)).toBe(true)
        doingChat.set(false)
        expect(get(doingChat)).toBe(true)
        expect(reserveGeneration()).toBeNull()
    } finally {
        reservation.release()
    }
    expect(get(doingChat)).toBe(false)
    expect(get(generationCancellation)).toBeNull()
})

it('ignores an obsolete Stop callback and release after another send starts', () => {
    const firstCancel = vi.fn()
    const first = reserveGeneration(firstCancel)!
    const oldStop = get(generationCancellation)!
    first.release()
    const secondCancel = vi.fn()
    const second = reserveGeneration(secondCancel)!
    try {
        oldStop()
        first.release()
        expect(firstCancel).not.toHaveBeenCalled()
        expect(secondCancel).not.toHaveBeenCalled()
        expect(get(doingChat)).toBe(true)
        get(generationCancellation)!()
        expect(secondCancel).toHaveBeenCalledOnce()
    } finally {
        second.release()
    }
})

it('holds one generation background from the reservation until its release', () => {
    const end = vi.fn(async () => {})
    const start = vi.fn(() => ({ signal: new AbortController().signal, progress() {}, settle() {}, takeExpiry: () => false, end }))
    setGenerationBackground(start)
    try {
        const reservation = reserveGeneration()!
        expect(reserveGeneration()).toBeNull()
        expect(start).toHaveBeenCalledOnce()
        expect(end).not.toHaveBeenCalled()
        reservation.release()
        reservation.release()
        expect(end).toHaveBeenCalledOnce()
    } finally {
        setGenerationBackground(undefined)
    }
})
