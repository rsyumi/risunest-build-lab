import { test } from '@playwright/test'
import { excess, flat, openHtml, rowOf, settle, z } from './zzcLib'
import { say } from './zzdLib'
const note = say('stuck'), N = 60, AT = 38
// A box with nothing but text that the browser may skip. Its message is drawn, its height changes later, and then it leaves the list.
const AUTO: Record<string, string> = { remembers: 'content-visibility:auto;contain-intrinsic-size:auto 500px;', 'no memory': 'content-visibility:auto;contain-intrinsic-height:500px;', plain: '' }
const tall = (px: number) => `line-height:20px;font-size:14px;white-space:pre;" data-tall="${px}">${'text\n'.repeat(px / 20 - 1)}text</article>`
const WAY: Record<string, (page: any) => Promise<any>> = {
    opened: async page => { await z(page, 'switchTo', 'a') },
    'jump to it': async page => { await z(page, 'jump', 'to', AT) },
    'jump below it': async page => { await z(page, 'jump', 'to', AT + 2) },
    'PageUp held': async page => { await page.mouse.click(700, 300); await settle(page, 200); for (let i = 0; i < 60; i++) { await page.keyboard.down('PageUp'); await page.waitForTimeout(33); if (await page.evaluate((id: string) => { const e = document.querySelector(`[data-zz-id="${id}"]`), b = (window as any).zz.list.getBoundingClientRect(); return !!e && e.getBoundingClientRect().bottom > b.top + 250 }, `m${AT}`)) break } await page.keyboard.up('PageUp') },
    wheel: async page => { for (let i = 0; i < 60; i++) { await page.mouse.wheel(0, -240); await page.waitForTimeout(50); if (await page.evaluate((id: string) => { const e = document.querySelector(`[data-zz-id="${id}"]`), b = (window as any).zz.list.getBoundingClientRect(); return !!e && e.getBoundingClientRect().bottom > b.top + 250 }, `m${AT}`)) break } },
}
const THEN: Record<string, (page: any) => Promise<any>> = {
    grows: async page => { await z(page, 'toggle', `m${AT}`, 700) },
    picture: async page => { await page.evaluate((id: string) => { const i = new Image(); i.style.cssText = 'display:block;width:100px;height:700px'; i.src = 'data:image/svg+xml,<svg xmlns="http://www.w3.org/2000/svg" width="100" height="700"/>'; document.querySelector(`[data-zz-id="${id}"]`)!.append(i) }, `m${AT}`) },
    'width, grows': async page => { await page.setViewportSize({ width: 700, height: 700 }); await settle(page, 500); await z(page, 'toggle', `m${AT}`, 700) },
    'leaves, comes, grows': async page => { await z(page, 'jump', 'to', AT + 6); await settle(page, 500); await z(page, 'jump', 'to', AT); await settle(page, 500); await z(page, 'toggle', `m${AT}`, 700) },
    nothing: async () => {},
}
for (const way of Object.keys(WAY)) for (const size of [100, 1600]) for (const auto of Object.keys(AUTO)) for (const then of Object.keys(THEN)) test(`stuck ${way} ${size} ${auto} ${then}`, async ({ page }) => {
    const at = way === 'opened' ? N - 1 : AT, own = way === 'opened'
    const html = `<article style="${AUTO[auto]}${tall(size)}`
    const errors = await openHtml(page, flat(N, { [AT]: { kind: 'html', ms: 'x' } }), { x: html }, '', { first: own ? 'b' : 'a' })
    if (own) { await z(page, 'switchTo', 'a'); await settle(page, 300); await z(page, 'jump', 'to', AT); await settle(page, 500); await z(page, 'switchTo', 'b'); await settle(page, 400) }
    await WAY[way](page); await settle(page, 700)
    const state = () => page.evaluate((id: string) => { const zz = (window as any).zz, row = document.querySelector(`[data-zz-id="${id}"]`)?.closest('.chat-message-container'); return row ? { flagged: zz.visibility.hasSkippedAutoContent(row), h: Math.round(row.getBoundingClientRect().height), top: Math.round(row.getBoundingClientRect().top) } : null }, `m${AT}`)
    const drawn = await state(); await THEN[then](page); await settle(page, 800)
    const changed = await state(); await z(page, 'jump', 'latest'); await settle(page, 1000)
    const believed = await excess(page, N), gone = await rowOf(page, `m${AT}`) === null
    // Back to the messages above it: what does a reader see of the wrong height?
    await z(page, 'jump', 'to', AT + 3); await settle(page, 700)
    note('stuck', { way, size, auto, then, at, drawn, changed, believed, gone, top: await page.evaluate(() => Math.round((window as any).zz.list.scrollTop)), high: await page.evaluate(() => (window as any).zz.list.scrollHeight), errors: errors.slice(0, 2) })
})
