import { test } from '@playwright/test'
import { openPage, rng, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// Nobody touches the list. Messages above and below what is read change in any order: does the text stay?
for (const start of ['scrolled', 'reopened', 'jumped']) for (const quick of [true, false]) for (let seed = 1; seed <= 30; seed++) test(`storm ${start} ${quick} ${seed}`, async ({ page }) => {
    const next = rng(seed * 7919), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1))
    const errors = await openPage(page, { a: many(80, 'text'), b: other }, 'a', { screen: true, db: { autoScrollToNewMessage: false } })
    if (start === 'jumped') await z(page, 'jump', 'to', 50); else await up(page, 2500)
    if (start === 'reopened') { await settle(page, 400); await z(page, 'switchTo', 'b'); await settle(page, 300); await z(page, 'switchTo', 'a') }
    await settle(page, 900)
    const rows: { over: string[]; under: string[] } = await page.evaluate(() => {
        const box = window.zz.list.getBoundingClientRect(), all = ([...window.zz.list.querySelectorAll('[data-zz-id]')] as HTMLElement[]).filter(e => e.getClientRects().length).sort((a, b) => a.getBoundingClientRect().top - b.getBoundingClientRect().top)
        return { over: all.filter(e => e.getBoundingClientRect().bottom < box.top - 5).map(e => e.dataset.zzId!).slice(-4), under: all.filter(e => e.getBoundingClientRect().top > box.bottom + 5).map(e => e.dataset.zzId!).slice(0, 4) }
    })
    const before = await at(page), done: string[] = []
    await z(page, 'record')
    let made = 0
    for (let i = 0; i < 12; i++) {
        const row = (next() < 0.5 ? rows.over : rows.under)[int(0, 3)], ids: string[] = await z(page, 'ids'), index = ids.indexOf(row), what = int(0, 6), height = int(60, 900)
        if (what <= 2) { await z(page, 'toggle', row, height); done.push(`${row} ${height}`) }
        else if (what === 3) { await z(page, 'touch'); done.push('commit') }
        else if (what === 4 && index >= 0) { await z(page, 'replace', index, { id: row, height, kind: 'late', ms: int(40, 400) }); done.push(`redraw ${row} ${height}`) }
        else if (what === 5) { await z(page, 'append', [{ id: `n${made++}`, height, kind: 'late', ms: int(40, 300) }]); done.push('append') }
        else { await z(page, 'remove', next() < 0.5 ? 0 : ids.length - 1); done.push('remove') }
        await page.waitForTimeout(quick ? int(0, 90) : int(150, 500))
    }
    await settle(page, 1800)
    const frames: any[] = await z(page, 'stopRecord'), id = before.reading.id, first = before.reading.top
    const way = frames.map(f => [f[0], f[3].find((r: any) => r[0] === id)?.[1]]).map(([t, y]) => [t, y === undefined ? null : Math.round(y - first)]).filter((f, i, all) => !i || f[1] !== all[i - 1][1])
    note('storm', { start, quick, seed, before, after: await at(page), moved: await shift(page, before), way: way.slice(0, 40), done, errors: errors.slice(0, 2) })
})
