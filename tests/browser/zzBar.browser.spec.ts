import { test } from '@playwright/test'
import { z } from './zzLib'
import { begin, judge, motion, note, seeds, since } from './zzScrollLib'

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
