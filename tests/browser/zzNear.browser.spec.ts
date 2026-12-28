import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, heightOf, many, note, other, shift, up } from './zzNewLib'
// A reader a little above the end: what counts as the end, and is it the same everywhere?
const N = 60, last = N - 1
const DO: Record<string, (page: any) => Promise<any>> = {
    'grow last': page => z(page, 'toggle', `m${last}`, 300),
    'grow in': page => z(page, 'toggle', `m${last - 1}`, 300),
    'swipe 1100': page => z(page, 'replace', last, { id: 'n', height: 1100, kind: 'text' }),
    'swipe 100': page => z(page, 'replace', last, { id: 'n', height: 100, kind: 'text' }),
    'append 100': page => z(page, 'append', [{ id: 'n', height: 100, kind: 'text' }]),
    'side bar': page => page.setViewportSize({ width: 520, height: 700 }),
    keyboard: page => page.setViewportSize({ width: 800, height: 380 }),
    input: page => z(page, 'composer', 160),
    leave: async page => { await z(page, 'switchTo', 'b'); await settle(page, 300); await z(page, 'switchTo', 'a') },
    live: async page => { await z(page, 'startLive', 'r', 30); await z(page, 'eachGrow', 30, 700, 30, 30) },
    'remove last': page => z(page, 'remove', last),
}
for (const auto of [true, false]) for (const by of auto ? [0, 5, 12, 20, 23, 25, 30] : [0, 12, 23, 30]) for (const what of Object.keys(DO)) test(`near ${auto} ${by} ${what}`, async ({ page }) => {
    await openPage(page, { a: many(N, 'text'), b: other }, 'a', { db: { autoScrollToNewMessage: auto } })
    await up(page, by)
    const before = await at(page)
    await DO[what](page); await settle(page, 1300)
    const after = await at(page), moved = await shift(page, before)
    await z(page, 'touch'); await settle(page, 500)
    note('near', { auto, by, what, before: [before.top, before.end], after: [after.top, after.end], touched: (await at(page)).top, moved })
})
// Few messages: 0 to 3, short and tall.
for (const n of [0, 1, 2, 3]) for (const height of [120, 900]) for (const way of ['opened', 'scrolled']) for (const what of ['append 100', 'append 1100', 'swipe 1100', 'swipe 100', 'remove last', 'side bar', 'grow']) test(`few ${n} ${height} ${way} ${what}`, async ({ page }) => {
    if (!n && !what.startsWith('append')) return
    const errors = await openPage(page, { a: many(n, 'text', 0, () => height), b: other }, 'a', { db: { autoScrollToNewMessage: false } })
    if (way === 'scrolled') await up(page, 0)
    const before = await at(page), size = Number(what.split(' ')[1])
    if (what.startsWith('append')) await z(page, 'append', [{ id: 'n', height: size, kind: 'text' }])
    else if (what.startsWith('swipe')) await z(page, 'replace', n - 1, { id: 'n', height: size, kind: 'text' })
    else if (what === 'remove last') await z(page, 'remove', n - 1)
    else if (what === 'grow') await z(page, 'toggle', `m${n - 1}`, 400)
    else await page.setViewportSize({ width: 520, height: 700 })
    await settle(page, 1300)
    const after = await at(page)
    await z(page, 'append', [{ id: 'p', height: 60, kind: 'text' }]); await settle(page, 500)
    const more = await at(page)
    await z(page, 'toggle', 'p', 300); await settle(page, 1300)
    note('few', { n, height, way, what, before: [before.top, before.end], after: [after.top, after.end], more: [more.top, more.end], grown: await at(page), errors: errors.slice(0, 2) })
})
