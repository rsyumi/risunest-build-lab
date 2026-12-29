import { test } from '@playwright/test'
import { measure, openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzMovedLib'
// The middle button and the scroll bar are there only with these options, and only in Chromium.
test.use({ launchOptions: async ({ browserName }, use) => use(browserName === 'chromium' ? { ignoreDefaultArgs: ['--hide-scrollbars'], args: ['--enable-blink-features=MiddleClickAutoscroll'] } : {}) })
// A person moves the list. Does the list go there and stay there, whatever tells the page about the move?
const START: Record<string, (page: any) => Promise<any>> = {
    scrolled: page => up(page, 900),
    reopened: async page => { await up(page, 900); await z(page, 'switchTo', 'b'); await settle(page, 400); await z(page, 'switchTo', 'a') },
    jumped: page => z(page, 'jump', 'to', 40),
    'at the end': async page => { await up(page, 0) },
    'to the end': page => z(page, 'jump', 'bottom'),
    opened: async page => { await z(page, 'switchTo', 'b'); await settle(page, 400); await z(page, 'switchTo', 'a') },
    'new message': async page => { await up(page, 0); await z(page, 'append', [{ id: 'n', height: 160, kind: 'text' }]); await page.waitForTimeout(1000) },
}
const MOVE: Record<string, (page: any, end: boolean) => Promise<any>> = {
    'middle button': async page => { await page.mouse.move(400, 400); await page.mouse.down({ button: 'middle' }); await page.mouse.move(400, 300, { steps: 5 }); await page.waitForTimeout(1200); await page.mouse.up({ button: 'middle' }) },
    PageUp: async page => { await page.keyboard.press('PageUp') },
    'Home key': async page => { await page.keyboard.press('Home') },
    'End key': async page => { await page.keyboard.press('End') },
    'Shift+Space key': async page => { await page.keyboard.press('Shift+Space') },
    // The focus goes from a row that is seen to one above the screen.
    'focus moved with Shift+Tab': async page => {
        const id = await above(page)
        await page.evaluate((id: string) => {
            const box = window.zz.list.getBoundingClientRect(), rows = [...window.zz.list.querySelectorAll('[data-zz-id]')] as HTMLElement[]
            const seen = rows.find(e => { const r = e.getBoundingClientRect(); return r.bottom > box.top + 60 && r.top < box.bottom - 60 })!
            rows.find(e => e.dataset.zzId === id)!.tabIndex = 0; seen.tabIndex = 0; seen.focus({ preventScroll: true })
        }, id)
        await page.keyboard.press('Shift+Tab')
    },
    'PageUp twice, slowly': async page => { await page.keyboard.press('PageUp'); await page.waitForTimeout(500); await page.keyboard.press('PageUp') },
    'ArrowUp held': async page => { await page.keyboard.down('ArrowUp'); for (let i = 0; i < 20; i++) { await page.waitForTimeout(40); await page.keyboard.down('ArrowUp') } await page.keyboard.up('ArrowUp') },
    'wheel, slow steps': async page => { for (let i = 0; i < 6; i++) { await page.mouse.wheel(0, -60); await page.waitForTimeout(210) } },
    'wheel, long pause': async page => { for (let i = 0; i < 3; i++) { await page.mouse.wheel(0, -60); await page.waitForTimeout(700) } },
    'found by the browser': async page => { await z(page, 'reveal', await above(page)) },
    'found, smooth': async page => { await z(page, 'reveal', await above(page), 'smooth') },
    'text selected upwards': async page => { await page.mouse.move(300, 500); await page.mouse.down(); await page.mouse.move(300, 300, { steps: 4 }); await page.mouse.move(300, 20, { steps: 6 }); for (let i = 0; i < 12; i++) { await page.waitForTimeout(100); await page.mouse.move(300 + i % 2, 20) } await page.mouse.up() },
}
/** A message that is drawn above the screen. */
const above = (page: any) => page.evaluate(() => {
    const box = window.zz.list.getBoundingClientRect(), rows = [...window.zz.list.querySelectorAll('[data-zz-id]')] as HTMLElement[]
    const over = rows.filter(e => e.getBoundingClientRect().bottom < box.top - 20).sort((a, b) => b.getBoundingClientRect().top - a.getBoundingClientRect().top)
    return (over[1] ?? over[0])?.dataset.zzId
})
for (const round of [1]) for (const busy of ['quiet', 'reply', 'heights', 'whole']) for (const start of Object.keys(START)) for (const move of Object.keys(MOVE)) test(`move ${round} ${busy} ${start} ${move}`, async ({ page }) => {
    const errors = await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, paged: true, db: { autoScrollToNewMessage: start !== 'at the end' } })
    await z(page, 'header', 80); await settle(page)
    await page.mouse.move(400, 400); await START[start](page); await settle(page, 1500)
    // The keys go to what was pressed last.
    if (/Page|Arrow| key/.test(move)) { await page.mouse.click(400, 400); await page.waitForTimeout(1200) }
    if (busy === 'whole') { await z(page, 'promote'); await page.waitForTimeout(400) }
    if (busy === 'reply' || busy === 'whole') await z(page, 'busy', 'reply', '', 80, 12)
    else await z(page, 'busy', busy, 'm59', 80, 30)
    await page.waitForTimeout(500)
    const before = await at(page), target = move.startsWith('found') ? await above(page) : null
    await z(page, 'record')
    await MOVE[move](page, false)
    await page.waitForTimeout(700)
    const after = await at(page), moved = await shift(page, before)
    const seen = target ? (await measure(page)).visible.find((r: any) => r.id === target)?.top ?? null : null
    await page.waitForTimeout(900)
    const later = await shift(page, after)
    const frames: any[] = await z(page, 'stopRecord')
    await z(page, 'idle')
    note('move', { round, busy, start, move, before, after, moved, target, seen, later, selected: move.startsWith('text') ? await page.evaluate(() => getSelection()!.toString().length) : null, errors: errors.slice(0, 2),
        path: frames.map(f => [f[0], f[1], f[5] ? `${f[5].id}:${f[5].top}` : null]).filter((f, i, all) => !i || f[1] !== all[i - 1][1]).slice(0, 40) })
})
