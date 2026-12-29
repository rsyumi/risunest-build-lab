import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// After a jump to the last message the list follows it again. Does a small move of a person end that, and what do messages do then?
const GO: Record<string, (page: any) => Promise<any>> = {
    latest: async page => { await up(page, 700); await z(page, 'jump', 'latest') },
    bottom: async page => { await up(page, 700); await z(page, 'jump', 'bottom') },
    'new message': async page => { await up(page, 0); await z(page, 'append', [{ id: 'k', height: 160, kind: 'text' }]); await page.waitForTimeout(900) },
}
const THEN: Record<string, (page: any) => Promise<any>> = {
    nothing: async () => {},
    'append 160': page => z(page, 'append', [{ id: 'n', height: 160, kind: 'text' }]),
    'append 1100': page => z(page, 'append', [{ id: 'n', height: 1100, kind: 'text' }]),
    'reply starts': async page => { await z(page, 'startLive', 'r', 30); await z(page, 'eachGrow', 30, 700, 30, 40) },
    'reply ends': async page => { await z(page, 'startLive', 'r', 30); await z(page, 'eachGrow', 30, 700, 30, 40); await z(page, 'finishLive', 700, 'text', 0, 100) },
    'grows 400': page => z(page, 'toggle', 'm59', 400),
}
for (const auto of [true, false]) for (const go of Object.keys(GO)) for (const by of [0, 1, 10, 23, 30, 120]) for (const wait of [30]) for (const then of Object.keys(THEN)) test(`end ${auto ? 'auto' : 'still'} ${go} ${by} ${wait} ${then}`, async ({ page }) => {
    const errors = await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, db: { autoScrollToNewMessage: auto } })
    await GO[go](page); await page.waitForTimeout(wait)
    const start = await at(page)
    if (by) { await page.mouse.wheel(0, -by); await page.waitForTimeout(500) }
    const before = await at(page)
    await THEN[then](page); await page.waitForTimeout(1500)
    const after = await at(page), moved = await shift(page, before)
    await z(page, 'touch'); await settle(page, 700)
    note('end', { auto, go, by, wait, then, start: start.top, before, after, moved, touched: (await at(page)).top, errors: errors.slice(0, 2) })
})
