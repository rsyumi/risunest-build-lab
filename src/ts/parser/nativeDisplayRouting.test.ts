import { beforeEach, expect, it, vi } from 'vitest'
import type { PlatformShape } from '../platform.testSupport'

const shape = vi.hoisted(() => ({ current: { runtime: 'tauri', os: 'windows' } as PlatformShape }))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() => shape.current))

import { routesDisplayNatively } from './nativeDisplayRouting'

beforeEach(() => {
    shape.current = { runtime: 'tauri', os: 'windows' }
})

it('routes short messages and long prose to the app core on every native platform', () => {
    for (const os of ['windows', 'macos', 'linux', 'android', 'ios'] as const) {
        shape.current = { runtime: 'tauri', os }
        expect(routesDisplayNatively('short'), os).toBe(true)
        expect(routesDisplayNatively('a'.repeat(65_536)), os).toBe(true)
    }
})

it('renders on the page for web', () => {
    shape.current = { runtime: 'web', os: 'windows' }
    expect(routesDisplayNatively('short')).toBe(false)
})
