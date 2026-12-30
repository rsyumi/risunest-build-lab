import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
import { add, begin, finish, iphone, mark, removeLast, write } from './zz9Lib'
import { frames, now } from './zzaLib'
import { count, drop, put, stop, stored, tall } from './zzbLib'
const wheel = async (page: any, by: number) => { for (let left = Math.abs(by); left > 0; left -= 100) { await page.mouse.wheel(0, Math.sign(by) * Math.min(100, left)); await page.waitForTimeout(90) } }
/** Where the reader is: at the end, inside the reply (its start is above the view), or in the messages above it. */
const goTo: Record<string, (page: any) => Promise<any>> = { end: async () => {}, inside: page => wheel(page, -300), above: async page => { await wheel(page, -1500) } }
const change: Record<string, (page: any) => Promise<any>> = {
    nothing: async () => {},
    'a message comes in above': page => put(page, 50, 0, [{ id: 'new', height: 300, kind: 'text' }]),
    'a message above goes': page => put(page, 55, 1, []),
    'the own message goes': async page => { const at = await count(page); await page.evaluate(() => { (window.zz as any).stopWriting = true }); await page.waitForTimeout(150); const live = await page.evaluate(() => !!(window.zz as any).put); await put(page, live ? at - 2 : at - 1, 1, []) },
    'a message above is longer': page => put(page, 58, 1, [{ id: 'm58', height: 700, kind: 'text' }]),
    'the own message grows': page => z(page, 'toggle', 'own', 300),
    'a block in the reply opens': page => z(page, 'toggle', 'r', 260),
    'commits': page => page.evaluate(async () => { for (let i = 0; i < 12; i++) { const zz = window.zz as any; if (zz.put) await zz.save(); else zz.touch(); await new Promise(done => setTimeout(done, 90)) } }),
    'side bar': page => page.setViewportSize({ width: 560, height: 700 }),
    keyboard: page => page.setViewportSize({ width: 800, height: 400 }),
    'keyboard, away again': async page => { await page.setViewportSize({ width: 800, height: 400 }); await page.waitForTimeout(700); await page.setViewportSize({ width: 800, height: 700 }) },
    input: page => z(page, 'composer', 160),
    'found above': page => z(page, 'reveal', 'm57', 'instant', 'start'),
    'a plugin scrolls 60': page => page.evaluate(() => window.zz.list.scrollBy({ top: -60, behavior: 'instant' })),
    'a plugin scrolls 400': page => page.evaluate(() => window.zz.list.scrollBy({ top: -400, behavior: 'instant' })),
    'jump to m40': page => z(page, 'jump', 'to', 40), 'jump down': page => z(page, 'jump', 'bottom'), 'step up': page => z(page, 'jump', 'previous'), 'step down': page => z(page, 'jump', 'next'),
}
const N = Number(process.env.ZZ_N ?? 2)
function scenes(mode: string) {
    for (const where of Object.keys(goTo)) for (const what of Object.keys(change)) for (const rate of ['24/110', '96/400']) for (let n = 1; n <= N; n++) test(`change ${mode} ${where} / ${what} / ${rate} ${n}`, async ({ page }) => {
        const errors = await tall(page), [step, every] = rate.split('/').map(Number)
        const going = write(page, 'r', 1200, 1200 + step * Math.round(9000 / every), step, every, 'paras')
        await goTo[where](page); await page.waitForTimeout(700 + n * 37)
        const before = await at(page); await change[what](page); await page.waitForTimeout(700)
        const soon = await shift(page, before), then = await at(page), still = await frames(page, 2200)
        const late = await shift(page, then); await stop(page); await going
        const height = await page.evaluate(() => { const r = [...document.querySelectorAll<HTMLElement>('[data-zz-id="r"]')].find(e => e.getClientRects().length); return r ? r.querySelectorAll('[data-zz-para]').length * 120 : 0 })
        const last = await at(page); if (height) await finish(page, 'r', height, 'paras'); await page.waitForTimeout(900)
        note('change', { mode, where, what, rate, n, before, soon, then, late, still, over: await shift(page, last), end: (await at(page)).top, marks: await mark(page, before.reading), errors: errors.slice(0, 2) })
    })
}
const down: Record<string, (page: any, cdp: any) => Promise<any>> = {
    'notch 100 x4': async page => { for (let i = 0; i < 4; i++) { await page.mouse.wheel(0, 100); await page.waitForTimeout(600) } },
    'pad 6x60': async page => { for (let i = 0; i < 60; i++) { await page.mouse.wheel(0, 6); await page.waitForTimeout(30) } },
    'ArrowDown x5': async page => { for (let i = 0; i < 5; i++) { await page.keyboard.press('ArrowDown'); await page.waitForTimeout(500) } },
    'finger 300': async (page, cdp) => { let y = 500; const send = (type: string) => cdp.send('Input.dispatchTouchEvent', { type, touchPoints: type === 'touchEnd' ? [] : [{ x: 400, y }] })
        await send('touchStart'); for (let i = 0; i < 60; i++) { y -= 5; await send('touchMove'); await page.waitForTimeout(30) } await page.waitForTimeout(100); await send('touchMove'); await send('touchEnd') },
}
function reading(mode: string) {
    for (const rate of ['0/110', '24/300', '24/110', '48/110', '96/400']) for (const how of Object.keys(down)) for (let n = 1; n <= N; n++) test(`down ${mode} ${rate} ${how} ${n}`, async ({ page, browserName }) => {
        test.skip(how.startsWith('finger') && browserName !== 'chromium')
        const cdp = browserName === 'chromium' ? await page.context().newCDPSession(page) : null
        const errors = await tall(page, 2400), [step, every] = rate.split('/').map(Number)
        const going = write(page, 'r', 2400, 2400 + (step || 0.001) * Math.round(9000 / every), step || 0.001, every, 'paras')
        await wheel(page, -1400); await page.waitForTimeout(900 + n * 31)
        const before = await now(page); await down[how](page, cdp); await page.waitForTimeout(700)
        const after = await now(page, before); const still = await frames(page, 1200)
        await stop(page); await going
        note('down', { mode, rate, how, n, start: before.top, went: after.moved, still, errors: errors.slice(0, 2) })
    })
}
/** A reply taken again as the app does it: the new reply is stored under its own ID first, and then as a candidate under the ID of the first one. */
function again(mode: string) {
    for (const where of ['end', 'inside', 'above 50', 'start']) for (const old of [500, 1500]) for (const to of [240, 960, 1800]) for (const gap of [-1, 15, 90]) for (const delay of [0, 40]) for (const prep of [0, 80]) test(`again ${mode} ${where} ${old} ${to} ${gap} ${delay} ${prep}`, async ({ page }) => {
        const rows = many(60, 'text'); rows[59] = { ...rows[59], height: old }
        const errors = await openPage(page, { a: rows, b: other }, 'a', { screen: true, paged: true, readDelay: delay, db: { autoScrollToNewMessage: true }, ...(prep ? { draw: 'last last', order: { mode: 'last late', spread: prep } } : {}) })
        await page.evaluate(() => { const zz = window.zz as any; if (zz.setSlow) zz.setSlow(true) })
        await z(page, 'header', 80); await settle(page); await up(page, where === 'above 50' ? 50 : 0); if (where === 'start') await z(page, 'jump', 'latest'); await settle(page, 1200)
        const before = await at(page)
        await removeLast(page); await page.waitForTimeout(400); await begin(page, 'r', 24, 'paras'); await write(page, 'r', 120, to, 120, 60, 'paras')
        if (where === 'inside') { await wheel(page, -300) }
        await page.waitForTimeout(700)
        const last = await at(page), written = await mark(page, before.reading, ['r', 'm59'])
        await page.evaluate(() => { (window.zz as any).record() })
        await page.evaluate(async ([to, gap]: any) => {
            const zz = window.zz as any, row = { id: 'm59', height: to, kind: 'paras' }, wait = (ms: number) => new Promise(done => setTimeout(done, ms))
            if (zz.put) { zz.last('r', to, 'paras'); zz.streaming(false); await zz.save(); if (gap >= 0) await wait(gap); zz.put(zz.shown() - 1, 1, [row]); await zz.save() }
            else { const over = zz.finishLive(to, 'paras'); if (gap >= 0) await wait(gap); zz.replace(zz.count() - 1, row); await over }
        }, [to, gap]); await page.waitForTimeout(1500)
        const path: any[] = await z(page, 'stopRecord'), reading = last.reading && { ...last.reading, id: last.reading.id === 'r' ? 'm59' : last.reading.id }
        note('again', { mode, where, old, to, gap, delay, prep, before, last, written, done: await mark(page, reading, ['r', 'm59']), moved: await shift(page, { reading }),
            way: path.map(f => [f[1], f[5] ? `${f[5].id}.${f[5].para}:${f[5].top}` : null]).filter((f, i, all) => !i || f.join() !== all[i - 1].join()).slice(0, 12), errors: errors.slice(0, 2) })
    })
}
/** Every step of the reply is short for a moment, as when its pictures are made again. */
function flicker(mode: string) {
    for (const by of [0, 60, 200, 500]) for (const less of [120, 360]) for (const ms of [0, 30]) for (let n = 1; n <= N; n++) test(`flicker ${mode} ${by} ${less} ${ms} ${n}`, async ({ page }) => {
        const errors = await tall(page, 1800); if (by) await wheel(page, -by); await page.waitForTimeout(600)
        await page.evaluate(async ([less, ms]: any) => { const zz = window.zz as any; let height = 1800; const set = (h: number) => zz.put ? zz.last('r', h, 'paras') : zz.grow(h)
            zz.timer = setInterval(async () => { height += 24; set(height - less); if (ms) await new Promise(done => setTimeout(done, ms)); else await new Promise(done => requestAnimationFrame(done)); set(height) }, 250) }, [less, ms])
        const before = await at(page), still = await frames(page, 3500); await z(page, 'idle'); await page.waitForTimeout(500)
        note('flicker', { mode, by, less, ms, n, before: before.top, still, after: (await at(page)).top, moved: await shift(page, before), errors: errors.slice(0, 2) })
    })
}
/** The place inside a reply when it goes away, or when another chat is opened meanwhile. */
function leave(mode: string) {
    for (const where of ['inside', 'end', 'above']) for (const what of ['stored', 'dropped', 'dropped, next reply', 'away, still written', 'away, stored', 'away, dropped', 'away, dropped, next reply', 'stored, next reply', 'dropped, chat away and back']) for (let n = 1; n <= N; n++) test(`leave ${mode} ${where} / ${what} ${n}`, async ({ page }) => {
        const errors = await tall(page, 1500); await goTo[where](page); await page.waitForTimeout(700)
        const before = await at(page), next = async () => { await add(page, { id: 'own2', height: 60, role: 'user', kind: 'text' }); await page.waitForTimeout(300); await begin(page, 'q', 48, 'paras'); await write(page, 'q', 120, 960, 60, 60, 'paras') }
        if (what.startsWith('away')) { await z(page, 'switchTo', 'b'); await settle(page, 500); await z(page, 'as', 'a') }
        if (what.includes('stored')) await stored(page, 'r', 1500, 'paras')
        if (what.includes('dropped')) await drop(page)
        await page.waitForTimeout(500)
        if (what.endsWith('back')) { await z(page, 'switchTo', 'b'); await settle(page, 500); await z(page, 'switchTo', 'a') }
        if (what.startsWith('away')) { if (what.includes('still')) await write(page, 'r', 1500, 1620, 24, 60, 'paras'); await z(page, 'switchTo', 'a') }
        await page.waitForTimeout(1200)
        const soon = await mark(page, before.reading, ['own', 'r', 'own2', 'q'])
        if (what.endsWith('next reply')) await next()
        await page.waitForTimeout(900); const then = await at(page), done = await mark(page, before.reading, ['own', 'r', 'own2', 'q'])
        // The list has to follow a person afterwards.
        await page.mouse.wheel(0, -120); await page.waitForTimeout(700)
        note('leave', { mode, where, what, n, before, soon, done, goes: await shift(page, then), then: then.top, errors: errors.slice(0, 2) })
    })
}
/** A reply that comes as a whole. */
function plain(mode: string) {
    for (const auto of [true, false]) for (const where of ['end', 'up 10', 'up 50', 'up 300', 'opened', 'too short', 'start']) for (const height of [200, 560, 1200]) for (const own of [false, true]) test(`plain ${mode} ${auto} ${where} ${height} ${own}`, async ({ page }) => {
        const rows = many(60, 'text'); rows[59] = { ...rows[59], height: 700 }
        const errors = await openPage(page, { a: rows, b: other }, 'a', { screen: true, paged: true, db: { autoScrollToNewMessage: auto } })
        await z(page, 'header', 80); await settle(page); if (where !== 'opened') await up(page, where.startsWith('up') ? Number(where.split(' ')[1]) : where === 'too short' ? 200 : 0); if (where === 'start') await z(page, 'jump', 'latest'); await settle(page, 1000)
        if (where === 'too short') { await removeLast(page); await page.waitForTimeout(400) }
        const before = await at(page); if (own) { await add(page, { id: 'own', height: 60, role: 'user', kind: 'text' }); await page.waitForTimeout(500) }
        await add(page, { id: 'r', height, kind: 'text' }); await page.waitForTimeout(400); const soon = await mark(page, before.reading); await page.waitForTimeout(1500)
        note('plain', { mode, auto, where, height, own, before, soon, done: await mark(page, before.reading), errors: errors.slice(0, 2) })
    })
}
const all = (mode: string) => { scenes(mode); reading(mode); again(mode); flicker(mode); leave(mode); plain(mode) }
test.describe('page', () => { test.use({ hasTouch: true }); all('page') })
if (process.env.ZZ_IOS) test.describe('as iOS', () => { test.use({ userAgent: iphone }); test.skip(({ browserName }) => browserName !== 'webkit'); all('ios') })
