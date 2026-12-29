import { test } from '@playwright/test'
import { log, measure, openPage, rows, settle, touchEnd, z } from './zzLib'
// The End key and the button to the end, from far up, soon after a jump and after a rest.
for (const kind of ['text', 'late']) for (const wait of [700, 3000]) for (const how of ['End', 'button']) for (const turn of [1, 2, 3]) test(`keys ${kind} ${wait} ${how} ${turn}`, async ({ page }) => {
    const errors = await openPage(page, { a: rows(60, i => 80 + (i * 97) % 400).map(row => ({ ...row, kind, ms: 120 })), b: rows(30, () => 150, 'b') }, 'a')
    await touchEnd(page)
    await z(page, 'jump', 'to', 5); await settle(page, wait)
    await page.mouse.click(400, 300)
    const from = Math.round((await measure(page)).scrollTop), tops: number[] = []
    for (let press = 0; press < 3; press++) {
        if (how === 'End') await page.keyboard.press('End'); else await z(page, 'jump', 'bottom')
        await settle(page, 1500)
        tops.push(Math.round((await measure(page)).scrollTop))
    }
    log({ kind: 'mine', engine: test.info().project.name, scene: 'keys', rows: kind, wait, how, turn, from, tops, errors: errors.slice(0, 2) })
})
