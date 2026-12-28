import { test, type Page } from '@playwright/test'
import { log, measure, openPage, rows, settle, touchEnd, z } from './zzLib'

// The reader is at the end of the chat. What moves the end, and what comes then.
const small = { width: 800, height: 380 }, full = { width: 800, height: 700 }
const note = (scene: string, value: any) => log({ kind: 'end', engine: test.info().project.name, scene, ...value })
const topOf = (page: Page, id: string) => page.evaluate(id => {
    const row = document.querySelector(`[data-zz-id="${id}"]`), box = window.zz.list.getBoundingClientRect()
    return row ? Math.round(row.getBoundingClientRect().top - box.top) : null
}, id)
const at = async (page: Page) => Math.round((await measure(page)).scrollTop)
const change: Record<string, (page: Page) => Promise<any>> = {
    keyboard: page => page.setViewportSize(small),
    input: page => z(page, 'composer', 160),
    grows: page => z(page, 'toggle', 'm37', 700),
}
async function start(page: Page, last: number, db: any = {}) {
    await openPage(page, { a: rows(40, i => i === 39 ? last : 200) }, 'a', { db })
    await touchEnd(page)
}
for (const removed of [false, true]) for (const what of Object.keys(change)) test(`commit ${removed} ${what}`, async ({ page }) => {
    await start(page, 200)
    if (removed) { await z(page, 'remove', 39); await settle(page) }
    await change[what](page); await settle(page, 400)
    const changed = await at(page)
    await z(page, 'touch'); await settle(page, 500)
    const touched = await at(page)
    await z(page, 'remove', 5); await settle(page, 500)
    note('commit', { removed, what, tops: [changed, touched, await at(page)] })
})
for (const auto of [false, true]) for (const last of [200, 500, 1500]) for (const what of ['nothing', ...Object.keys(change)]) for (const kind of ['', 'late']) test(`reroll ${auto} ${last} ${what} ${kind}`, async ({ page }) => {
    await start(page, last, { autoScrollToNewMessage: auto })
    await z(page, 'remove', 39); await settle(page)
    if (what !== 'nothing') { await change[what](page); await settle(page, 400) }
    const before = await at(page)
    await z(page, 'append', [{ id: 'p', height: 1100, kind, ms: 500 }]); await settle(page, 1600)
    note('reroll', { auto, last, what, late: kind, before, starts: await topOf(page, 'p'), top: await at(page) })
})
for (const height of [100, 500, 800]) for (const kind of ['', 'late']) for (const what of Object.keys(change)) test(`after ${height} ${kind} ${what}`, async ({ page }) => {
    await start(page, 500, { autoScrollToNewMessage: false })
    await z(page, 'remove', 39); await settle(page)
    await z(page, 'append', [{ id: 'p', height, kind, ms: 300 }]); await settle(page, 1300)
    const before = await at(page), starts = await topOf(page, 'p')
    await change[what](page); await settle(page, 400)
    const changed = await at(page)
    await z(page, 'touch'); await settle(page, 500)
    note('after', { height, late: kind, what, before, starts, changed, touched: await at(page) })
})
for (const what of Object.keys(change)) test(`jumped ${what}`, async ({ page }) => {
    await openPage(page, { a: rows(40, () => 200) }, 'a')
    await page.mouse.wheel(0, -900); await settle(page)
    await z(page, 'jump', 'latest'); await settle(page, 500)
    const before = await at(page)
    await change[what](page); await settle(page, 400)
    const changed = await at(page)
    await z(page, 'touch'); await settle(page, 500)
    note('jumped', { what, tops: [before, changed, await at(page)] })
})
test('live', async ({ page }) => {
    await start(page, 500)
    await z(page, 'remove', 39); await settle(page)
    await z(page, 'startLive', 'r', 30); await z(page, 'eachGrow', 30, 300, 30, 30); await settle(page)
    const one = await at(page)
    await page.setViewportSize(small); await settle(page, 400)
    const two = await at(page)
    await z(page, 'eachGrow', 330, 900, 30, 30); await settle(page)
    const three = await at(page)
    await z(page, 'finishLive', 1100, 'late', 400); await settle(page, 1300)
    const four = await at(page)
    await page.setViewportSize(full); await settle(page, 400)
    note('live', { tops: [one, two, three, four, await at(page)] })
})
