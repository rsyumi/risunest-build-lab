import { test } from '@playwright/test'
import { measure, openPage, rows, settle, z } from './zzLib'
import { begin, judge, motion, note, seeds, since } from './zzScrollLib'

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
        const frames: any[] = await z(page, 'stopRecord')
        note('touch', { start, seed, dir, fling, asked: dir * 520, end, way: motion(frames).moves, tops: frames.map(f => [f[0], f[1]]).filter((f, i, all) => !i || f[1] !== all[i - 1][1]).slice(0, 120), ...judge(frames, dir, end + (fling ? 2000 : 0)) })
    })
})
// The phone is turned: every row gets another height.
for (const up of [0, 20, 700, 3000]) for (const prior of ['', 'commit', 'reopened']) test(`turned ${up} ${prior}`, async ({ page }) => {
    await page.setViewportSize({ width: 400, height: 800 })
    await openPage(page, { a: rows(60, i => 80 + (i * 97) % 400).map(row => ({ ...row, kind: 'flow' })), b: rows(30, () => 150, 'b') }, 'a')
    await page.mouse.move(200, 300)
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
