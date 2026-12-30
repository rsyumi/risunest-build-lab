import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, up } from './zzNewLib'
// The questions beside zz5Rate: a click that does not move, the middle button after a click, a selection in the view, and a jump that a commit can run into.
test.use({ launchOptions: async ({ browserName }, use) => use(browserName === 'chromium' ? { ignoreDefaultArgs: ['--hide-scrollbars'], args: ['--enable-blink-features=MiddleClickAutoscroll'] } : {}) })
const top = (page: any) => page.evaluate(() => Math.round(window.zz.list.scrollTop))
const wait = async (page: any, tops: number[], times = 4) => { for (let i = 0; i < times; i++) { await page.waitForTimeout(500); tops.push(await top(page)) } }
const MOVE: Record<string, (page: any, tops: number[]) => Promise<any>> = {
    'middle clicked, then moved 40': async (page, tops) => { await page.mouse.move(400, 500); await page.mouse.click(400, 500, { button: 'middle' }); await page.mouse.move(400, 460, { steps: 5 }); await wait(page, tops); await page.mouse.click(400, 460) },
    'middle clicked, then moved 100': async (page, tops) => { await page.mouse.move(400, 500); await page.mouse.click(400, 500, { button: 'middle' }); await page.mouse.move(400, 400, { steps: 5 }); await wait(page, tops); await page.mouse.click(400, 400) },
    'middle clicked twice': async (page, tops) => { await page.mouse.move(400, 500); await page.mouse.click(400, 500, { button: 'middle' }); await page.waitForTimeout(300); await page.mouse.click(400, 500, { button: 'middle' }); await wait(page, tops) },
    clicked: async (page, tops) => { for (let i = 0; i < 8; i++) { await page.mouse.move(300 + i * 20, 500); await page.mouse.down(); await page.waitForTimeout(120); await page.mouse.up(); await page.waitForTimeout(130) } await wait(page, tops) },
    'pressed for two seconds': async (page, tops) => { await page.mouse.move(300, 500); await page.mouse.down(); await wait(page, tops); await page.mouse.up(); await wait(page, tops) },
    'selected in the view': async (page, tops) => { await page.mouse.move(300, 500); await page.mouse.down(); await page.mouse.move(300, 380, { steps: 6 }); await wait(page, tops); await page.mouse.up(); await wait(page, tops) },
    'released outside': async (page, tops) => { await page.mouse.move(300, 500); await page.mouse.down(); await page.mouse.move(300, 480); await page.evaluate(() => window.dispatchEvent(new Event('blur'))); await wait(page, tops); await page.mouse.up() },
}
const RATE = [[60, 24], [40, 30], [240, 24]]
for (const start of ['to the end', 'at the end']) for (const kind of ['reply', 'heights']) for (const [every, step] of kind === 'reply' ? RATE : [[200, 200]]) for (const move of Object.keys(MOVE)) for (let n = 1; n <= 3; n++) test(`mouse ${start} ${kind} ${every} ${move} ${n}`, async ({ page, browserName }) => {
    test.skip(move.startsWith('middle') && browserName !== 'chromium')
    const errors = await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, paged: true, db: { autoScrollToNewMessage: true } })
    await z(page, 'header', 80); await page.mouse.move(400, 400)
    if (start === 'to the end') await z(page, 'jump', 'bottom'); else await up(page, 0)
    await settle(page, 1500)
    await page.evaluate(() => { (window.zz as any).kind = 'text' })
    await z(page, 'busy', kind, 'm59', every, step); await page.waitForTimeout(3000 + n * 37)
    const before = await at(page), tops = [await top(page)]
    await MOVE[move](page, tops)
    await page.waitForTimeout(700); tops.push(await top(page))
    note('mouse', { start, kind, every, step, move, n, before, after: await at(page), tops, errors: errors.slice(0, 2) })
})
for (const start of ['to the end', 'at the end']) for (const [every, step] of [[60, 24], [40, 30]]) for (const by of [300, 900]) for (let n = 1; n <= 12; n++) test(`race ${start} ${every} ${by} ${n}`, async ({ page }) => {
    const errors = await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, paged: true, db: { autoScrollToNewMessage: true } })
    if (start === 'to the end') await z(page, 'jump', 'bottom'); else await up(page, 0)
    await settle(page, 1500)
    await page.evaluate(() => { (window.zz as any).kind = 'text' })
    await z(page, 'busy', 'reply', 'm59', every, step); await page.waitForTimeout(3000 + n * 37)
    const before = await at(page)
    await page.evaluate((by: number) => window.zz.list.scrollBy({ top: -by, behavior: 'instant' }), by)
    await page.waitForTimeout(700)
    note('race', { start, every, by, n, before, after: await at(page), tops: [await top(page)], errors: errors.slice(0, 2) })
})
