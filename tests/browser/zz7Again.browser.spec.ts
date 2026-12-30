import { test } from '@playwright/test'
import { openPage, rng, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// A stored message is really drawn again (not refreshed in place) while somebody reads, scrolls, swipes, jumps or comes back.
const only = Number(process.env.ZZ_SEEDS ?? 99)
const iphone = 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148'
const path = (frames: any[], id: string, first: number) => frames.map(f => [f[0], f[3].find((r: any) => r[0] === id)?.[1]]).map(([t, y]) => [t, y === undefined ? null : Math.round(y - first)]).filter((f, i, all) => !i || f[1] !== all[i - 1][1])
const drawn = (page: any) => z(page, 'drawnAgain')
const topOf = (page: any, id: string) => page.evaluate((id: string) => { const e = document.querySelector(`[data-zz-id="${id}"]`); return e ? Math.round(e.getBoundingClientRect().top - window.zz.list.getBoundingClientRect().top) : null }, id)
const endOf = (page: any) => page.evaluate(() => Math.round(window.zz.list.scrollTop))
const GROW: Record<string, [number, number]> = { still: [0, 0], 'lines': [120, 400], fast: [40, 60] }
const grow = (page: any, from: number, how: string) => page.evaluate(([from, step, every]: number[]) => { let n = 0; if (every) (window.zz as any).timer = setInterval(() => window.zz.grow(from + ++n * step), every) }, [from, ...GROW[how]])
const around = (page: any) => page.evaluate(() => {
    const box = window.zz.list.getBoundingClientRect(), all = ([...window.zz.list.querySelectorAll('[data-zz-id]')] as HTMLElement[]).filter(e => e.getClientRects().length && e.dataset.zzId !== 'r').sort((a, b) => a.getBoundingClientRect().top - b.getBoundingClientRect().top)
    const read = window.zz.reading()?.id
    return { over: all.filter(e => e.getBoundingClientRect().bottom < box.top - 5).map(e => e.dataset.zzId!).slice(-4), under: all.filter(e => e.getBoundingClientRect().top > box.top + 5 && e.dataset.zzId !== read).map(e => e.dataset.zzId!).slice(0, 5) }
})
const base = async (page: any, rows = many(60, 'text'), options: any = {}) => { const errors = await openPage(page, { a: rows, b: other }, 'a', { screen: true, db: { autoScrollToNewMessage: true }, ...options }); await z(page, 'header', 80); await page.mouse.move(400, 400); await settle(page); return errors }
const KINDS = [['', 0], ['late', 250], ['slow', 250]] as const

function scenes(mode: string) {
    // Somebody reads in a reply that is longer than the screen, while it is written. A message above it is drawn again.
    for (const how of Object.keys(GROW)) for (const by of [400, 1200]) for (const [kind, ms] of KINDS) for (let seed = 1; seed <= Math.min(only, 4); seed++) test(`inside ${mode} ${how} ${by} ${kind} ${seed}`, async ({ page }) => {
        const next = rng(seed * 4447), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1)), errors = await base(page)
        await up(page, 0); await page.evaluate(() => { (window.zz as any).kind = 'paras' })
        await z(page, 'startLive', 'r', 2600); await page.waitForTimeout(700); await grow(page, 2600, how)
        await page.mouse.wheel(0, -by); await page.waitForTimeout(900)
        const before = await at(page), first = await topOf(page, 'r')
        await z(page, 'record')
        for (let i = 0; i < 5; i++) { await z(page, 'again', `m${int(56, 59)}`, null, kind, ms); await page.waitForTimeout(int(300, 700)) }
        await page.waitForTimeout(1300)
        const after = await at(page), moved = await shift(page, before), frames = await z(page, 'stopRecord'); await z(page, 'idle')
        note('inside', { mode, how, by, what: kind, seed, before, after, moved, again: await drawn(page), way: path(frames, 'r', first).slice(0, 30), errors: errors.slice(0, 2) })
    })
    // Somebody reads above a reply. Messages above and below the place are drawn again and get their heights later.
    for (const how of ['none', 'lines', 'fast']) for (const by of [250, 900, 2500]) for (let seed = 1; seed <= Math.min(only, 8); seed++) test(`above ${mode} ${how} ${by} ${seed}`, async ({ page }) => {
        const next = rng(seed * 7001), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1)), errors = await base(page)
        if (how !== 'none') { await page.evaluate(() => { (window.zz as any).kind = 'paras' }); await z(page, 'startLive', 'r', 120); await page.waitForTimeout(400); await grow(page, 120, how) }
        await up(page, by); await page.waitForTimeout(500)
        const rows = await around(page), before = await at(page), done: string[] = []
        await z(page, 'record')
        for (let i = 0; i < 7; i++) {
            const row = (next() < 0.4 ? rows.over : rows.under)[int(0, 3)], [kind] = KINDS[int(0, 2)], ms = int(40, 400), height = int(60, 900)
            if (row) { await z(page, 'again', row, height, kind, ms); done.push(`${row} ${height} ${kind} ${ms}`) }
            await page.waitForTimeout(int(0, 450))
        }
        await page.waitForTimeout(1500)
        const after = await at(page), moved = await shift(page, before), frames = await z(page, 'stopRecord'); await z(page, 'idle')
        note('above', { mode, how, by, seed, before, after, moved, again: await drawn(page), done, way: path(frames, before.reading?.id, before.reading?.top).slice(0, 30), errors: errors.slice(0, 2) })
    })
    // Keys and the wheel during a reply, just after a message is drawn again.
    const KEY: Record<string, (page: any) => Promise<any>> = {
        PageUp: page => page.keyboard.press('PageUp'), 'Shift+Space': page => page.keyboard.press('Shift+Space'),
        ArrowUp: async page => { for (let i = 0; i < 5; i++) { await page.keyboard.press('ArrowUp'); await page.waitForTimeout(160) } },
        wheel: async page => { for (let i = 0; i < 4; i++) { await page.mouse.wheel(0, -120); await page.waitForTimeout(90) } },
    }
    for (const again of [true, false]) for (const start of ['at the end', 'scrolled']) for (const key of Object.keys(KEY)) for (let seed = 1; seed <= Math.min(only, 8); seed++) test(`key ${mode} ${again} ${start} ${key} ${seed}`, async ({ page }) => {
        const next = rng(seed * 3571), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1)), errors = await base(page)
        await up(page, start === 'at the end' ? 0 : 900)
        await page.mouse.click(400, 300); await page.waitForTimeout(600)
        await z(page, 'busy', 'reply', '', int(60, 130), 24); await page.waitForTimeout(int(900, 1300))
        const before = await at(page); await z(page, 'record')
        if (again) { await z(page, 'again', `m${int(56, 59)}`, int(60, 700), 'late', int(100, 400)); await page.waitForTimeout(int(0, 200)) }
        await KEY[key](page); await page.waitForTimeout(1100)
        const after = await at(page), moved = await shift(page, before), frames: any[] = await z(page, 'stopRecord'); await z(page, 'idle')
        note('key', { mode, drawn: again, start, key, seed, before, after, moved, again: await drawn(page), path: frames.map(f => [f[0], f[1], f[5] ? `${f[5].id}:${f[5].top}` : null]).filter((f, i, all) => !i || f[1] !== all[i - 1][1]).slice(0, 24), errors: errors.slice(0, 2) })
    })
    // Another candidate of the last message, for a reader at its end, in it and above it. Then the next one.
    for (const by of [0, 300, 1100, 1700]) for (const [kind, ms] of KINDS) for (const to of [500, 2100]) for (let seed = 1; seed <= Math.min(only, 3); seed++) test(`swipe ${mode} ${by} ${kind} ${to} ${seed}`, async ({ page }) => {
        const rows = many(60, 'text'); rows[59] = { ...rows[59], height: 1500, kind: '' }
        const errors = await base(page, rows)
        if (seed === 2) { await z(page, 'switchTo', 'b'); await settle(page, 300); await z(page, 'switchTo', 'a'); await settle(page, 900) }
        if (by || seed === 3) await up(page, by)
        const before = [await endOf(page), await topOf(page, 'm59'), await topOf(page, 'm58')]
        await z(page, 'record'); await z(page, 'again', 'm59', to, kind, ms); await page.waitForTimeout(1200)
        const mid = [await endOf(page), await topOf(page, 'm59'), await topOf(page, 'm58')]
        await z(page, 'again', 'm59', 1500, kind, ms); await page.waitForTimeout(1500)
        const after = [await endOf(page), await topOf(page, 'm59'), await topOf(page, 'm58')], frames = await z(page, 'stopRecord')
        note('swipe', { mode, by, what: kind, to, seed, before, mid, after, again: await drawn(page), way: path(frames, 'm59', before[1] ?? 0).slice(0, 30), errors: errors.slice(0, 2) })
    })
    // A chat that is opened again, and messages of it that are drawn again soon after.
    for (const by of [40, 700, 2500]) for (let seed = 1; seed <= Math.min(only, 10); seed++) test(`open ${mode} ${by} ${seed}`, async ({ page }) => {
        const next = rng(seed * 6151), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1))
        const errors = await base(page, many(60, 'text').map((row: any) => int(0, 3) ? row : { ...row, kind: ['late', 'slow'][int(0, 1)], ms: int(60, 500) }))
        await up(page, by); await settle(page, 700)
        const before = await at(page), rows = await around(page), done: string[] = []
        await z(page, 'switchTo', 'b'); await settle(page, 400)
        await page.evaluate(() => { window.zz.switchTo('a'); window.zz.record() })
        for (let i = 0; i < 4; i++) { await page.waitForTimeout(int(20, 350)); const row = (next() < 0.4 ? rows.over : rows.under)[int(0, 3)], height = int(60, 900); if (row) { await z(page, 'again', row, height, 'late', int(40, 400)); done.push(`${row} ${height}`) } }
        await page.waitForTimeout(1600)
        const after = await at(page), moved = await shift(page, before), frames = await z(page, 'stopRecord')
        note('open', { mode, by, seed, before, after, moved, again: await drawn(page), done, way: path(frames, before.reading?.id, before.reading?.top).slice(0, 30), errors: errors.slice(0, 2) })
    })
    // A jump, and messages around its target that are drawn again meanwhile.
    for (const kind of ['to', 'latest', 'bottom']) for (const reply of [false, true]) for (let seed = 1; seed <= Math.min(only, 8); seed++) test(`jump ${mode} ${kind} ${reply} ${seed}`, async ({ page }) => {
        const next = rng(seed * 9091), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1)), errors = await base(page)
        await up(page, kind === 'to' ? 300 : 2500)
        if (reply) await z(page, 'busy', 'reply', '', 90, 24)
        const target = int(35, 57), done: string[] = [], jump = z(page, 'jump', kind, target)
        for (let i = 0; i < 4; i++) { await page.waitForTimeout(int(0, 300)); const row = `m${Math.min(59, (kind === 'to' ? target : 56) + int(-2, 3))}`, height = int(60, 900); if (row !== `m${target}` && await z(page, 'again', row, height, 'late', int(40, 300))) done.push(`${row} ${height}`) }
        const result = await jump; await page.waitForTimeout(1600); await z(page, 'idle'); await page.waitForTimeout(300)
        note('jump', { mode, jump: kind, reply, seed, result, target: await topOf(page, `m${target}`), end: await endOf(page), at: await at(page), again: await drawn(page), done, errors: errors.slice(0, 2) })
    })
    // A continued reply ends: its message is drawn again where it was.
    for (const by of [0, 300, 1100, 1900]) for (const [kind, ms] of KINDS) for (const to of [1800, 1400]) for (let seed = 1; seed <= Math.min(only, 2); seed++) test(`finish ${mode} ${by} ${kind} ${to} ${seed}`, async ({ page }) => {
        const rows = many(60, 'text'); rows[59] = { ...rows[59], height: 1400, kind: '' }
        const errors = await base(page, rows)
        await up(page, 0); await z(page, 'startLive', 'm59', 1400, true); await page.waitForTimeout(500); await z(page, 'eachGrow', 1440, 1800, 40, 60)
        if (by) { await page.mouse.wheel(0, -by); await page.waitForTimeout(900) }
        const before = [await endOf(page), await topOf(page, 'm59'), await topOf(page, 'm58')]
        await z(page, 'record'); await z(page, 'finishAgain', to, kind, ms, seed === 1 ? 20 : 150); await page.waitForTimeout(1500)
        const after = [await endOf(page), await topOf(page, 'm59'), await topOf(page, 'm58')], frames = await z(page, 'stopRecord')
        note('finish', { mode, by, what: kind, to, seed, before, after, again: await drawn(page), way: path(frames, 'm59', before[1] ?? 0).slice(0, 30), errors: errors.slice(0, 2) })
    })
}
scenes('page')
test.describe('as iOS', () => { test.use({ userAgent: iphone }); test.skip(({ browserName }) => browserName !== 'webkit'); scenes('ios') })
// A finger moves the list while a reply is written, and a message is drawn again under it.
test.describe('finger', () => {
    test.use({ hasTouch: true }); test.skip(({ browserName }) => browserName !== 'chromium')
    for (const how of ['still', 'lines', 'fast']) for (const start of [0, 900]) for (const fling of [false, true]) for (let seed = 1; seed <= Math.min(only, 8); seed++) test(`touch ${how} ${start} ${fling} ${seed}`, async ({ page }) => {
        const next = rng(seed * 5231), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1)), errors = await base(page), cdp = await page.context().newCDPSession(page)
        await page.evaluate(() => { (window.zz as any).kind = 'paras' }); await z(page, 'startLive', 'r', 360); await page.waitForTimeout(400); await grow(page, 360, how)
        await up(page, start); await page.waitForTimeout(500)
        const before = await at(page); let y = 200
        const send = (type: string) => cdp.send('Input.dispatchTouchEvent', { type: type as any, touchPoints: type === 'touchEnd' ? [] : [{ x: 400, y }] })
        await z(page, 'record'); await send('touchStart')
        const when = int(3, 18)
        for (let i = 0; i < 20; i++) { y += 20; await send('touchMove'); if (i === when) await z(page, 'again', `m${int(55, 59)}`, int(60, 700), 'late', int(60, 350)); await page.waitForTimeout(16) }
        if (!fling) for (let i = 0; i < 6; i++) { await page.waitForTimeout(40); await send('touchMove') }
        await send('touchEnd'); await page.waitForTimeout(1700)
        const after = await at(page), moved = await shift(page, before), frames: any[] = await z(page, 'stopRecord'); await z(page, 'idle')
        note('touch', { mode: 'page', how, start, fling, seed, before, after, moved, again: await drawn(page), path: frames.map(f => [f[0], f[1]]).filter((f, i, all) => !i || f[1] !== all[i - 1][1]).slice(0, 40), errors: errors.slice(0, 2) })
    })
})
