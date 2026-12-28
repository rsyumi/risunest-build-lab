import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// Rows do not come to rest after a jump or after the chat was opened again: does the list still follow a person at once?
const START: Record<string, (page: any) => Promise<any>> = {
    jumped: page => z(page, 'jump', 'to', 40),
    reopened: async page => { await up(page, 2500); await settle(page, 400); await z(page, 'switchTo', 'b'); await settle(page, 400); await z(page, 'switchTo', 'a') },
}
const MOVE: Record<string, (page: any) => Promise<any>> = {
    nothing: async () => {},
    'one step': async page => { await page.mouse.wheel(0, -180) },
    'one step down': async page => { await page.mouse.wheel(0, 180) },
    'small steps': async page => { for (let i = 0; i < 9; i++) { await page.mouse.wheel(0, -20); await page.waitForTimeout(90) } },
    PageUp: async page => { await page.keyboard.press('PageUp') },
}
const row = (page: any, over: boolean) => page.evaluate((over: boolean) => {
    const box = window.zz.list.getBoundingClientRect(), rows = ([...window.zz.list.querySelectorAll('[data-zz-id]')] as HTMLElement[]).sort((a, b) => a.getBoundingClientRect().top - b.getBoundingClientRect().top)
    const seen = rows.filter(e => e.getBoundingClientRect().bottom > box.top && e.getBoundingClientRect().top < box.bottom)
    return (over ? rows[rows.indexOf(seen[0]) - 2] : seen.at(-1))?.dataset.zzId
}, over)
for (const round of [1, 2]) for (const start of Object.keys(START)) for (const busy of ['quiet', 'heights above', 'heights below', 'grows below', 'drawn again']) for (const move of Object.keys(MOVE)) for (const wait of [250, 2500]) test(`hold ${round} ${start} ${busy} ${move} ${wait}`, async ({ page }) => {
    const errors = await openPage(page, { a: many(60, busy === 'drawn again' ? 'late' : ''), b: other }, 'a', { screen: true })
    await page.mouse.click(400, 300)
    await START[start](page)
    await page.waitForTimeout(120)
    if (busy !== 'quiet') await z(page, 'busy', busy === 'drawn again' ? 'commits' : busy.split(' ')[0], busy === 'drawn again' ? '' : await row(page, busy.endsWith('above')), busy === 'drawn again' ? 400 : 100, 40)
    await page.waitForTimeout(wait)
    const before = await at(page)
    await z(page, 'record')
    await MOVE[move](page)
    await page.waitForTimeout(1600)
    const after = await at(page), moved = await shift(page, before)
    const frames: any[] = await z(page, 'stopRecord')
    await z(page, 'idle')
    // How far the row that was read has gone in each frame.
    const id = before.reading.id, first = before.reading.top
    const way = frames.map(f => [f[0], f[3].find((r: any) => r[0] === id)?.[1]]).map(([t, y]) => [t, y === undefined ? null : Math.round(y - first)]).filter((f, i, all) => !i || f[1] !== all[i - 1][1]).slice(0, 40)
    note('hold', { round, start, busy, move, wait, before, after, moved, way, errors: errors.slice(0, 2) })
})
