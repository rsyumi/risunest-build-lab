// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'
import type { PlatformShape } from 'src/ts/platform.testSupport'

const state = vi.hoisted(() => ({ platform: { runtime: 'web', os: 'windows' } as PlatformShape, database: {} }))

vi.mock('./storage/deviceMarkers', () => ({
    getDeviceMarkers: () => ({ getItem: () => null, setItem: () => {}, flush: async () => {} }),
}))
vi.mock('./stores.svelte', async () => {
    const { createAlertQueue } = await import('./alertQueue')
    return { alertStore: createAlertQueue({ type: 'none', msg: '' }, { gapMs: 0 }) }
})
vi.mock('./storage/database.svelte', () => ({ getDatabase: vi.fn(() => state.database) }))
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule(() => state.platform))

import { alertStore } from './stores.svelte'
import { alertClear, alertError } from './alert'
import { language } from 'src/lang'
import {
    WindowedConversationRequiresCompatibilityError,
    WindowedConversationSaveError,
} from './storage/saveCoordinator'

beforeEach(() => {
    vi.useFakeTimers()
    vi.spyOn(console, 'error').mockImplementation(() => {})
})
afterEach(async () => {
    while (alertStore.hasDialogs()) {
        alertStore.set({ type: 'none', msg: '' })
        await vi.advanceTimersByTimeAsync(0)
    }
    alertClear()
    vi.useRealTimers()
    vi.restoreAllMocks()
})

describe('error dialogs for local save failures', () => {
    it.each([
        [
            'a refused windowed capture',
            new WindowedConversationRequiresCompatibilityError('private reason'),
            language.risuNest.localSaveFailure.failed,
        ],
        [
            'a current chat that cannot be completed',
            new WindowedConversationSaveError('private reason', new Error('private cause')),
            language.risuNest.localSaveFailure.currentChat,
        ],
    ])('shows the save failure text for %s instead of the internal error', (_label, error, text) => {
        alertError(error)
        const shown = get(alertStore)
        expect(shown).toMatchObject({ type: 'error', msg: text })
        expect(shown.stackTrace).toBeUndefined()
        expect(JSON.stringify(shown)).not.toContain('private')
        expect(JSON.stringify(shown)).not.toContain('Windowed')
    })

    it('keeps the message of other errors', () => {
        alertError(new Error('Synthetic import failure'))
        expect(get(alertStore)).toMatchObject({ type: 'error', msg: 'Synthetic import failure' })
    })
})

describe('error dialogs for exports that lack a file', () => {
    const jobError = (code: string) =>
        Object.assign(new Error(`pinned character asset is missing: assets/private.png (${code})`), { code })

    it.each([
        ['asset-missing', language.risuNest.importDialog.reasonAssetMissing],
        ['remote-asset-unavailable', language.risuNest.importDialog.reasonRemoteAssetUnavailable],
    ])('shows the export reason for %s instead of the job message', (code, text) => {
        alertError(jobError(code))
        const shown = get(alertStore)
        expect(shown).toMatchObject({ type: 'error', msg: text })
        expect(JSON.stringify(shown)).not.toContain('private')
    })

    it('keeps the message of other job errors', () => {
        alertError(jobError('invalid-input'))
        expect(get(alertStore).msg).toContain('assets/private.png')
    })
})

describe('error dialogs for failed requests', () => {
    it.each([
        ['Chromium', 'Failed to fetch'],
        ['Firefox', 'NetworkError when attempting to fetch resource.'],
        ['WebKit', 'Load failed'],
    ])('adds the network help to the %s fetch failure', (_engine, message) => {
        alertError(new TypeError(message))
        expect(get(alertStore)).toMatchObject({ type: 'error', msg: message, submsg: language.errors.networkFetchWeb })
    })

    it.each([
        ['web', language.errors.networkFetchPlain],
        ['tauri', language.errors.networkFetch],
    ] as const)('blames direct requests only where the %s build offers them', (runtime, submsg) => {
        state.platform = { runtime, os: 'windows' }
        state.database = { usePlainFetch: true }
        alertError(new TypeError('Failed to fetch'))
        expect(get(alertStore)).toMatchObject({ type: 'error', submsg })
        state.platform = { runtime: 'web', os: 'windows' }
        state.database = {}
    })
})
