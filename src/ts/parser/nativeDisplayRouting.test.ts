// @vitest-environment jsdom

import { beforeEach, expect, it, vi } from 'vitest'
import type { PlatformShape } from '../platform.testSupport'

const shape = vi.hoisted(() => ({ current: { runtime: 'tauri', os: 'windows' } as PlatformShape }))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() => shape.current))

import { createLocalDeviceMarkers } from '../storage/deviceMarkers'
import { getNativeDisplayRender, loadDeviceSettings, updateNativeDisplayRender } from '../storage/deviceSettings'
import { routesDisplayNatively } from './nativeDisplayRouting'

beforeEach(() => {
    localStorage.clear()
    loadDeviceSettings(createLocalDeviceMarkers(localStorage))
    shape.current = { runtime: 'tauri', os: 'windows' }
})

it('routes short messages and long prose to the app core on every native platform', () => {
    for (const os of ['windows', 'macos', 'linux', 'android', 'ios'] as const) {
        shape.current = { runtime: 'tauri', os }
        expect(routesDisplayNatively('short'), os).toBe(true)
        expect(routesDisplayNatively('a'.repeat(65_536)), os).toBe(true)
    }
})

it('respects a local opt-out until cleared and always renders on the page for web', () => {
    expect(updateNativeDisplayRender(false)).toBe(true)
    expect(routesDisplayNatively('short')).toBe(false)
    expect(updateNativeDisplayRender(null)).toBe(true)
    expect(routesDisplayNatively('short')).toBe(true)
    expect(updateNativeDisplayRender(true)).toBe(true)
    expect(routesDisplayNatively('short')).toBe(true)
    shape.current = { runtime: 'web', os: 'windows' }
    expect(routesDisplayNatively('short')).toBe(false)
})

it('uses the native default when the local preference is invalid or unreadable', () => {
    localStorage.setItem('risuNestNativeDisplayRender', 'invalid')
    expect(getNativeDisplayRender()).toBeNull()
    expect(routesDisplayNatively('short')).toBe(true)
    const markers = createLocalDeviceMarkers(localStorage)
    loadDeviceSettings(markers)
    markers.getItem = () => { throw new Error('storage unavailable') }
    expect(getNativeDisplayRender()).toBeNull()
    expect(routesDisplayNatively('short')).toBe(true)
})
