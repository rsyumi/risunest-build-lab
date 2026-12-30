import { test } from '@playwright/test'
import { log } from './zzLib'
import { at } from './zzNewLib'
import { flat, openHtml, settle, z } from './zzcLib'
// Rows that wait for the end of a scroll have pictures. How long is a message on the screen before its picture, and does the text move?
const N = 80
const svg = '<svg xmlns="http://www.w3.org/2000/svg" width="300" height="400"><rect width="300" height="400" fill="red"/></svg>'
const HTML: Record<string, (n: number) => string> = {
    lazy: n => `<img loading="lazy" src="/zzimg-${n}.svg">`,
    eager: n => `<img src="/zzimg-${n}.svg">`,
    background: n => `<div style="height:400px;background:url(/zzimg-${n}.svg)">text</div>`,
}
for (const kind of Object.keys(HTML)) for (const move of ['PageUp', 'PageUp held', 'jump', 'wheel', 'opened']) for (const delay of [0, 150]) test(`held ${kind} ${move} ${delay}`, async ({ page }) => {
    const asked: Record<string, number> = {}
    await page.route('**/zzimg*', async route => { await new Promise(done => setTimeout(done, delay)); await route.fulfill({ contentType: 'image/svg+xml', body: svg, headers: { 'cache-control': 'no-store' } }) })
    const special = Object.fromEntries(Array.from({ length: N - 4 }, (_, i) => [i, i % 2 ? {} : { kind: 'html', ms: `x${i}` }]))
    const errors = await openHtml(page, flat(N, special), Object.fromEntries(Object.keys(special).map(i => [`x${i}`, HTML[kind](Number(i))])), '', { first: move === 'opened' ? 'b' : 'a' })
    if (move !== 'opened') { await page.mouse.click(400, 300); await settle(page, 1200) }
    await page.evaluate(() => {
        const zz = window.zz as any, out = zz.watch = { frames: 0, bare: 0, waiting: 0, longest: 0, on: true, moves: [] as any[] }, since = new Map<Element, number>()
        let last: any = null
        const frame = () => {
            if (!out.on) return
            const box = zz.list.getBoundingClientRect(); out.frames++
            let bare = 0, waiting = 0
            for (const row of zz.list.querySelectorAll('.chat-message-container')) {
                const r = row.getBoundingClientRect(); if (r.bottom <= box.top || r.top >= box.bottom || !r.height) continue
                if (row.dataset.chatHeightPending) { waiting++; continue }
                for (const img of row.querySelectorAll('img')) { const i = img.getBoundingClientRect()
                    if (!img.complete || !img.naturalWidth) { if (i.bottom > box.top && i.top < box.bottom) { bare++; if (!since.has(img)) since.set(img, performance.now()); out.longest = Math.max(out.longest, Math.round(performance.now() - since.get(img)!)) } } }
            }
            if (bare) out.bare++; if (waiting) out.waiting++
            const now = zz.reading(), top = Math.round(zz.list.scrollTop)
            if (last && last.id !== undefined) { const is = zz.whereIs({ id: last.id, para: null }); if (is !== null && top === last.top && Math.abs(is - last.at) > 2) out.moves.push(Math.round(is - last.at)) }
            last = now ? { id: now.id, at: zz.whereIs({ id: now.id, para: null }), top } : null
            requestAnimationFrame(frame)
        }
        requestAnimationFrame(frame)
    })
    if (move === 'PageUp') for (let i = 0; i < 6; i++) { await page.keyboard.press('PageUp'); await page.waitForTimeout(400) }
    if (move === 'PageUp held') { for (let i = 0; i < 25; i++) { await page.keyboard.down('PageUp'); await page.waitForTimeout(33) } await page.keyboard.up('PageUp') }
    if (move === 'jump') await z(page, 'jump', 'to', 30)
    if (move === 'wheel') for (let i = 0; i < 20; i++) { await page.mouse.wheel(0, -240); await page.waitForTimeout(50) }
    if (move === 'opened') await z(page, 'switchTo', 'a')
    const rest = await at(page); await settle(page, 1500)
    const after = await at(page)
    log({ kind: 'held', engine: test.info().project.name, scene: 'held', what: kind, move, delay, watch: await page.evaluate(() => { const w = (window.zz as any).watch; w.on = false; return w }), rest: rest.top, after: after.top, left: await page.evaluate(() => ({ pending: document.querySelectorAll('[data-chat-height-pending]').length, measuring: document.querySelectorAll('[data-chat-measuring-content]').length, marks: document.querySelectorAll('[data-chat-measure-auto]').length })), errors: errors.slice(0, 2) })
})
