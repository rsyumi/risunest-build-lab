import { afterEach, describe, expect, it, vi } from 'vitest'

vi.mock('../stores.svelte', () => ({
    DBState: { db: { characters: [] } },
    selIdState: { selId: -1 },
}))
const platform = vi.hoisted(() => ({ current: { runtime: 'web', os: 'windows' } as import('../platform.testSupport').PlatformShape }))
vi.mock('src/ts/platform', async () => (await import('../platform.testSupport')).platformModule(() => platform.current))
import type { Database } from '../storage/database.svelte'
import { advancedSettingsItems } from './advancedSettingsData'
import type { SettingContext } from './types'
import { checkCondition, getFullSettingsData } from './utils'

const inlayItems = advancedSettingsItems.filter((item) => item.labelKey?.startsWith('risuNest.inlay.') || item.bindKey === 'inlayPreserveMetadata')

describe('settings of one build', () => {
    afterEach(() => { platform.current = { runtime: 'web', os: 'windows' } })

    it.each([['web', true], ['tauri', false]] as const)('offers direct requests in the %s build: %s', (runtime, shown) => {
        platform.current = { runtime, os: 'windows' }
        const item = advancedSettingsItems.find(({ bindKey }) => bindKey === 'usePlainFetch')!
        expect(checkCondition(item, { db: { showUnrecommended: true } } as SettingContext)).toBe(shown)
        expect(checkCondition(item, { db: { showUnrecommended: false } } as SettingContext)).toBe(false)
    })
    it.each([
        [{ runtime: 'web', os: 'windows' }, ['adv.reqLoc', 'adv.plainFetch']],
        [{ runtime: 'tauri', os: 'windows' }, ['adv.promptInfo', 'adv.promptTextInfo', 'display.fullScreen', 'risunest.ui.syncStatusUi']],
        [{ runtime: 'tauri', os: 'android' }, ['adv.promptInfo', 'adv.promptTextInfo', 'risunest.ui.syncStatusUi']],
    ] as const)('lets the custom sidebar of %j hold only what that build has', (shape, offered) => {
        platform.current = shape
        const ids = getFullSettingsData().map(({ id }) => id)
        expect(ids.filter((id) => ['adv.reqLoc', 'adv.plainFetch', 'adv.promptInfo', 'adv.promptTextInfo', 'display.fullScreen', 'risunest.ui.syncStatusUi'].includes(id))).toEqual(offered)
        // What depends on another setting can be picked before that setting is on.
        expect(ids).toContain('adv.depTrig')
    })
})

describe('inlay image settings', () => {
    it.each([
        ['webp', ['risunestInlayWebpQuality', 'risunestInlayMaxDimension', 'risunestInlaySkipReencode', 'inlayPreserveMetadata', 'risunestInlayAnimationMaxFps']],
        ['jpeg', ['risunestInlayWebpQuality', 'risunestInlayMaxDimension', 'inlayPreserveMetadata', 'risunestInlayAnimationMaxFps']],
        ['png', ['risunestInlayMaxDimension', 'inlayPreserveMetadata', 'risunestInlayAnimationMaxFps']],
        ['original', []],
    ] as const)('offers the options that change what the %s format stores', (format, expected) => {
        const ctx = { db: { risunestInlayFormat: format } } as SettingContext
        const shown = inlayItems.filter((item) => item.bindKey && checkCondition(item, ctx)).map((item) => item.bindKey)
        expect(shown).toEqual(['risunestInlayFormat', ...expected, 'risunestInlayAnimationStillFrame'])
        expect(inlayItems.find((item) => item.bindKey === 'risunestInlayFormat')?.options?.selectOptions?.map((option) => option.value)).toContain(format)
    })

    it('finds a custom sidebar entry saved while the options were in the RisuNest tab', () => {
        for (const id of ['format', 'quality', 'maxDimension', 'skip', 'animationFps', 'animationStillFrame']) {
            expect(getFullSettingsData().filter((item) => item.id === `risunest.inlay.${id}`)).toHaveLength(1)
        }
    })

    it('bounds maximum dimension to the native u32 range', () => {
        const item = advancedSettingsItems.find(({ id }) => id === 'risunest.inlay.maxDimension')

        expect(item?.options).toMatchObject({ min: 0, max: 4_294_967_295, step: 1 })
    })

    it.each([
        [-1, 0],
        [12.6, 13],
        [4_294_967_296, 4_294_967_295],
    ])('normalizes manually entered maximum dimension %s before writing live settings', (input, expected) => {
        const item = advancedSettingsItems.find(({ id }) => id === 'risunest.inlay.maxDimension')
        const database = { risunestInlayMaxDimension: 0 } as Database

        item?.setValue?.(database, input)

        expect(database.risunestInlayMaxDimension).toBe(expected)
    })
})
