import { test, type Page } from '@playwright/test'
import { log, measure, openPage, rows, settle, touchEnd, z } from './zzLib'

// What a new last message shows after the chat was opened, opened again or scrolled, and what follows it soon after.
const N = 60, last = N - 1
async function state(page: Page) {
    const m = await measure(page), id = (await z(page, 'ids')).at(-1)
    const at = await page.evaluate(id => {
        const row = document.querySelector(`[data-zz-id="${id}"]`), box = window.zz.list.getBoundingClientRect()
        const r = row?.getBoundingClientRect()
        return r ? [Math.round(r.top - box.top), Math.round(r.bottom - box.bottom)] : null
    }, id)
    return { top: Math.round(m.scrollTop), last: id, at, read: m.read && [m.read.id, Math.round(m.read.top)] }
}
const reopen = async (page: Page) => { await z(page, 'switchTo', 'b'); await settle(page, 300); await z(page, 'switchTo', 'a'); await settle(page, 1200) }
const PRIOR: Record<string, (page: Page) => Promise<any>> = {
    opened: async () => {},
    scrolled: touchEnd,
    'opened again': async page => { await touchEnd(page); await reopen(page) },
    'opened, opened again': reopen,
}
const EVENTS: Record<string, (page: Page) => Promise<any>> = {
    'swipe 1100': page => z(page, 'replace', last, { id: 'n', height: 1100 }),
    'swipe 100': page => z(page, 'replace', last, { id: 'n', height: 100 }),
    'swipe late': page => z(page, 'replace', last, { id: 'n', height: 700, kind: 'late', ms: 300 }),
    'swipe later': page => z(page, 'replace', last, { id: 'n', height: 700, kind: 'late', ms: 800 }),
    'swipe slow': page => z(page, 'replace', last, { id: 'n', height: 700, kind: 'slow', ms: 1500 }),
    'reroll 1100': async page => { await z(page, 'remove', last); await page.waitForTimeout(350); await z(page, 'append', [{ id: 'n', height: 1100 }]) },
    'reroll late': async page => { await z(page, 'remove', last); await page.waitForTimeout(350); await z(page, 'append', [{ id: 'n', height: 700, kind: 'late', ms: 300 }]) },
    'append 1100': page => z(page, 'append', [{ id: 'n', height: 1100 }]),
    'swipe, side bar at once': async page => { await z(page, 'replace', last, { id: 'n', height: 100 }); await page.waitForTimeout(150); await page.setViewportSize({ width: 520, height: 700 }) },
}
for (const auto of [true, false]) for (const prior of Object.keys(PRIOR)) for (const event of Object.keys(EVENTS)) test(`swipe ${auto} ${prior} ${event}`, async ({ page }) => {
    await openPage(page, { a: rows(N, i => 80 + (i * 97) % 400).map(row => ({ ...row, kind: 'text' })), b: rows(30, () => 150, 'b') }, 'a', { db: { autoScrollToNewMessage: auto } })
    await PRIOR[prior](page)
    const before = await state(page)
    await EVENTS[event](page); await settle(page, 2000)
    const after = await state(page)
    await z(page, 'touch'); await settle(page, 450)
    log({ kind: 'mine', engine: test.info().project.name, scene: 'swipe', auto, prior, event, before, after, touched: await state(page) })
})
// A message comes while the rows of the chat that was just opened still get their heights.
for (const auto of [true, false]) for (const wait of [20, 80, 200]) for (const event of ['append 100', 'append 1100', 'swipe 100', 'swipe 1100', 'remove last']) test(`opening ${auto} ${wait} ${event}`, async ({ page }) => {
    const kinds = ['', 'late', 'slow']
    await openPage(page, { a: rows(N, i => 80 + (i * 97) % 400).map((row, i) => ({ ...row, kind: kinds[i % 3], ms: 60 + (i * 41) % 400 })), b: rows(30, () => 150, 'b') }, 'b', { db: { autoScrollToNewMessage: auto } })
    await z(page, 'switchTo', 'a'); await page.waitForTimeout(wait)
    const before = await state(page), height = Number(event.split(' ')[1])
    if (event === 'remove last') await z(page, 'remove', last)
    else if (event.startsWith('append')) await z(page, 'append', [{ id: 'n', height }])
    else await z(page, 'replace', last, { id: 'n', height })
    await settle(page, 2500)
    const after = await state(page)
    await z(page, 'touch'); await settle(page, 450)
    log({ kind: 'mine', engine: test.info().project.name, scene: 'swipe', auto, prior: `opening ${wait}`, event, before, after, touched: await state(page) })
})
