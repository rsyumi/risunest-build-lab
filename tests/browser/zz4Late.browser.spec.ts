import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
for (const round of [1, 2]) for (const way of ['screen', 'chat', 'jump']) for (const ms of [120, 900, 1500, 3000]) for (const by of [0, 40, 700]) for (const which of ['all', 'last']) test(`late ${round} ${way} ${ms} ${by} ${which}`, async ({ page }) => {
    const rows = many(60, 'late', ms).map((row, i) => which === 'all' || i > 55 ? row : { ...row, kind: 'text' })
    const errors = await openPage(page, { a: rows, b: other }, 'a', { screen: true })
    await z(page, 'header', 64); await settle(page, ms + 300)
    await up(page, by); await settle(page, ms + 300)
    const before = await at(page)
    if (way === 'screen') { await z(page, 'closeScreen'); await page.waitForTimeout(450); await z(page, 'openScreen') }
    else if (way === 'chat') { await z(page, 'switchTo', 'b'); await settle(page, 450); await z(page, 'switchTo', 'a') }
    else { await z(page, 'jump', 'to', 5); await settle(page, 600); await z(page, 'jump', by ? 'to' : 'latest', 55) }
    await settle(page, ms + 1500)
    const back = await at(page)
    note('late', { round, way, ms, by, which, before, back, moved: way === 'jump' && by ? await z(page, 'whereIs', { id: 'm55', para: null }) : await shift(page, before), errors: errors.slice(0, 2) })
})
