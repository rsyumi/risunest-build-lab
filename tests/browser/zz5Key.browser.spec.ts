import { test } from '@playwright/test'
import { openPage, rng, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// A reply is written, and somebody pages up to read something again. How far does the page go?
const KEY: Record<string, (page: any) => Promise<any>> = {
    PageUp: page => page.keyboard.press('PageUp'),
    'Shift+Space': page => page.keyboard.press('Shift+Space'),
    'ArrowUp five times': async page => { for (let i = 0; i < 5; i++) { await page.keyboard.press('ArrowUp'); await page.waitForTimeout(160) } },
    'ArrowUp held': async page => { for (let i = 0; i < 20; i++) { await page.keyboard.down('ArrowUp'); await page.waitForTimeout(35) } await page.keyboard.up('ArrowUp') },
    wheel: async page => { for (let i = 0; i < 4; i++) { await page.mouse.wheel(0, -120); await page.waitForTimeout(90) } },
}
for (const way of ['quiet', 'paged', 'whole']) for (const start of ['at the end', 'scrolled', 'reopened']) for (const key of Object.keys(KEY)) for (let seed = 1; seed <= (way === 'quiet' ? 2 : 10); seed++) test(`key ${way} ${start} ${key} ${seed}`, async ({ page }) => {
    const next = rng(seed * 3571), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1))
    const errors = await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, paged: true, db: { autoScrollToNewMessage: true } })
    await up(page, start === 'at the end' ? 0 : 900)
    if (start === 'reopened') { await settle(page, 400); await z(page, 'switchTo', 'b'); await settle(page, 300); await z(page, 'switchTo', 'a'); await settle(page, 900) }
    await page.mouse.click(400, 300); await page.waitForTimeout(600)
    if (way === 'whole') { await z(page, 'promote'); await page.waitForTimeout(300) }
    if (way !== 'quiet') await z(page, 'busy', 'reply', '', int(60, 130), 24)
    await page.waitForTimeout(int(900, 1300))
    const before = await at(page)
    await z(page, 'record')
    await page.evaluate(() => { (window as any).zzLog = []; (window as any).zzZero = performance.now() })
    await KEY[key](page)
    await page.waitForTimeout(900)
    const after = await at(page), moved = await shift(page, before), frames: any[] = await z(page, 'stopRecord')
    const log = await page.evaluate(() => (window as any).zzLog.slice(0, 40).map((l: any[]) => [l[0] - Math.round((window as any).zzZero), ...l.slice(1)]))
    note('key', { log, way, start, key, seed, before, after, moved, errors: errors.slice(0, 2), path: frames.map(f => [f[0], f[1], f[5] ? `${f[5].id}:${f[5].top}` : null]).filter((f, i, all) => !i || f[1] !== all[i - 1][1]).slice(0, 30) })
})
