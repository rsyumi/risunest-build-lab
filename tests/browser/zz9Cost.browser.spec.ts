import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, up } from './zzNewLib'
import { begin, removeLast, write } from './zz9Lib'
// What does each piece of a reply cost in a long chat? Counts of Chromium for 200 pieces.
test.skip(({ browserName }) => browserName !== 'chromium')
for (const start of ['at the end', 'up 50', 'up 900', 'too short', 'inside', 'continued up 50']) for (let n = 1; n <= 3; n++) test(`cost ${start} ${n}`, async ({ page }) => {
    const cdp = await page.context().newCDPSession(page); await cdp.send('Performance.enable')
    const errors = await openPage(page, { a: many(4000, 'text'), b: other }, 'a', { screen: true, paged: true, db: { autoScrollToNewMessage: false } })
    await z(page, 'header', 80); await settle(page); await up(page, /\d/.test(start) ? Number(start.match(/\d+/)![0]) : start === 'too short' ? 50 : 0); await settle(page, 900)
    if (start === 'too short') { await removeLast(page); await page.waitForTimeout(400) }
    if (start.startsWith('continued')) await page.evaluate(() => { const zz = window.zz as any; zz.kind = 'text'; zz.startLive('m3999', 400, true) })
    else await begin(page, 'r')
    if (start === 'inside') { await write(page, 'r', 48, 1200); await page.mouse.wheel(0, -500) }
    await page.waitForTimeout(800)
    const get = async () => Object.fromEntries((await cdp.send('Performance.getMetrics')).metrics.map((m: any) => [m.name, m.value])) as any
    const a = await get(); const from = start === 'inside' ? 1224 : start.startsWith('continued') ? 424 : 48; await write(page, 'r', from, from + 24 * 199, 24, 40)
    const b = await get(), d = (k: string) => b[k] - a[k]
    note('cost', { start, n, layouts: d('LayoutCount'), styles: d('RecalcStyleCount'), layoutMs: Math.round(d('LayoutDuration') * 1000), styleMs: Math.round(d('RecalcStyleDuration') * 1000), scriptMs: Math.round(d('ScriptDuration') * 1000), taskMs: Math.round(d('TaskDuration') * 1000), end: (await at(page)).top, errors: errors.slice(0, 2) })
})
