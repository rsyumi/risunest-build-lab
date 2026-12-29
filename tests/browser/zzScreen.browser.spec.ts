import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// The settings are opened and closed: the whole screen goes away and comes back.
const AWAY: Record<string, (page: any) => Promise<any>> = {
    nothing: async () => {},
    'append 1100': page => z(page, 'append', [{ id: 'n', height: 1100, kind: 'text' }]),
    'append 100': page => z(page, 'append', [{ id: 'n', height: 100, kind: 'text' }]),
    narrower: page => page.setViewportSize({ width: 520, height: 700 }),
}
for (const way of ['screen', 'chat']) for (const header of [0, 64]) for (const kind of ['text', 'late']) for (const by of [0, 12, 40, 700]) for (const away of Object.keys(AWAY)) test(`screen ${way} ${header} ${kind} ${by} ${away}`, async ({ page }) => {
    const errors = await openPage(page, { a: many(60, kind), b: other }, 'a', { screen: true })
    await z(page, 'header', header); await settle(page)
    await up(page, by)
    const before = await at(page)
    if (way === 'screen') await z(page, 'closeScreen'); else await z(page, 'switchTo', 'b')
    const saved = await z(page, 'saved', 'a')
    if (way === 'screen') { await page.waitForTimeout(300); await AWAY[away](page) }
    else { await settle(page, 300); if (away.startsWith('append')) await z(page, 'append', [{ id: 'n', height: Number(away.split(' ')[1]), kind: 'text' }], true, 'a'); else await AWAY[away](page) }
    await page.waitForTimeout(150)
    if (way === 'screen') await z(page, 'openScreen'); else await z(page, 'switchTo', 'a')
    await settle(page, 1800)
    const back = await at(page), moved = await shift(page, before)
    await z(page, 'toggle', 'm57', 700); await settle(page, 700)
    note('screen', { way, header, rows: kind, by, away, before, saved, back, moved, grown: await at(page), errors: errors.slice(0, 2) })
})

// What comes after the way back: a swiped or a new message, with automatic scrolling off.
const THEN: Record<string, (page: any) => Promise<any>> = {
    'swipe 1100': page => z(page, 'replace', 59, { id: 'n', height: 1100, kind: 'text' }),
    'swipe 100': page => z(page, 'replace', 59, { id: 'n', height: 100, kind: 'text' }),
    'append 1100': page => z(page, 'append', [{ id: 'n', height: 1100, kind: 'text' }]),
    'side bar': page => page.setViewportSize({ width: 520, height: 700 }),
    keyboard: page => page.setViewportSize({ width: 800, height: 380 }),
    'remove, append': async page => { await z(page, 'remove', 59); await page.waitForTimeout(400); await z(page, 'append', [{ id: 'n', height: 1100, kind: 'text' }]) },
}
for (const way of ['none', 'screen', 'chat']) for (const by of [0, 12, 700]) for (const wait of [300, 2500]) for (const then of Object.keys(THEN)) test(`then ${way} ${by} ${wait} ${then}`, async ({ page }) => {
    await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, db: { autoScrollToNewMessage: false } })
    await up(page, by)
    if (way === 'screen') { await z(page, 'closeScreen'); await page.waitForTimeout(400); await z(page, 'openScreen') }
    if (way === 'chat') { await z(page, 'switchTo', 'b'); await settle(page, 300); await z(page, 'switchTo', 'a') }
    await page.waitForTimeout(wait)
    const back = await at(page)
    await THEN[then](page); await settle(page, 1500)
    const after = await at(page), moved = await shift(page, back)
    await z(page, 'touch'); await settle(page, 500)
    note('then', { way, by, wait, then, back, after, moved, touched: (await at(page)).top })
})
