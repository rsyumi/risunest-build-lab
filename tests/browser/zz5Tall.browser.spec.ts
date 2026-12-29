import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// A reply became longer than the screen and its end was followed. Then something without a sign shows a message above it.
for (const start of ['to the end', 'at the end', 'opened']) for (const page_ of ['seen', 'hidden']) for (const still of [true, false]) for (const wait of [300, 1500]) for (const back of [1, 2]) test(`tall ${start} ${page_} ${still} ${wait} ${back}`, async ({ page }) => {
    await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, paged: true, db: { autoScrollToNewMessage: true } })
    await z(page, 'header', 80); await page.mouse.move(400, 400)
    if (start === 'to the end') await z(page, 'jump', 'bottom'); else if (start === 'at the end') await up(page, 0)
    await settle(page, 1500)
    if (page_ === 'hidden') await z(page, 'hide')
    await z(page, 'busy', 'reply', 'm59', 40, 30); await page.waitForTimeout(2500)
    if (still) await z(page, 'idle')
    if (page_ === 'hidden') await z(page, 'show')
    await page.waitForTimeout(wait)
    const before = await at(page), state = await page.evaluate((back: number) => {
        const box = window.zz.list.getBoundingClientRect(), rows = ([...window.zz.list.querySelectorAll('[data-zz-id]')] as HTMLElement[]).filter(e => e.getClientRects().length).sort((a, b) => b.getBoundingClientRect().top - a.getBoundingClientRect().top)
        const over = rows.filter(e => e.getBoundingClientRect().bottom < box.top + 2)
        return { rows: rows.length, target: over[back - 1]?.dataset.zzId, pending: window.zz.list.querySelectorAll('[data-chat-height-pending]').length }
    }, back)
    if (state.target) await z(page, 'reveal', state.target)
    const pendingAfter = await page.evaluate(() => { const box = window.zz.list.getBoundingClientRect(); return [...window.zz.list.querySelectorAll('[data-chat-height-pending]')].filter(e => { const r = e.getBoundingClientRect(); return r.bottom > box.top && r.top < box.bottom }).length })
    await page.waitForTimeout(700)
    note('tall', { start, page: page_, still, wait, back, state, pendingAfter, before, after: await at(page), moved: await shift(page, before) })
})
