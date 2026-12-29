import { test } from '@playwright/test'
import { openPage, rng, rows, settle, z } from './zzLib'
import { at, many, note, shift } from './zzNewLib'
import { motion } from './zzScrollLib'
// A chat is opened again and a finger moves it soon after. What was read before, where is it when the finger comes, and when it goes?
test.describe('finger', () => {
    test.use({ hasTouch: true })
    test.skip(({ browserName }) => browserName !== 'chromium')
    for (const mix of ['pictures', 'heavy']) for (const wait of [150, 600, 1500]) for (const dir of [1, -1]) for (let seed = 1; seed <= 16; seed++) test(`finger ${mix} ${wait} ${dir} ${seed}`, async ({ page }) => {
        const next = rng(seed * 6151), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1)), cdp = await page.context().newCDPSession(page)
        const list = mix === 'heavy'
            ? rows(120, () => int(60, 900)).map(row => ({ ...row, kind: ['', 'late', 'slow', 'late'][int(0, 3)], ms: int(60, 500) }))
            : many(120, 'text').map((row: any) => int(0, 4) ? row : { ...row, height: int(250, 700), kind: 'late', ms: int(60, 400) })
        await openPage(page, { a: list, b: rows(30, () => 150, 'b') }, 'a', { screen: true })
        await z(page, 'jump', 'to', int(40, 90)); await settle(page, 900)
        await page.mouse.move(400, 400); await page.mouse.wheel(0, -int(20, 300)); await settle(page, 900)
        const before = await at(page)
        await z(page, 'switchTo', 'b'); await settle(page, 300)
        await page.evaluate(() => { window.zz.switchTo('a'); window.zz.record() })
        await page.waitForTimeout(wait)
        const down = await at(page), drift = await shift(page, before), start = await page.evaluate(() => performance.now())
        let y = 350 - dir * 260
        const send = (type: string) => cdp.send('Input.dispatchTouchEvent', { type: type as any, touchPoints: type === 'touchEnd' ? [] : [{ x: 400, y }] })
        await send('touchStart')
        for (let i = 0; i < 26; i++) { y += dir * 20; await send('touchMove'); await page.waitForTimeout(16) }
        for (let i = 0; i < 6; i++) { await page.waitForTimeout(40); await send('touchMove') }
        await send('touchEnd'); await settle(page, 1500)
        const frames: any[] = await z(page, 'stopRecord'), { moves } = motion(frames), id = before.reading.id
        const way = frames.map(f => [f[0], f[3].find((r: any) => r[0] === id)?.[1]]).filter(f => f[1] !== undefined).map(f => [f[0], Math.round(f[1] - before.reading.top)]).filter((f, i, all) => !i || f[1] !== all[i - 1][1])
        note('finger', { mix, wait, dir, seed, before, down, drift, moved: await shift(page, before), sinceDown: await shift(page, down), jumps: moves.filter(m => Math.abs(m[1]) > 45), way: way.slice(0, 50), start, first: frames[0]?.[0] })
    })
})
