import { test, type Page } from '@playwright/test'
import { log, measure, openPage, rng, rows, settle, z } from './zzLib'

// Scrolling while rows get their height late: does the text go where the hand moves it, and does it rest after?
type Frame = [number, number, number, [string, number, number][]]
function motion(frames: Frame[]) {
    const out: [number, number][] = []
    let lost = 0
    for (let i = 1; i < frames.length; i++) {
        const last = new Map(frames[i - 1][3].map(r => [r[0], r]))
        const deltas = frames[i][3].filter(r => last.has(r[0])).map(r => r[1] - last.get(r[0])![1]).sort((a, b) => a - b)
        if (!deltas.length) { lost++; continue }
        // The row nearest to the upper edge, as the reader has it.
        const read = frames[i - 1][3].reduce((best, r) => Math.abs(r[1]) < Math.abs(best[1]) ? r : best)
        const now = frames[i][3].find(r => r[0] === read[0])
        const move = now ? now[1] - read[1] : deltas[Math.floor(deltas.length / 2)]
        if (Math.abs(move) >= 1) out.push([frames[i][0], Math.round(move)])
    }
    return { moves: out, lost }
}
function judge(frames: Frame[], dir: number, lastInput: number) {
    const { moves, lost } = motion(frames)
    const sum = (list: [number, number][]) => Math.round(list.reduce((s, m) => s + m[1], 0))
    const against = moves.filter(m => Math.sign(m[1]) === -dir)
    const rest = moves.filter(m => m[0] > lastInput + 600)
    return { net: sum(moves), against: sum(against), worst: Math.max(0, ...against.map(m => Math.abs(m[1]))), most: Math.max(0, ...moves.map(m => Math.abs(m[1]))), rest: rest.slice(0, 6), lost, holes: frames.filter(f => f[2]).length, n: frames.length }
}
const seeds = [1, 2, 3, 4, 5, 6, 7, 8]
async function begin(page: Page, seed: number, start: string) {
    const next = rng(seed * 977), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1))
    const kinds = ['', 'late', 'slow', 'late']
    await openPage(page, { a: rows(200, () => int(60, 900)).map(row => ({ ...row, kind: kinds[int(0, 3)], ms: int(60, 500) })), b: rows(30, () => 150, 'b') }, 'a')
    await z(page, 'jump', 'to', int(60, 140)); await settle(page, 900)
    await page.mouse.wheel(0, -int(20, 300)); await settle(page, 900)
    if (start === 'reopened') { await z(page, 'switchTo', 'b'); await settle(page, 200); await z(page, 'switchTo', 'a'); await page.waitForTimeout(150) }
    if (start === 'commit') { await z(page, 'remove', 5); await page.waitForTimeout(60) }
    return int
}
const note = (scene: string, value: any) => log({ kind: 'mine', engine: test.info().project.name, scene, ...value })
const since = (page: Page) => page.evaluate(() => performance.now())
for (const start of ['still', 'reopened', 'commit']) for (const seed of seeds) for (const dir of [1, -1]) for (const [steps, step, every] of [[14, 120, 40], [5, 400, 200]] as const) test(`wheel ${start} ${seed} ${dir} ${step}`, async ({ page }) => {
    await begin(page, seed, start)
    await z(page, 'record'); const t0 = await since(page)
    for (let i = 0; i < steps; i++) { await page.mouse.wheel(0, -dir * step); await page.waitForTimeout(every) }
    const end = await since(page) - t0
    await page.waitForTimeout(2200)
    note('wheel', { start, seed, dir, step, asked: dir * steps * step, ...judge(await z(page, 'stopRecord'), dir, end) })
})
// Commits come while the wheel turns.
for (const seed of seeds) for (const dir of [1, -1]) test(`wheel commits ${seed} ${dir}`, async ({ page }) => {
    await begin(page, seed, 'still')
    await z(page, 'record'); const t0 = await since(page)
    const storm = z(page, 'storm', 70, 900)
    for (let i = 0; i < 14; i++) { await page.mouse.wheel(0, -dir * 120); await page.waitForTimeout(40) }
    const end = await since(page) - t0
    await storm; await page.waitForTimeout(1800)
    note('wheel commits', { start: 'commits', seed, dir, step: 120, asked: dir * 14 * 120, ...judge(await z(page, 'stopRecord'), dir, end) })
})
test.describe('touch', () => {
    test.skip(({ browserName }) => browserName !== 'chromium')
    test.use({ hasTouch: true })
    for (const start of ['still', 'reopened', 'commit']) for (const seed of seeds) for (const dir of [1, -1]) for (const fling of [false, true]) test(`touch ${start} ${seed} ${dir} ${fling}`, async ({ page }) => {
        const cdp = await page.context().newCDPSession(page)
        await begin(page, seed, start)
        await z(page, 'record'); const t0 = await since(page)
        let y = dir > 0 ? 80 : 620
        const send = (type: string) => cdp.send('Input.dispatchTouchEvent', { type: type as any, touchPoints: type === 'touchEnd' ? [] : [{ x: 400, y }] })
        await send('touchStart')
        for (let i = 0; i < 26; i++) { y += dir * 20; await send('touchMove'); await page.waitForTimeout(16) }
        if (!fling) { for (let i = 0; i < 6; i++) { await page.waitForTimeout(40); await send('touchMove') } }
        await send('touchEnd')
        const end = await since(page) - t0
        await page.waitForTimeout(fling ? 3500 : 1800)
        note('touch', { start, seed, dir, fling, asked: dir * 520, ...judge(await z(page, 'stopRecord'), dir, end + (fling ? 2000 : 0)) })
    })
})
test.describe('scroll bar', () => {
    test.skip(({ browserName }) => browserName !== 'chromium')
    test.use({ launchOptions: { ignoreDefaultArgs: ['--hide-scrollbars'] } })
    for (const start of ['still', 'reopened', 'commit']) for (const seed of seeds) for (const dir of [1, -1]) test(`bar ${start} ${seed} ${dir}`, async ({ page }) => {
        await begin(page, seed, start)
        const box = await page.evaluate(() => { const l = window.zz.list; return { bar: l.offsetWidth - l.clientWidth, h: l.clientHeight, all: l.scrollHeight, top: l.scrollTop } })
        const thumb = (box.all + box.top - box.h / 2) / box.all * box.h
        await page.mouse.move(800 - box.bar / 2, thumb); await z(page, 'record'); const t0 = await since(page)
        await page.mouse.down()
        for (let i = 1; i <= 12; i++) { await page.mouse.move(800 - box.bar / 2, thumb - dir * i * 4); await page.waitForTimeout(50) }
        const held = await since(page) - t0
        await page.waitForTimeout(1200)
        await page.mouse.up()
        const end = await since(page) - t0
        await page.waitForTimeout(1500)
        const frames: any = await z(page, 'stopRecord')
        const judged = judge(frames, dir, end - 600)
        const hold = motion(frames.filter((f: any) => f[0] > held + 150 && f[0] < end)).moves
        note('bar', { start, seed, dir, bar: box.bar, asked: Math.round(dir * 48 / box.h * box.all), ...judged, hold: hold.slice(0, 8) })
    })
})
// The phone is turned: every row gets another height.
for (const up of [0, 20, 700, 3000]) for (const prior of ['', 'commit', 'reopened']) test(`turned ${up} ${prior}`, async ({ page }) => {
    await page.setViewportSize({ width: 400, height: 800 })
    await openPage(page, { a: rows(60, i => 80 + (i * 97) % 400).map(row => ({ ...row, kind: 'flow' })), b: rows(30, () => 150, 'b') }, 'a')
    await page.mouse.wheel(0, -900); await settle(page); await page.mouse.wheel(0, 3000); await settle(page)
    if (up) { await page.mouse.wheel(0, -up); await settle(page, 600) }
    if (prior === 'commit') { await z(page, 'touch'); await settle(page, 500) }
    if (prior === 'reopened') { await z(page, 'switchTo', 'b'); await settle(page, 300); await z(page, 'switchTo', 'a'); await settle(page, 900) }
    const short = async () => { const m = await measure(page); return [Math.round(m.scrollTop), m.read && [m.read.id, Math.round(m.read.top)], [m.visible.at(-1)?.id, Math.round((m.visible.at(-1)?.top ?? 0) + (m.visible.at(-1)?.h ?? 0))]] }
    const before = await short()
    await page.setViewportSize({ width: 800, height: 400 }); await settle(page, 700)
    const turned = await short()
    await z(page, 'touch'); await settle(page, 500)
    const touched = await short()
    await page.setViewportSize({ width: 400, height: 800 }); await settle(page, 700)
    note('turned', { up, prior, before, turned, touched, back: await short() })
})
