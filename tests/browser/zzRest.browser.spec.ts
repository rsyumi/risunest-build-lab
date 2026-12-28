import { test } from '@playwright/test'
import { measure, openPage, rng, settle, z } from './zzLib'
import { at, heightOf, many, note, other, shift } from './zzNewLib'
// Rows are drawn again while the wheel turns and get their heights before it has rested. What is left to correct, and when does it come?
const CHANGE: Record<string, any[]> = { remove: ['remove', 5], insert: ['insert', 5, { id: 'n', height: 300 }] }
for (const seed of [1, 2, 3, 4, 5, 6, 7, 8]) for (const change of Object.keys(CHANGE)) for (const [ms, more] of [[120, 1], [120, 3], [300, 0], [300, 2], [600, 0]] as const) test(`rest ${seed} ${change} ${ms} ${more}`, async ({ page }) => {
    const next = rng(seed * 31), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1))
    await openPage(page, { a: many(200, 'late', ms, () => int(60, 700)), b: other }, 'a')
    await z(page, 'jump', 'to', int(60, 140)); await settle(page, 900)
    await page.mouse.wheel(0, -int(20, 300)); await settle(page, 900)
    await z(page, 'record')
    for (let i = 0; i < 3; i++) { await page.mouse.wheel(0, -60); await page.waitForTimeout(50) }
    await z(page, ...(CHANGE[change] as [string]))
    // The turn goes on, or has ended with the step before the change.
    for (let i = 0; i < more; i++) { await page.waitForTimeout(50); await page.mouse.wheel(0, -60) }
    const wheeled = await at(page)
    await page.waitForTimeout(ms + 250)
    const drawn = await at(page)
    await settle(page, 2500)
    const rested = await at(page), left = await shift(page, drawn), own = await shift(page, wheeled)
    const frames: any[] = await z(page, 'stopRecord')
    // Something small far below gets another height much later.
    const m = await measure(page), index = Math.min(198, Number(m.visible.at(-1).id.slice(1)) + 2)
    await z(page, 'toggle', `m${index}`, 90); await settle(page, 800)
    const later = await shift(page, rested), then = await at(page)
    await z(page, 'touch'); await settle(page, 1500)
    note('rest', { seed, change, ms, more, own, left, later, commit: await shift(page, then), tops: [wheeled.top, drawn.top, rested.top, then.top], holes: rested.holes, seams: Math.max(...frames.map(f => Math.abs(f[4]))) })
})
