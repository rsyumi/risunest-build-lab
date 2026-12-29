import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// A reply grows while a person above it scrolls: is the way as long as without the reply, and does the text rest afterwards?
const MOVE: Record<string, (page: any) => Promise<any>> = {
    nothing: async () => {},
    'wheel, one step': async page => { await page.mouse.wheel(0, -120) },
    'wheel, quick': async page => { for (let i = 0; i < 12; i++) { await page.mouse.wheel(0, -60); await page.waitForTimeout(40) } },
    'wheel, fling': async page => { for (let d = 90; d > 1; d *= 0.92) { await page.mouse.wheel(0, -Math.round(d)); await page.waitForTimeout(16) } },
    'wheel, slow': async page => { for (let i = 0; i < 8; i++) { await page.mouse.wheel(0, -60); await page.waitForTimeout(300) } },
    'wheel, down': async page => { for (let i = 0; i < 6; i++) { await page.mouse.wheel(0, 60); await page.waitForTimeout(100) } },
    PageUp: async page => { await page.keyboard.press('PageUp') },
    PageDown: async page => { await page.keyboard.press('PageDown') },
    'ArrowUp ten times': async page => { for (let i = 0; i < 10; i++) { await page.keyboard.press('ArrowUp'); await page.waitForTimeout(120) } },
}
for (const round of [1, 2]) for (const by of [900, 2500]) for (const [every, step] of [[0, 0], [50, 12], [200, 48]]) for (const move of Object.keys(MOVE)) test(`live ${round} ${by} ${every} ${move}`, async ({ page }) => {
    const errors = await openPage(page, { a: many(80, 'text'), b: other }, 'a', { screen: true })
    await up(page, by)
    await page.mouse.click(400, 300); await page.waitForTimeout(1100)
    if (every) await z(page, 'busy', 'reply', '', every, step)
    await page.waitForTimeout(600)
    const before = await at(page)
    await z(page, 'record')
    await MOVE[move](page)
    const done = await at(page), own = await shift(page, before)
    await page.waitForTimeout(2200)
    const after = await at(page), moved = await shift(page, before)
    const frames: any[] = await z(page, 'stopRecord')
    await z(page, 'idle')
    const id = before.reading.id, first = before.reading.top
    const way = frames.map(f => [f[0], f[3].find((r: any) => r[0] === id)?.[1]]).map(([t, y]) => [t, y === undefined ? null : Math.round(y - first)]).filter((f, i, all) => !i || f[1] !== all[i - 1][1]).slice(0, 80)
    note('live', { round, by, every, move, before, own, moved, done: done.top, after, way, errors: errors.slice(0, 2) })
})
