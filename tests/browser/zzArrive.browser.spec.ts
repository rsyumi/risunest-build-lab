import { test, type Page } from '@playwright/test'
import { log, measure, openPage, rows, settle, touchEnd, z } from './zzLib'
// Every way of a person to the end, while the messages there still get their heights. "again" is the same way once more.
const ways = ['End', 'PageDown', 'wheel', 'finger', 'bar', 'button'] as const
test.use({ hasTouch: ({ browserName }, use) => use(browserName === 'chromium') })
async function go(page: Page, way: string) {
    const top = async () => (await measure(page)).scrollTop
    if (way === 'End') return page.keyboard.press('End')
    if (way === 'button') return void await z(page, 'jump', 'bottom')
    for (let i = 0; i < 60; i++) {
        if (way === 'PageDown') { await page.keyboard.press('PageDown'); await page.waitForTimeout(90) }
        if (way === 'wheel') { await page.mouse.wheel(0, 700); await page.waitForTimeout(30) }
        if (way === 'finger') {
            const cdp = await page.context().newCDPSession(page); let y = 560
            const send = (type: string) => cdp.send('Input.dispatchTouchEvent', { type: type as any, touchPoints: type === 'touchEnd' ? [] : [{ x: 400, y }] })
            await send('touchStart'); for (let k = 0; k < 6; k++) { y -= 80; await send('touchMove'); await page.waitForTimeout(8) }
            await send('touchEnd'); await page.waitForTimeout(120)
        }
        if (await top() > -1) return
    }
}
for (const ms of [120, 500]) for (const from of ['far', 'near']) for (const way of ways) for (const turn of [1, 2, 3, 4]) test(`arrive ${ms} ${from} ${way} ${turn}`, async ({ page, browserName }) => {
    test.skip(way === 'bar' || (way === 'finger' && browserName !== 'chromium'))
    const errors = await openPage(page, { a: rows(60, i => 80 + (i * 97 + turn * 31) % 400).map(row => ({ ...row, kind: 'late', ms })), b: rows(30, () => 150, 'b') }, 'a')
    await touchEnd(page)
    await z(page, 'jump', 'to', from === 'far' ? 5 : 44); await settle(page, 3000)
    await page.mouse.click(400, 300)
    const start = Math.round((await measure(page)).scrollTop), out: any[] = []
    for (let press = 0; press < 3; press++) {
        await go(page, way); await settle(page, 1800)
        const m = await measure(page), last = m.visible.at(-1)
        out.push([Math.round(m.scrollTop), last?.id])
    }
    log({ kind: 'mine', engine: browserName, scene: 'arrive', ms, from, way, turn, start, out, errors: errors.slice(0, 2) })
})
