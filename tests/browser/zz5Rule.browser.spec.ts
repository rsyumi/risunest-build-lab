import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
test.use({ launchOptions: async ({ browserName }, use) => use(browserName === 'chromium' ? { ignoreDefaultArgs: ['--hide-scrollbars'], args: ['--enable-blink-features=MiddleClickAutoscroll'] } : {}) })
const START: Record<string, (page: any) => Promise<any>> = {
    scrolled: page => up(page, 900),
    reopened: async page => { await up(page, 900); await z(page, 'switchTo', 'b'); await settle(page, 400); await z(page, 'switchTo', 'a') },
    jumped: page => z(page, 'jump', 'to', 40),
    'to the end': page => z(page, 'jump', 'bottom'),
    'new message': async page => { await up(page, 0); await z(page, 'append', [{ id: 'n', height: 160, kind: 'text' }]); await page.waitForTimeout(1000) },
}
/** A message above the screen or below it. */
const near = (page: any, over: boolean, n = 0) => page.evaluate(([over, n]: any) => {
    const box = window.zz.list.getBoundingClientRect(), rows = ([...window.zz.list.querySelectorAll('[data-zz-id]')] as HTMLElement[]).filter(e => e.getClientRects().length).sort((a, b) => a.getBoundingClientRect().top - b.getBoundingClientRect().top)
    const seen = rows.filter(e => e.getBoundingClientRect().bottom > box.top && e.getBoundingClientRect().top < box.bottom)
    return (over ? rows[rows.indexOf(seen[0]) - 1 - n] : rows[rows.indexOf(seen.at(-1)!) + 1 + n] ?? seen.at(-1))?.dataset.zzId
}, [over, n])
const MOVE: Record<string, (page: any, id: string) => Promise<any>> = {
    nothing: async () => {},
    found: (page, id) => z(page, 'reveal', id),
    'found, smooth': (page, id) => z(page, 'reveal', id, 'smooth'),
    'middle button': async page => { await page.mouse.move(400, 400); await page.mouse.down({ button: 'middle' }); await page.mouse.move(400, 300, { steps: 5 }); await page.waitForTimeout(1000); await page.mouse.up({ button: 'middle' }) },
    selected: async page => { await page.mouse.move(300, 300); await page.mouse.down(); await page.mouse.move(300, 20, { steps: 6 }); for (let i = 0; i < 10; i++) { await page.waitForTimeout(100); await page.mouse.move(300 + i % 2, 20) } await page.mouse.up() },
}
// One message gets another height, and soon after that a person moves the list.
for (const start of Object.keys(START)) for (const where of ['above', 'below']) for (const by of [300, 900]) for (const wait of [0, 50, 120, 200, 400]) for (const move of Object.keys(MOVE)) test(`rule ${start} ${where} ${by} ${wait} ${move}`, async ({ page, browserName }) => {
    test.skip(move.startsWith('middle') && browserName !== 'chromium'); test.skip(move === 'nothing' && wait > 0)
    const errors = await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, db: { autoScrollToNewMessage: true } })
    await z(page, 'header', 80); await settle(page); await page.mouse.move(400, 400); await START[start](page); await settle(page, 1500)
    const row = await near(page, where === 'above', 1), target = await near(page, true, 0), before = await at(page)
    await z(page, 'record')
    await page.evaluate(([row, by]: any) => { window.zz.toggle(row, by) }, [row, by])
    if (wait) await page.waitForTimeout(wait)
    await MOVE[move](page, target)
    await page.waitForTimeout(900)
    const after = await at(page), moved = await shift(page, before), frames: any[] = await z(page, 'stopRecord')
    note('rule', { start, where, by, wait, move, row, target, before, after, moved, errors: errors.slice(0, 2), path: frames.map(f => [f[0], f[1]]).filter((f, i, all) => !i || f[1] !== all[i - 1][1]).slice(0, 30) })
})
// The page is hidden while messages change, and is shown again.
for (const start of Object.keys(START)) for (const kind of ['heights', 'grows', 'reply', 'commits']) for (const wait of [0, 60, 300]) for (const move of ['nothing', 'found', 'selected']) test(`hidden ${start} ${kind} ${wait} ${move}`, async ({ page }) => {
    test.skip(move === 'nothing' && wait > 0)
    const errors = await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, paged: true, db: { autoScrollToNewMessage: true } })
    await z(page, 'header', 80); await settle(page); await page.mouse.move(400, 400); await START[start](page); await settle(page, 1500)
    const row = kind === 'grows' ? await near(page, false, 1) : 'm59', before = await at(page)
    await z(page, 'hide'); await z(page, 'busy', kind, row, 40, 30); await page.waitForTimeout(2500); await z(page, 'idle')
    const shown = await z(page, 'show')
    if (wait) await page.waitForTimeout(wait)
    const target = await near(page, true, 0), middle = await at(page)
    await MOVE[move](page, target)
    await page.waitForTimeout(900)
    note('hidden', { start, busy: kind, wait, move, target, shown, before, middle, after: await at(page), drift: await shift(page, before), moved: await shift(page, middle), errors: errors.slice(0, 2) })
})
