import { test, type Page } from '@playwright/test'
import { openPage, rng, settle, z } from './zzLib'
import { at, many, note, other, shift } from './zzNewLib'
// Long turns of the wheel, a trackpad that runs on, keys and jumps through hundreds of messages.
const MOVE: Record<string, (page: Page) => Promise<any>> = {
    'wheel 60 x 400': async page => { for (let i = 0; i < 60; i++) { await page.mouse.wheel(0, -400); await page.waitForTimeout(30) } },
    'wheel down 60 x 400': async page => { for (let i = 0; i < 60; i++) { await page.mouse.wheel(0, 400); await page.waitForTimeout(30) } },
    trackpad: async page => { for (let d = 260; d >= 1; d *= 0.965) { await page.mouse.wheel(0, -Math.max(1, Math.round(d))); await page.waitForTimeout(14) } },
    'page up x 12': async page => { for (let i = 0; i < 12; i++) { await page.keyboard.press('PageUp'); await page.waitForTimeout(120) } },
    'page down x 12': async page => { for (let i = 0; i < 12; i++) { await page.keyboard.press('PageDown'); await page.waitForTimeout(120) } },
    home: page => page.keyboard.press('Home'),
    end: page => page.keyboard.press('End'),
    'wheel, jump': async page => { for (let i = 0; i < 5; i++) { await page.mouse.wheel(0, -300); await page.waitForTimeout(40) } await z(page, 'jump', 'to', 60) },
}
for (const seed of [1, 2, 3]) for (const commit of [false, true]) for (const what of Object.keys(MOVE)) test(`long ${seed} ${commit} ${what}`, async ({ page }) => {
    const next = rng(seed * 53), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1)), kinds = ['', 'late', 'slow', 'late']
    const errors = await openPage(page, { a: many(400, '', 0, () => int(60, 900)).map(row => ({ ...row, kind: kinds[int(0, 3)], ms: int(60, 500) })), b: other }, 'a')
    await z(page, 'jump', 'to', 200); await settle(page, 900)
    await page.mouse.click(400, 300)
    await page.mouse.wheel(0, -50); await settle(page, 900)
    const before = await at(page)
    await z(page, 'record')
    const change = commit ? (async () => { await page.waitForTimeout(500); await z(page, 'remove', 5) })() : null
    await MOVE[what](page); await change
    await page.waitForTimeout(450)
    const stopped = await at(page), stop = await page.evaluate(() => performance.now())
    await settle(page, 3000)
    const rested = await at(page), rest = await shift(page, stopped)
    const frames: any[] = await z(page, 'stopRecord')
    await z(page, 'toggle', rested.reading?.id === 'm199' ? 'm198' : 'm199', 333); await settle(page, 700)
    const later = await shift(page, rested)
    await z(page, 'touch'); await settle(page, 1300)
    note('long', { seed, commit, what, tops: [before.top, stopped.top, rested.top], reads: [before.reading, stopped.reading, rested.reading], rest, later, touched: await shift(page, rested), holes: rested.holes, blank: frames.filter(f => f[2]).length, empty: frames.filter(f => !f[3].length).length, n: frames.length, seams: Math.max(0, ...frames.map(f => Math.abs(f[4]))), errors: errors.slice(0, 2) })
})
