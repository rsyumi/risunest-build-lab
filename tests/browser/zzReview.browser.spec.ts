import { test, type Page } from '@playwright/test'
import { brief, log, measure, openPage, rng, rows, settle, touchEnd, z } from './zzLib'

const engine = () => test.info().project.name
const HEIGHT = 700
/** How much of the last message is below the lower edge of the list. */
async function end(page: Page) {
    const m = await measure(page)
    const ids: string[] = await z(page, 'ids')
    const below = await page.evaluate(id => {
        const row = document.querySelector(`[data-zz-id="${id}"]`), box = window.zz.list.getBoundingClientRect()
        return row ? Math.round(row.getBoundingClientRect().bottom - box.bottom) : null
    }, ids.at(-1)!)
    return { below, ...brief(m), height: m.height }
}
const place = (m: any) => m.read && { id: m.read.id, top: Math.round(m.read.top) }
const topOf = (page: Page, id: string) => page.evaluate(id => {
    const row = document.querySelector(`[data-zz-id="${id}"]`), box = window.zz.list.getBoundingClientRect()
    return row ? Math.round(row.getBoundingClientRect().top - box.top) : null
}, id)
const note = (scene: string, value: any) => log({ kind: 'review', engine: engine(), scene, ...value })
const small = { width: 800, height: 380 }, full = { width: 800, height: HEIGHT }

// 1. The reader is at the end, removes the last message, and opens the keyboard.
for (const last of [60, 200, 330]) for (const removed of [true, false]) test(`keyboard ${last} ${removed}`, async ({ page }) => {
    await openPage(page, { a: rows(40, i => i === 39 ? last : 200) }, 'a')
    await touchEnd(page)
    if (removed) { await z(page, 'remove', 39); await settle(page) }
    const before = await end(page)
    await page.setViewportSize(small); await settle(page, 500)
    const open = await end(page)
    await page.setViewportSize(full); await settle(page, 500)
    note('keyboard', { last, removed, before, open, closed: await end(page) })
})
// 2. The reader is at the end, removes the last message, and a message in view gets a picture, or is translated.
for (const removed of [true, false]) for (const grow of [150, 400]) test(`grows at the end ${removed} ${grow}`, async ({ page }) => {
    await openPage(page, { a: rows(40, () => 200) }, 'a')
    await touchEnd(page)
    if (removed) { await z(page, 'remove', 39); await settle(page) }
    const before = await end(page)
    await z(page, 'toggle', removed ? 'm38' : 'm39', 200 + grow); await settle(page, 500)
    note('grows at the end', { removed, grow, before, after: await end(page) })
})
// 3. A window that becomes higher and then lower again, without a scroll.
test('window', async ({ page }) => {
    await openPage(page, { a: rows(40, () => 200) }, 'a')
    await touchEnd(page)
    const out = [await end(page)]
    for (const height of [760, 640, 700, 500]) { await page.setViewportSize({ width: 800, height }); await settle(page, 400); out.push(await end(page)) }
    note('window', { out })
})
// 4. A reply with a picture that comes late, at the end.
for (const auto of [true, false]) for (const first of [true, false]) for (const [height, ms] of [[300, 100], [500, 400], [500, 900], [1100, 400], [1100, 900]]) test(`picture ${auto} ${first} ${height} ${ms}`, async ({ page }) => {
    await openPage(page, { a: rows(40, i => i === 39 ? 500 : 200) }, 'a', { db: { autoScrollToNewMessage: auto } })
    await touchEnd(page)
    const start = await topOf(page, 'm39')
    if (first) { await z(page, 'remove', 39); await page.waitForTimeout(400); await z(page, 'append', [{ id: 'p', height, kind: 'late', ms }]) }
    else await z(page, 'replace', 39, { id: 'p', height, kind: 'late', ms })
    await settle(page, 2200)
    note('picture', { auto, first, height, ms, start, starts: await topOf(page, 'p'), after: await end(page) })
})
// 5. A reader who only reads while a reply is written.
for (const up of [150, 700, 2500]) for (const [tall, kind] of [[200, ''], [900, ''], [200, 'late']] as const) test(`reads ${up} ${tall} ${kind}`, async ({ page }) => {
    await openPage(page, { a: rows(60, i => 80 + (i * 97) % tall).map(row => ({ ...row, kind, ms: 200 })) }, 'a')
    await touchEnd(page); await page.mouse.wheel(0, -up); await settle(page, 600)
    const before = place(await measure(page))
    await z(page, 'startTrace')
    await z(page, 'startLive', 'r', 30); await z(page, 'eachGrow', 30, 1500, 30, 30)
    await settle(page)
    const grown = await topOf(page, before.id), trace = await z(page, 'stopTrace')
    await z(page, 'finishLive', 1500); await settle(page, 1300)
    note('reads', { up, tall, kind, before, grown, trace, stored: await topOf(page, before.id) })
})
// 6. A chat that is opened again at its place.
for (const count of [60, 2000]) for (const delay of [0, 25]) for (const seed of [1, 2, 3, 4, 5, 6]) test(`again ${count} ${delay} ${seed}`, async ({ page }) => {
    const next = rng(seed * 101 + count), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1))
    const kinds = ['', '', 'late', 'slow']
    const errors = await openPage(page, { a: rows(count, () => int(60, 900)).map(row => ({ ...row, kind: kinds[int(0, 3)], ms: int(60, 700) })), b: rows(30, () => 150, 'b') }, 'a', { readDelay: delay })
    await settle(page, 1000)
    if (seed % 2) { await page.mouse.wheel(0, -int(300, 5000)); await settle(page, 1000) }
    else { await z(page, 'jump', 'to', int(10, count - 10)); await settle(page, 1000); await page.mouse.wheel(0, int(-200, 200)); await settle(page, 1000) }
    const out: any[] = []
    for (let round = 0; round < 3; round++) {
        const before = place(await measure(page))
        await z(page, 'switchTo', 'b'); await settle(page, round ? 300 : 30)
        await z(page, 'switchTo', 'a'); await settle(page, 1800)
        out.push([before, await topOf(page, before.id)])
    }
    note('again', { count, delay, seed, out, errors: errors.slice(0, 3) })
})
// 7. The chat is left in the moment after a removal at its end, and right after a turn of the wheel.
test('left', async ({ page }) => {
    const errors = await openPage(page, { a: rows(40, () => 200), b: rows(30, () => 150, 'b') }, 'a')
    await touchEnd(page)
    await z(page, 'remove', 39); await settle(page)
    await z(page, 'switchTo', 'b'); await settle(page); await z(page, 'switchTo', 'a'); await settle(page, 1200)
    const back = await end(page)
    await page.setViewportSize(small); await settle(page, 400)
    const open = await end(page)
    await page.setViewportSize(full); await settle(page, 400)
    await z(page, 'toggle', 'm20', 700)
    await page.mouse.wheel(0, -3000); await page.waitForTimeout(80); await page.mouse.wheel(0, 500); await page.waitForTimeout(60)
    await page.evaluate(() => { window.zz.switchTo('b') }); await page.waitForTimeout(20)
    const tops: number[] = []
    for (let i = 0; i < 12; i++) { await page.waitForTimeout(80); tops.push((await measure(page)).scrollTop) }
    note('left', { back, open, tops, errors: errors.slice(0, 3) })
})
// 8. A long chat: a message is removed far away and near, and far jumps while commits come.
for (const count of [3000, 8000]) test(`long ${count}`, async ({ page }) => {
    test.setTimeout(300_000)
    const errors = await openPage(page, { a: rows(count, i => 80 + (i * 97) % 500) }, 'a', { readDelay: 3 })
    await z(page, 'jump', 'to', Math.floor(count / 2)); await settle(page, 500)
    await page.mouse.wheel(0, -333); await settle(page, 500)
    const out: any[] = []
    for (const at of [3, Math.floor(count / 2) - 40, Math.floor(count / 2) + 60, count - 9]) {
        const before = place(await measure(page))
        const ms = await page.evaluate(at => { const s = performance.now(); window.zz.remove(at); return new Promise<number>(done => setTimeout(() => done(Math.round(performance.now() - s)))) }, at)
        await z(page, 'startTrace'); await settle(page, 500)
        out.push({ at, ms, before, after: await topOf(page, before.id), trace: await z(page, 'stopTrace') })
    }
    const jumps: any[] = []
    for (const index of [20, count - 200, 900, count - 30]) {
        const id = (await z(page, 'ids'))[index]
        const storm = z(page, 'storm', 40, 1500)
        await page.waitForTimeout(100)
        const result = await z(page, 'jump', 'to', index); await storm; await settle(page, 500)
        jumps.push({ index, ...result, top: await topOf(page, id) })
    }
    note('long', { count, out, jumps, errors: errors.slice(0, 3) })
})
// 9. After the wheel rests, the list stands still.
for (const kind of ['', 'late', 'slow']) for (const dir of [-1, 1]) test(`rest ${kind} ${dir}`, async ({ page }) => {
    await openPage(page, { a: rows(300, i => 60 + (i * 131) % 700).map(row => ({ ...row, kind, ms: 90 })) }, 'a')
    await z(page, 'jump', 'to', 150); await settle(page, 600)
    await page.evaluate(() => { const w = window as any; w.tops = []; const start = performance.now(); const f = () => { w.tops.push([Math.round(performance.now() - start), w.zz.list.scrollTop, w.last ?? 0]); requestAnimationFrame(f) }; addEventListener('wheel', () => { w.last = Math.round(performance.now() - start) }, true); f() })
    const out: any[] = []
    for (let turn = 0; turn < 4; turn++) {
        for (let i = 0; i < 8; i++) { await page.mouse.wheel(0, dir * 120); await page.waitForTimeout(30) }
        await page.waitForTimeout(1300)
        const { tops, last } = await page.evaluate(() => { const w = window as any; return { tops: w.tops.splice(0), last: w.last } })
        const later = tops.filter(([at]: number[]) => at > last + 250).map(([at, top]: number[]) => [at - last, top])
        const steps = later.filter((entry: number[], i: number) => i && entry[1] !== later[i - 1][1])
        out.push({ steps: steps.slice(0, 8), n: steps.length, net: later.length ? later.at(-1)![1] - later[0][1] : null })
    }
    note('rest', { name: kind, dir, out })
})
// 10. The page holds the whole chat and the reply is written into its last message, as in the web build.
for (const at of ['end', 'above', 'fresh']) for (const shrinks of [false, true]) test(`whole ${at} ${shrinks}`, async ({ page }) => {
    await page.goto('/zzProbe.html')
    await page.evaluate(([list]) => { window.zz.options({ db: { autoScrollToNewMessage: true } }); window.zz.setupWhole(list, true) }, [rows(40, i => i === 39 ? 60 : 200)] as any)
    await settle(page); await page.mouse.move(400, 300)
    if (at !== 'fresh') await touchEnd(page)
    if (at === 'above') { await page.mouse.wheel(0, -500); await settle(page) }
    const before = place(await measure(page))
    const heights = Array.from({ length: 40 }, (_, i) => 60 + i * 30 - (shrinks && i % 7 === 3 ? 45 : 0))
    await z(page, 'startTrace')
    await z(page, 'writeWhole', heights, 30); await settle(page, 400)
    const trace = await z(page, 'stopTrace')
    note('whole', { at, shrinks, before, after: await topOf(page, before.id), trace, end: await page.evaluate(() => {
        const row = document.querySelector('[data-zz-id="m39"]'), box = window.zz.list.getBoundingClientRect()
        return row ? [Math.round(row.getBoundingClientRect().height), Math.round(row.getBoundingClientRect().bottom - box.bottom), Math.round(window.zz.list.scrollTop)] : null
    }) })
})
// 11. iOS holds a place by itself. The page runs as on an iPhone, which only changes what the list does.
test.describe('as iOS', () => {
    test.use({ userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148' })
    for (const seed of [1, 2, 3, 4]) test(`ios ${seed}`, async ({ page }) => {
        const next = rng(seed * 77), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1))
        const kinds = ['', '', 'late', 'slow']
        await openPage(page, { a: rows(120, () => int(60, 900)).map(row => ({ ...row, kind: kinds[int(0, 3)], ms: int(60, 700) })), b: rows(30, () => 150, 'b') }, 'a')
        await settle(page, 1000)
        await z(page, 'jump', 'to', int(10, 110)); await settle(page, 1300)
        await page.mouse.wheel(0, int(-300, 300)); await settle(page, 1300)
        const out: any[] = []
        for (let round = 0; round < 3; round++) {
            const before = place(await measure(page))
            await z(page, 'switchTo', 'b'); await settle(page, 300); await z(page, 'switchTo', 'a'); await settle(page, 1800)
            out.push([before, await topOf(page, before.id)])
        }
        const before = place(await measure(page))
        await z(page, 'remove', 5); await settle(page, 1200)
        note('ios', { seed, out, removed: [before, await topOf(page, before.id)] })
    })
})
