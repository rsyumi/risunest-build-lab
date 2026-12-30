import { test } from '@playwright/test'
import { log, settle, z } from './zzLib'
import { flat, openHtml } from './zzcLib'
// Pictures in messages that a key or the scrollbar holds, by the place of the picture in its message.
const N = 80
const svg = '<svg xmlns="http://www.w3.org/2000/svg" width="300" height="400"><rect width="300" height="400" fill="red"/></svg>'
const words = (px: number) => `<div style="height:${px}px">text</div>`
const img = (n: number, more = '') => `<img loading="lazy"${more} src="/zzimg-${n}.svg" onload="this.dataset.done=1">`
const HTML: Record<string, (n: number) => string> = { top: n => img(n) + words(230), 'under a paragraph': n => words(150) + img(n) + words(80), 'under a text': n => words(330) + img(n), middle: n => words(330) + img(n) + words(330), 'top of a long text': n => img(n) + words(700),
    'under a text, known size': n => words(330) + img(n, ' width="300" height="400"'), 'as the app does': n => `${words(330)}<img data-later="/zzimg-${n}.svg" width="300" height="400" onload="this.dataset.done=1">` }
for (const what of Object.keys(HTML)) for (const key of ['PageUp', 'PageDown', 'ArrowUp', 'scrollbar']) for (const delay of [0, 150]) test(`pic ${what} ${key} ${delay}`, async ({ page }) => {
    let asked = 0
    await page.route('**/zzimg*', async route => { asked++; await new Promise(done => setTimeout(done, delay)); await route.fulfill({ contentType: 'image/svg+xml', body: svg, headers: { 'cache-control': 'no-store' } }) })
    // The app gives a picture its address when an observer reports it, 256 px before it comes into view.
    await page.addInitScript(() => { const io = new IntersectionObserver(entries => { for (const e of entries) { const i = e.target as HTMLImageElement; if (e.isIntersecting && !i.src) { i.loading = 'lazy'; i.src = i.dataset.later! } } }, { rootMargin: '256px 0px' })
        new MutationObserver(records => { for (const r of records) for (const n of r.addedNodes) if (n instanceof Element) for (const i of n.querySelectorAll('[data-later]')) io.observe(i) }).observe(document, { subtree: true, childList: true }) })
    const special = Object.fromEntries(Array.from({ length: N - 4 }, (_, i) => [i, i % 2 ? {} : { kind: 'html', ms: `x${i}` }]))
    const errors = await openHtml(page, flat(N, special), Object.fromEntries(Object.keys(special).map(i => [`x${i}`, HTML[what](Number(i))])))
    if (key === 'PageDown') { await z(page, 'jump', 'to', 12); await settle(page, 1200) }
    await page.mouse.click(700, 300); await settle(page, 600)
    if (key === 'scrollbar') await page.evaluate(() => (window as any).zz.list.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerType: 'mouse' })))
    for (let i = 0; i < (key === 'ArrowUp' ? 60 : 25); i++) { if (key === 'scrollbar') await page.evaluate(() => { (window as any).zz.list.scrollTop -= 500 }); else await page.keyboard.down(key); await page.waitForTimeout(33) }
    const before = asked
    await z(page, 'record')
    await page.evaluate(() => { const zz = (window as any).zz, w = zz.bare = { on: true, frames: 0, last: 0, start: performance.now() }
        const f = () => { if (!w.on) return; const box = zz.list.getBoundingClientRect(); let bare = false
            for (const e of zz.list.querySelectorAll('img')) { const row = e.closest('.chat-message-container'); if (row.dataset.chatHeightPending || e.dataset.done) continue; const r = e.getBoundingClientRect(); if (r.bottom >= box.top && r.top <= box.bottom) bare = true }
            if (bare) { w.frames++; w.last = Math.round(performance.now() - w.start) } requestAnimationFrame(f) }
        requestAnimationFrame(f) })
    if (key === 'scrollbar') await page.evaluate(() => window.dispatchEvent(new PointerEvent('pointerup'))); else await page.keyboard.up(key)
    await settle(page, 2500)
    const frames: any[] = await z(page, 'stopRecord'), bare = await page.evaluate(() => { const w = (window as any).zz.bare; w.on = false; return [w.frames, w.last] })
    log({ kind: 'lazy', engine: test.info().project.name, scene: 'pic', what, key, delay, bare, asked: [before, asked], frames: frames.map(f => [f[0], f[1], f[3], f[5]?.id]), errors: errors.slice(0, 2) })
})
