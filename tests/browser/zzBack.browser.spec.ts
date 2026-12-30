import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// The way back over the settings for a reader above the end, whose rows get their heights late. The same again and again.
for (let round = 0; round < 12; round++) for (const way of ['screen', 'chat']) for (const ms of [120, 400]) for (const by of [40, 700]) test(`back ${round} ${way} ${ms} ${by}`, async ({ page }) => {
    await openPage(page, { a: many(60, 'late', ms), b: other }, 'a', { screen: true })
    await z(page, 'header', 64); await settle(page, ms + 200)
    await up(page, by); await settle(page, ms + 200)
    const before = await at(page)
    if (way === 'screen') { await z(page, 'closeScreen'); await page.waitForTimeout(450) } else { await z(page, 'switchTo', 'b'); await settle(page, 450) }
    const saved = await z(page, 'saved', 'a')
    await page.evaluate(async way => { const wait = way === 'screen' ? window.zz.openScreen() : window.zz.switchTo('a'); await wait; window.zz.record() }, way)
    await settle(page, 2200)
    const frames: any[] = await z(page, 'stopRecord'), back = await at(page)
    note('back', { round, way, ms, by, before, saved, back, moved: await shift(page, before),
        path: frames.map(f => [f[0], f[1], f[2], ...f[3].slice(0, 5).map((r: any) => r.join(':'))]).filter((f, i, all) => !i || f.slice(1).join() !== all[i - 1].slice(1).join()).slice(0, 16) })
})
