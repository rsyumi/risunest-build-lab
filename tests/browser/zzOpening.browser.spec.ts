import { test, type Page } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, heightOf, many, note, other, shift, up } from './zzNewLib'
// The rows of the opened chat are drawn one after another, and the tall last one gets its picture later still.
const N = 60, last = N - 1
const bottomOf = (page: Page, id: string) => page.evaluate(id => {
    const row = [...document.querySelectorAll<HTMLElement>(`[data-zz-id="${id}"]`)].find(e => e.getClientRects().length)
    return row ? Math.round(row.getBoundingClientRect().bottom - window.zz.list.getBoundingClientRect().bottom) : null
}, id)
const ACT: Record<string, (page: Page, kind: string) => Promise<any>> = {
    nothing: async () => {},
    swiped: (page, kind) => z(page, 'replace', last, { id: 'n', height: 1100, kind, ms: 100 }),
    message: (page, kind) => z(page, 'append', [{ id: 'n', height: 400, kind, ms: 100 }]),
    live: async page => { await z(page, 'startLive', 'r', 30); await z(page, 'eachGrow', 30, 900, 30, 30) },
}
type Case = { way: string; draw: string; late: number; by: number; act: string; wait: number; auto: boolean }
const cases: Case[] = []
for (const way of ['chat', 'screen']) for (const draw of ['last first', 'last last', 'together']) for (const late of [0, 100]) {
    for (const by of [0, 20, 900, 1900]) cases.push({ way, draw, late, by, act: 'nothing', wait: 0, auto: true })
    for (const by of [0, 900, 1900]) for (const act of ['swiped', 'message']) for (const wait of way === 'chat' ? [40, 120, 300] : [120])
        for (const auto of act === 'message' ? [true, false] : [false]) cases.push({ way, draw, late, by, act, wait, auto })
}
for (const { way, draw, late, by, act, wait, auto } of cases) test(`opening ${way}, ${draw}, ${late}, ${by} ${act} ${wait} ${auto}`, async ({ page }) => {
    const kind = late ? 'late' : 'text'
    const errors = await openPage(page, { a: many(N, kind, late, i => i === last ? 1570 : heightOf(i)), b: other }, 'a', { screen: true, draw, db: { autoScrollToNewMessage: auto } })
    await up(page, by)
    const before = await at(page), ends = [await bottomOf(page, `m${last}`), await bottomOf(page, `m${last - 1}`)]
    if (way === 'screen') await z(page, 'closeScreen'); else await z(page, 'switchTo', 'b')
    await settle(page, 300)
    await z(page, 'setSlow', true)
    if (act === 'nothing') { await z(page, 'record') }
    if (way === 'screen') await z(page, 'openScreen'); else await z(page, 'switchTo', 'a')
    await page.waitForTimeout(wait)
    await ACT[act](page, kind)
    await settle(page, 1500)
    const after = await at(page), moved = await shift(page, before)
    const frames: any[] = act === 'nothing' ? await z(page, 'stopRecord') : []
    let finished: any = null
    if (act === 'live') { await z(page, 'finishLive', 900, kind, 100, 200); await settle(page, 1300); finished = { ...await at(page), moved: await shift(page, before) } }
    note('opening', { way, draw, late, by, act, wait, auto, before, after, moved, finished, ends, now: [await bottomOf(page, `m${last}`), await bottomOf(page, `m${last - 1}`)],
        unread: await page.evaluate(() => window.zz.host.unread), path: frames.map(f => f[1]).filter((top, i, all) => !i || top !== all[i - 1]).slice(0, 12), errors: errors.slice(0, 2) })
})
