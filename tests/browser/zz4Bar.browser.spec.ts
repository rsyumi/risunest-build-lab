import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// The scroll bar and the middle button, which Chromium has only with these options.
// Only Chromium: WebKit does not start with them.
test.use({ launchOptions: { ignoreDefaultArgs: ['--hide-scrollbars'], args: ['--enable-blink-features=MiddleClickAutoscroll'] } })
const START: Record<string, (page: any) => Promise<any>> = {
    scrolled: page => up(page, 900),
    reopened: async page => { await up(page, 900); await z(page, 'switchTo', 'b'); await settle(page, 400); await z(page, 'switchTo', 'a') },
    'at the end': async page => { await up(page, 0) },
    'to the end': page => z(page, 'jump', 'bottom'),
    opened: async page => { await z(page, 'switchTo', 'b'); await settle(page, 400); await z(page, 'switchTo', 'a') },
    'new message': async page => { await up(page, 0); await z(page, 'append', [{ id: 'n', height: 160, kind: 'text' }]); await page.waitForTimeout(1000) },
}
const MOVE: Record<string, (page: any) => Promise<any>> = {
    'bar dragged': async page => {
        const thumb = await page.evaluate(() => { const l = window.zz.list, b = l.getBoundingClientRect(), h = b.height * b.height / l.scrollHeight; return { x: b.right - 2, y: b.bottom + l.scrollTop / l.scrollHeight * b.height - Math.max(8, h / 2) } })
        await page.mouse.move(thumb.x, thumb.y); await page.mouse.down()
        for (let i = 1; i <= 10; i++) { await page.mouse.move(thumb.x, thumb.y - i * 3); await page.waitForTimeout(60) }
        await page.waitForTimeout(400); await page.mouse.move(thumb.x, thumb.y - 40); await page.waitForTimeout(100); await page.mouse.up()
    },
    'middle button held': async page => { await page.mouse.move(400, 400); await page.mouse.down({ button: 'middle' }); await page.mouse.move(400, 300, { steps: 5 }); await page.waitForTimeout(1200); await page.mouse.up({ button: 'middle' }) },
    'middle button clicked': async page => { await page.mouse.move(400, 400); await page.mouse.click(400, 400, { button: 'middle' }); await page.mouse.move(400, 300, { steps: 5 }); await page.waitForTimeout(1200); await page.mouse.click(400, 300, { button: 'middle' }) },
}
for (const round of [1, 2]) for (const busy of ['quiet', 'reply', 'heights']) for (const start of Object.keys(START)) for (const move of Object.keys(MOVE)) test(`bar ${round} ${busy} ${start} ${move}`, async ({ page, browserName }) => {
    test.skip(browserName !== 'chromium')
    const errors = await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true })
    await z(page, 'header', 80); await settle(page)
    await page.mouse.move(400, 400); await START[start](page); await settle(page, 1500)
    if (busy === 'reply') await z(page, 'busy', 'reply', '', 80, 12)
    else await z(page, 'busy', busy, 'm59', 80, 30)
    await page.waitForTimeout(500)
    const before = await at(page)
    await z(page, 'record')
    await MOVE[move](page)
    await page.waitForTimeout(700)
    const after = await at(page), moved = await shift(page, before)
    const frames: any[] = await z(page, 'stopRecord')
    await z(page, 'idle')
    note('bar', { round, busy, start, move, before, after, moved, bar: await page.evaluate(() => window.zz.list.offsetWidth - window.zz.list.clientWidth), errors: errors.slice(0, 2),
        path: frames.map(f => [f[0], f[1], f[5] ? `${f[5].id}:${f[5].top}` : null]).filter((f, i, all) => !i || f[1] !== all[i - 1][1]).slice(0, 40) })
})
