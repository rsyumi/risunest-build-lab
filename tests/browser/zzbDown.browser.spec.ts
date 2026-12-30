// The scenes "down" and "leave" of the sixth review.
import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
import { add, begin, finish, iphone, mark, removeLast, write } from './zz9Lib'
import { frames, now } from './zzaLib'
import { count, drop, put, stop, stored, tall } from './zzbLib'
const wheel = async (page: any, by: number) => { for (let left = Math.abs(by); left > 0; left -= 100) { await page.mouse.wheel(0, Math.sign(by) * Math.min(100, left)); await page.waitForTimeout(90) } }
/** Where the reader is: at the end, inside the reply (its start is above the view), or in the messages above it. */
const goTo: Record<string, (page: any) => Promise<any>> = { end: async () => {}, inside: page => wheel(page, -300), above: async page => { await wheel(page, -1500) } }
const N = Number(process.env.ZZ_N ?? 2)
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
const all = (mode: string) => { reading(mode); leave(mode) }
test.describe('page', () => { test.use({ hasTouch: true }); all('page') })
if (process.env.ZZ_IOS) test.describe('as iOS', () => { test.use({ userAgent: iphone }); test.skip(({ browserName }) => browserName !== 'webkit'); all('ios') })
