import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, up } from './zzNewLib'
// A long reply with text is written at the end. Without wheel, key or finger a person goes back inside that reply.
test.use({ launchOptions: async ({ browserName }, use) => use(browserName === 'chromium' ? { ignoreDefaultArgs: ['--hide-scrollbars'], args: ['--enable-blink-features=MiddleClickAutoscroll'] } : {}) })
const top = (page: any) => page.evaluate(() => Math.round(window.zz.list.scrollTop))
const find = (page: any, by: number) => page.evaluate((by: number) => window.zz.list.scrollBy({ top: -by, behavior: 'instant' }), by)
for (const start of ['to the end', 'at the end']) for (const state of ['growing', 'paused', 'paused long']) for (const move of ['found 300', 'found 900', 'found 1500', 'middle button', 'selected']) for (let n = 1; n <= 3; n++) test(`inside ${start} ${state} ${move} ${n}`, async ({ page, browserName }) => {
    test.skip(move.startsWith('middle') && browserName !== 'chromium')
    const errors = await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, paged: true, db: { autoScrollToNewMessage: true } })
    await z(page, 'header', 80); await page.mouse.move(400, 400)
    if (start === 'to the end') await z(page, 'jump', 'bottom'); else await up(page, 0)
    await settle(page, 1500)
    await page.evaluate(() => { (window.zz as any).kind = 'text' })
    await z(page, 'busy', 'reply', 'm59', 40, 30); await page.waitForTimeout(3000 + n * 37)
    if (state !== 'growing') { await z(page, 'idle'); await page.waitForTimeout(state === 'paused' ? 300 : 2500) }
    const before = await at(page), tops = [await top(page)]
    const act = async () => {
        if (move.startsWith('found')) return find(page, Number(move.split(' ')[1]))
        if (move === 'middle button') { await page.mouse.move(400, 400); await page.mouse.down({ button: 'middle' }); await page.mouse.move(400, 300, { steps: 5 }); await page.waitForTimeout(1000); return page.mouse.up({ button: 'middle' }) }
        await page.mouse.move(300, 400); await page.mouse.down(); await page.mouse.move(300, 20, { steps: 6 })
        for (let i = 0; i < 10; i++) { await page.waitForTimeout(100); await page.mouse.move(300 + i % 2, 20) }
        await page.mouse.up()
    }
    for (let i = 0; i < 2; i++) { await act(); tops.push(await top(page)); await page.waitForTimeout(700); tops.push(await top(page)) }
    note('inside', { start, state, move, n, before, after: await at(page), tops, errors: errors.slice(0, 2) })
})
