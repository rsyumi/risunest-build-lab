import { test } from '@playwright/test'
import { log, measure, openPage, rows, settle, touchEnd, z } from './zzLib'
for (const [way, from] of [['PageDown', 44], ['End', 5]] as const) for (const turn of [1, 2, 3, 4]) test(`keytrace ${way} ${turn}`, async ({ page, browserName }) => {
    await openPage(page, { a: rows(60, i => 80 + (i * 97 + turn * 31) % 400).map(row => ({ ...row, kind: 'late', ms: 120 })), b: rows(30, () => 150, 'b') }, 'a')
    await touchEnd(page)
    await z(page, 'jump', 'to', from); await settle(page, 3000)
    await page.mouse.click(400, 300)
    await page.evaluate(() => { (window as any).__log = [] })
    for (let i = 0; i < 40; i++) {
        await page.keyboard.press(way); await page.waitForTimeout(90)
        if ((await measure(page)).scrollTop > -1) break
    }
    await settle(page, 1800)
    const top = Math.round((await measure(page)).scrollTop)
    await page.keyboard.press(way); await settle(page, 900)
    log({ scene: 'keytrace', engine: browserName, way, turn, top, again: Math.round((await measure(page)).scrollTop), traced: await page.evaluate(() => ((window as any).__log ?? []).slice(-400)) })
})
