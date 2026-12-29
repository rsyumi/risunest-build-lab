import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// A reply is written while the reader does something.
const DO: Record<string, (page: any) => Promise<any>> = {
    nothing: async () => {},
    'side bar': page => page.setViewportSize({ width: 520, height: 700 }),
    turned: page => page.setViewportSize({ width: 700, height: 420 }),
    keyboard: page => page.setViewportSize({ width: 800, height: 380 }),
    input: page => z(page, 'composer', 160),
    'wheel up': async page => { for (let i = 0; i < 4; i++) { await page.mouse.wheel(0, -100); await page.waitForTimeout(40) } },
    'up and to the end': async page => { await page.mouse.wheel(0, -500); await page.waitForTimeout(400); await page.mouse.wheel(0, 3000) },
    'another chat and back': async page => { await z(page, 'switchTo', 'b'); await page.waitForTimeout(500); await z(page, 'switchTo', 'a') },
    'settings and back': async page => { await z(page, 'closeScreen'); await page.waitForTimeout(500); await z(page, 'openScreen') },
    'a message goes': page => z(page, 'remove', 5),
}
for (const kind of ['text', 'late']) for (const by of [0, 12, 200, 900]) for (const what of Object.keys(DO)) test(`stream ${kind} ${by} ${what}`, async ({ page }) => {
    const errors = await openPage(page, { a: many(60, kind), b: other }, 'a', { screen: true, db: { autoScrollToNewMessage: by === 0 } })
    await up(page, by)
    await z(page, 'append', [{ id: 'u', height: 80, role: 'user' }]); await settle(page, 700)
    if (!by) await z(page, 'jump', 'bottom')
    await z(page, 'startLive', 'r', 30)
    const grown = page.evaluate(() => window.zz.eachGrow(30, 2400, 20, 40))
    await page.waitForTimeout(1500)
    const before = await at(page)
    await DO[what](page); await page.waitForTimeout(700)
    const after = await at(page), moved = await shift(page, before)
    await z(page, 'record')
    await grown; await settle(page, 300)
    const frames: any[] = await z(page, 'stopRecord')
    const streamed = await at(page), during = await shift(page, after)
    await z(page, 'finishLive', 2400, kind === 'late' ? 'late' : '', 200); await settle(page, 1500)
    const done = await at(page), finish = await shift(page, streamed)
    await z(page, 'touch'); await settle(page, 600)
    note('stream', { rows: kind, by, what, moved, during, finish, touched: await shift(page, done), tops: [before.top, after.top, streamed.top, done.top], reads: [before.reading, after.reading, streamed.reading, done.reading],
        holes: frames.filter(f => f[2]).length, seams: Math.max(0, ...frames.map(f => Math.abs(f[4]))), errors: errors.slice(0, 2) })
})
