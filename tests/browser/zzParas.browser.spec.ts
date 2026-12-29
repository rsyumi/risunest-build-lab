import { test, type Page } from '@playwright/test'
import { openPage, rng, settle, z } from './zzLib'
import { at, many, note, other, shift } from './zzNewLib'
// Long messages with paragraphs, taller than the screen. The reader reads in the middle of one.
const phone = { width: 400, height: 800 }, lying = { width: 800, height: 400 }, wide = { width: 800, height: 700 }, narrow = { width: 520, height: 700 }
const DO: Record<string, { from: any; go: (page: Page) => Promise<any>; back: (page: Page) => Promise<any> }> = {
    'side bar': { from: wide, go: page => page.setViewportSize(narrow), back: page => page.setViewportSize(wide) },
    slides: { from: wide, go: async page => { for (let w = 780; w >= 520; w -= 20) { await page.setViewportSize({ width: w, height: 700 }); await page.waitForTimeout(16) } }, back: async page => { for (let w = 540; w <= 800; w += 20) { await page.setViewportSize({ width: w, height: 700 }); await page.waitForTimeout(16) } } },
    turned: { from: phone, go: page => page.setViewportSize(lying), back: page => page.setViewportSize(phone) },
}
function scenes(name: string) {
    for (const seed of [1, 2, 3, 4]) for (const prior of ['scrolled', 'commit', 'reopened', 'jumped']) for (const what of Object.keys(DO)) test(`${name} ${seed} ${prior} ${what}`, async ({ page }) => {
        const next = rng(seed * 17), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1))
        await page.setViewportSize(DO[what].from)
        await openPage(page, { a: many(40, 'paras', 0, () => int(1500, 4000)), b: other }, 'a')
        await page.mouse.move(200, 200)
        await z(page, 'jump', 'to', int(15, 25)); await settle(page, 700)
        if (prior !== 'jumped') { await page.mouse.wheel(0, int(700, 1200)); await settle(page, 900) }
        if (prior === 'commit') { await z(page, 'remove', 3); await settle(page, 1300) }
        if (prior === 'reopened') { await z(page, 'switchTo', 'b'); await settle(page, 300); await z(page, 'switchTo', 'a'); await settle(page, 1500) }
        const before = await at(page)
        await z(page, 'record')
        await DO[what].go(page); await settle(page, 1300)
        const frames: any[] = await z(page, 'stopRecord'), moved = await shift(page, before), after = await at(page)
        await DO[what].back(page); await settle(page, 1300)
        note(name, { seed, prior, what, moved, back: await shift(page, before), reads: [before.reading, after.reading, (await at(page)).reading], path: frames.map(f => f[5] && `${f[5].id}.${f[5].para}:${Math.round(f[5].top)}`).filter((p, i, all) => !i || p !== all[i - 1]).slice(0, 12) })
    })
}
scenes('paras')
test.describe('as iOS', () => {
    test.use({ userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148' })
    scenes('paras ios')
})
