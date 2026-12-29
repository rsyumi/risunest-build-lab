import { test, type Page } from '@playwright/test'
import { log, measure, openPage, rows, settle, touchEnd, z } from './zzLib'

// The reader is at the end after the chat was opened again or a reply came, and has not scrolled since.
const full = { width: 800, height: 700 }
const note = (value: any) => log({ kind: 'mine', engine: test.info().project.name, scene: 'after', ...value })
const N = 60, last = N - 1
async function state(page: Page) {
    const m = await measure(page), id = (await z(page, 'ids')).at(-1)
    const below = await page.evaluate(id => {
        const row = document.querySelector(`[data-zz-id="${id}"]`), box = window.zz.list.getBoundingClientRect()
        return row ? Math.round(row.getBoundingClientRect().bottom - box.bottom) : null
    }, id)
    return { top: Math.round(m.scrollTop), below, last: id, read: m.read && [m.read.id, Math.round(m.read.top)] }
}
const PRIOR: Record<string, (page: Page) => Promise<any>> = {
    scrolled: async () => {},
    reopened: async page => { await z(page, 'switchTo', 'b'); await settle(page, 300); await z(page, 'switchTo', 'a') },
    replied: async page => { await z(page, 'append', [{ id: 'u', height: 60, role: 'user', kind: 'text' }]); await settle(page, 400); await z(page, 'append', [{ id: 'n', height: 150, kind: 'text' }]) },
    rerolled: async page => { await z(page, 'remove', last); await settle(page, 400); await z(page, 'append', [{ id: 'n', height: 150, kind: 'text' }]) },
    swiped: page => z(page, 'replace', last, { id: 'n', height: 150, kind: 'text' }),
}
const EVENTS: Record<string, (page: Page, at: any) => Promise<any>> = {
    'side bar': async page => { await page.setViewportSize({ width: 520, height: 700 }) },
    'side bar slides': async page => { for (let w = 780; w >= 520; w -= 20) { await page.setViewportSize({ width: w, height: 700 }); await page.waitForTimeout(16) } },
    'grow last': (page, at) => z(page, 'toggle', at.last, 300),
    'grow in': (page, at) => z(page, 'toggle', `m${last - 2}`, 300),
    keyboard: page => page.setViewportSize({ width: 800, height: 380 }),
    input: page => z(page, 'composer', 160),
}
for (const up of [0]) for (const wait of [700, 1200, 1700, 2500]) for (const turn of [1, 2, 3]) for (const prior of ['rerolled', 'swiped']) for (const event of ['grow last', 'grow in']) test(`after ${prior} ${up} ${event} ${wait} ${turn}`, async ({ page }) => {
    await page.setViewportSize(full)
    await openPage(page, { a: rows(N, i => 80 + (i * 97) % 400).map(row => ({ ...row, kind: 'text' })), b: rows(30, () => 150, 'b') }, 'a')
    await touchEnd(page)
    if (up) { await page.mouse.wheel(0, -up); await settle(page, 450) }
    await PRIOR[prior](page); await settle(page, wait)
    const before = await state(page)
    await EVENTS[event](page, before); await settle(page, 900)
    const after = await state(page)
    if (event !== 'input' && !event.startsWith('grow')) { await page.setViewportSize(full); await settle(page, 700) }
    const back = await state(page)
    await z(page, 'touch'); await settle(page, 450)
    note({ wait, turn, up, prior, event, before, after, back, touched: await state(page) })
})
