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
