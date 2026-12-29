import { test } from '@playwright/test'
import { log, measure, openPage, rows, settle, touchEnd, z } from './zzLib'
// One key in the middle of a chat at rest. "seen": the person has been through the whole chat before, so that all heights are known.
for (const [count, seen] of [[20, true], [60, true], [60, false]] as const) for (const key of ['PageUp', 'PageDown', 'Shift+Space', 'Space', 'Home', 'End', 'ArrowUp']) for (const turn of [1, 2, 3]) test(`keysrest ${count} ${seen} ${key} ${turn}`, async ({ page, browserName }) => {
    const errors = await openPage(page, { a: rows(count, i => 80 + (i * 97 + turn * 31) % 400).map(row => ({ ...row, kind: 'text' })), b: rows(30, () => 150, 'b') }, 'a')
    await touchEnd(page)
    if (seen) for (const by of [-400, 400]) for (let i = 0; i < 60; i++) { await page.mouse.wheel(0, by); await page.waitForTimeout(40) }
    await settle(page, 600)
    for (let i = 0; i < 6; i++) { await page.mouse.wheel(0, -400); await page.waitForTimeout(60) }
    await page.mouse.click(400, 300); await settle(page, 2500)
    const m = await measure(page), pending = (await z(page, 'pending')).length
    const box = await page.evaluate(() => [window.zz.list.clientHeight, window.zz.list.scrollHeight, window.zz.list.querySelectorAll('[data-chat-gap]').length])
    await page.evaluate(() => { (window as any).__log = [] })
    await z(page, 'record'); await page.keyboard.press(key); await page.waitForTimeout(1500)
    const frames: any[] = await z(page, 'stopRecord')
    const path = frames.map(f => [f[0], f[1]]).filter((f, i, all) => !i || f[1] !== all[i - 1][1])
    log({ scene: 'keysrest', engine: browserName, count, seen, key, turn, pending, box, from: Math.round(m.scrollTop), moved: Math.round((await measure(page)).scrollTop - m.scrollTop), path: path.slice(0, 40), errors: errors.slice(0, 2),
        traced: await page.evaluate(() => ((window as any).__log ?? []).slice(0, 60)) })
})
