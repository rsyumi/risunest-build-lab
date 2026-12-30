import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// The chat is opened at its place while parts of it are stored again and again.
for (const round of [1]) for (const way of ['screen', 'chat']) for (const every of [0, 30, 100, 300, 2000]) for (const readDelay of [0, 40, 150]) for (const kind of ['text', 'slow', 'late']) test(`return ${round} ${way} ${every} ${readDelay} ${kind}`, async ({ page }) => {
    const errors = await openPage(page, { a: many(60, kind, 250), b: other }, 'a', { screen: true, readDelay })
    await settle(page, 500); await up(page, 900); await settle(page, 700)
    const before = await at(page)
    if (way === 'screen') { await z(page, 'closeScreen'); await page.waitForTimeout(400) } else { await z(page, 'switchTo', 'b'); await settle(page, 500) }
    await page.evaluate(([way, every]) => {
        const zz = window.zz
        if (way === 'screen') zz.openScreen(); else zz.switchTo('a')
        zz.record()
        if (every) zz.busy('commits', '', every)
    }, [way, every] as any)
    const seen: any[] = []
    for (let i = 0; i < 24; i++) { await page.waitForTimeout(250); seen.push(await shift(page, before)) }
    const during = await at(page)
    const frames: any[] = await z(page, 'stopRecord')
    await z(page, 'idle'); await settle(page, 1200)
    note('return', { round, way, every, readDelay, rows: kind, before, seen, during, after: await at(page), moved: await shift(page, before), errors: errors.slice(0, 2),
        path: frames.map(f => [f[0], f[1], f[2], f[5] ? `${f[5].id}:${f[5].top}` : null]).filter((f, i, all) => !i || f.slice(1).join() !== all[i - 1].slice(1).join()).slice(0, 24) })
})
