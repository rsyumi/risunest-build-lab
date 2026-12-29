import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, up } from './zzNewLib'
// How fast may a reply grow before somebody at its end cannot leave with the middle button or a selection? One line is 24 px.
test.use({ launchOptions: async ({ browserName }, use) => use(browserName === 'chromium' ? { ignoreDefaultArgs: ['--hide-scrollbars'], args: ['--enable-blink-features=MiddleClickAutoscroll'] } : {}) })
const top = (page: any) => page.evaluate(() => Math.round(window.zz.list.scrollTop))
for (const start of ['to the end', 'at the end']) for (const [every, step] of [[60, 24], [120, 24], [240, 24], [480, 24], [150, 72], [300, 72], [600, 72]]) for (const move of ['middle 40', 'middle 100', 'middle 250', 'selected', 'found 900']) for (let n = 1; n <= 3; n++) test(`rate ${start} ${every} ${step} ${move} ${n}`, async ({ page, browserName }) => {
    test.skip(move.startsWith('middle') && browserName !== 'chromium')
    const errors = await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, paged: true, db: { autoScrollToNewMessage: true } })
    await z(page, 'header', 80); await page.mouse.move(400, 400)
    if (start === 'to the end') await z(page, 'jump', 'bottom'); else await up(page, 0)
    await settle(page, 1500)
    await page.evaluate(() => { (window.zz as any).kind = 'text' })
    await z(page, 'busy', 'reply', 'm59', every, step); await page.waitForTimeout(3000 + n * 37)
    const before = await at(page), tops = [await top(page)]
    if (move.startsWith('found')) await page.evaluate(() => window.zz.list.scrollBy({ top: -900, behavior: 'instant' }))
    else if (move.startsWith('middle')) { await page.mouse.move(400, 500); await page.mouse.down({ button: 'middle' }); await page.mouse.move(400, 500 - Number(move.split(' ')[1]), { steps: 5 }); for (let i = 0; i < 4; i++) { await page.waitForTimeout(500); tops.push(await top(page)) } await page.mouse.up({ button: 'middle' }) }
    else {
        await page.mouse.move(300, 400); await page.mouse.down(); await page.mouse.move(300, 20, { steps: 6 })
        for (let i = 0; i < 20; i++) { await page.waitForTimeout(100); await page.mouse.move(300 + i % 2, 20); if (i % 5 === 4) tops.push(await top(page)) }
        await page.mouse.up()
    }
    await page.waitForTimeout(700); tops.push(await top(page))
    note('rate', { start, every, step, move, n, before, after: await at(page), tops, errors: errors.slice(0, 2) })
})
