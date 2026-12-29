import { execFileSync } from 'node:child_process'
import { test } from '@playwright/test'
import { openPage, rng, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// The wheel of a real mouse: the browser glides to the place, unlike for the wheel events of the test tools.
test.use({ headless: false, launchOptions: { args: ['--window-position=0,0', '--window-size=1000,950', '--enable-smooth-scrolling'] } })
const x = (...args: string[]) => execFileSync('xdotool', args)
for (const way of ['quiet', 'paged', 'whole']) for (const start of ['at the end', 'scrolled']) for (const gap of [40, 250]) for (let seed = 1; seed <= (way === 'quiet' ? 2 : 10); seed++) test(`glide ${way} ${start} ${gap} ${seed}`, async ({ page }) => {
    const next = rng(seed * 3571), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1))
    const errors = await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, paged: true, db: { autoScrollToNewMessage: true } })
    await up(page, start === 'at the end' ? 0 : 900)
    x('mousemove', '400', '500'); await page.waitForTimeout(600)
    if (way === 'whole') { await z(page, 'promote'); await page.waitForTimeout(300) }
    if (way !== 'quiet') await z(page, 'busy', 'reply', '', int(60, 130), 24)
    await page.waitForTimeout(int(900, 1300))
    const before = await at(page)
    await z(page, 'record')
    for (let i = 0; i < 5; i++) { x('click', '4'); await page.waitForTimeout(gap) }
    await page.waitForTimeout(900)
    const after = await at(page), moved = await shift(page, before), frames: any[] = await z(page, 'stopRecord')
    note('key', { way, start, key: `glide ${gap}`, seed, before, after, moved, errors: errors.slice(0, 2), path: frames.map(f => [f[0], f[1], f[5] ? `${f[5].id}:${f[5].top}` : null]).filter((f, i, all) => !i || f[1] !== all[i - 1][1]).slice(0, 40) })
})
