import { test } from '@playwright/test'
import { settle, z } from './zzLib'
import { at } from './zzNewLib'
import { flat, openHtml } from './zzcLib'
import { left, say } from './zzdLib'
const note = say('heavy'), N = 60
const words = 'he said that the light in the hall was still on and nobody had been there since noon'.split(' ')
const markup = (count: number) => { let out = '', made = 0, i = 0
    while (made < count) { out += '<p>'; made++; for (let k = 0; k < 6 && made < count; k++, i++) { out += `<span class="q${i % 12}"><mark class="k"><em>${words[i % words.length]}</em> ${words[(i * 7) % words.length]}</mark></span> `; made += 3 } out += '</p>' }
    return out }
const css = Array.from({ length: 120 }, (_, i) => `.zz-card .q${i % 12} .k${i ? `:not(.n${i})` : ''}{padding:${i % 3}px}`).join('\n') + Array.from({ length: 12 }, (_, i) => `.q${i}{color:hsl(${i * 30} 60% 60%)}`).join('\n') + '.k{background:none;color:inherit}'
// Long messages come into view while a key or the scrollbar holds them: how smooth is it, and how long after the key is up are they shown?
for (const wrap of ['', 'tabindex="0"']) for (const move of ['PageUp', 'scrollbar', 'wheel', 'jump', 'open']) test(`heavy ${wrap} ${move}`, async ({ page, browserName }) => {
    const cdp = browserName === 'chromium' ? await page.context().newCDPSession(page) : null
    await cdp?.send('Performance.enable')
    const get = async () => cdp ? Object.fromEntries((await cdp.send('Performance.getMetrics')).metrics.map((m: any) => [m.name, m.value])) as any : {}
    const runs: any[] = []
    for (let round = 0; round < 4; round++) {
        await openHtml(page, flat(N, Object.fromEntries(Array.from({ length: N - 6 }, (_, i) => [i, { kind: 'html', ms: `x${i % 5}` }]))), Object.fromEntries([0, 1, 2, 3, 4].map(i => [`x${i}`, `<div class="zz-card" ${wrap}>${markup(2400 + i * 200)}</div>`])), css, { first: move === 'open' ? 'b' : 'a' })
        if (move !== 'open') { await page.mouse.click(700, 300); await settle(page, 700) }
        const a = await get()
        await page.evaluate(() => { const zz = (window as any).zz, w = zz.watch = { on: true, gaps: [] as number[] }; let last = performance.now(); const f = (now: number) => { if (!w.on) return; w.gaps.push(Math.round(now - last)); last = now; requestAnimationFrame(f) }; requestAnimationFrame(f) })
        if (move === 'scrollbar') await page.evaluate(() => (window as any).zz.list.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerType: 'mouse' })))
        if (move === 'jump') await z(page, 'jump', 'to', 20)
        else if (move === 'open') await z(page, 'switchTo', 'a')
        else for (let i = 0; i < 14; i++) { if (move === 'PageUp') await page.keyboard.down('PageUp'); else if (move === 'wheel') await page.mouse.wheel(0, -500); else await page.evaluate(() => { (window as any).zz.list.scrollTop -= 500 }); await page.waitForTimeout(40) }
        const held = await left(page)
        const shown = await page.evaluate(async (move: string) => { const t = performance.now()
            const seen = () => { const list = (window as any).zz.list as HTMLElement, box = list.getBoundingClientRect(); return ![...list.querySelectorAll<HTMLElement>('[data-chat-height-pending]')].some(r => { const b = r.getBoundingClientRect(); return b.bottom > box.top && b.top < box.bottom }) }
            if (move === 'scrollbar') window.dispatchEvent(new PointerEvent('pointerup')); else if (move === 'PageUp') window.dispatchEvent(new KeyboardEvent('keyup', { key: 'PageUp' }))
            while (!seen() || performance.now() - t < 60) await new Promise(done => requestAnimationFrame(() => setTimeout(done))); return Math.round(performance.now() - t) }, move)
        if (move === 'PageUp') await page.keyboard.up('PageUp')
        await settle(page, 1200)
        const b = await get(), gaps: number[] = await page.evaluate(() => { const w = (window as any).zz.watch; w.on = false; return w.gaps })
        const D = ['RecalcStyleDuration', 'LayoutDuration', 'ScriptDuration', 'TaskDuration']
        runs.push({ held: [held.pending, held.inert], shown, worst: Math.max(...gaps), long: gaps.filter(g => g > 50).length, sum: gaps.filter(g => g > 50).reduce((x, y) => x + y, 0), ...Object.fromEntries(cdp ? D.map(k => [k.replace('Duration', ''), Math.round((b[k] - a[k]) * 1000)]) : []), top: (await at(page)).top, left: await left(page) })
    }
    note('heavy', { wrap, move, runs })
})
// Pictures, frames and films in a message that stands in a box a key can reach, in the real list.
const svg = '<svg xmlns="http://www.w3.org/2000/svg" width="300" height="400"><rect width="300" height="400" fill="red"/></svg>'
const PART: Record<string, (n: number) => string> = { lazy: n => `<img loading="lazy" src="/zzimg-${n}.svg" onload="this.dataset.done=1">`, frame: n => `<iframe style="height:200px" src="/zzframe-${n}" onload="this.dataset.done=1"></iframe>`, 'lazy frame': n => `<iframe loading="lazy" style="height:200px" src="/zzframe-${n}" onload="this.dataset.done=1"></iframe>`,
    low: n => `<div style="height:330px">text</div><img loading="lazy" src="/zzimg-${n}.svg" onload="this.dataset.done=1">` }
for (const wrap of ['', '<div tabindex="0">', '<button>']) for (const part of Object.keys(PART)) for (const move of ['opened', 'PageUp held', 'jump']) test(`inside ${wrap} ${part} ${move}`, async ({ page }) => {
    const asked: Record<string, number> = {}
    const count = (url: string) => { const k = url.split('/').pop()!; asked[k] = (asked[k] ?? 0) + 1 }
    await page.route('**/zzimg*', async route => { count(route.request().url()); await new Promise(done => setTimeout(done, 60)); await route.fulfill({ contentType: 'image/svg+xml', body: svg, headers: { 'cache-control': 'no-store' } }) })
    await page.route('**/zzframe*', async route => { count(route.request().url()); await new Promise(done => setTimeout(done, 60)); await route.fulfill({ contentType: 'text/html', body: '<p>frame</p>', headers: { 'cache-control': 'no-store' } }) })
    const M = 70, special = Object.fromEntries(Array.from({ length: M - 3 }, (_, i) => [i, i % 2 ? {} : { kind: 'html', ms: `x${i}` }]))
    const errors = await openHtml(page, flat(M, special), Object.fromEntries(Object.keys(special).map(i => [`x${i}`, `${wrap}${PART[part](Number(i))}${wrap ? `</${wrap.match(/^<(\w+)/)![1]}>` : ''}`])), '', { first: move === 'opened' ? 'b' : 'a' })
    if (move !== 'opened') { await page.mouse.click(700, 300); await settle(page, 900) }
    await page.evaluate(() => { const zz = (window as any).zz, w = zz.watch = { on: true, frames: 0, bare: 0, moves: [] as number[] }; let last: any = null
        const f = () => { if (!w.on) return; w.frames++; const box = zz.list.getBoundingClientRect(); let bare = false
            for (const e of zz.list.querySelectorAll('img, iframe')) { const row = e.closest('.chat-message-container'); if (row.dataset.chatHeightPending || e.dataset.done) continue; const r = e.getBoundingClientRect(); if (r.bottom > box.top && r.top < box.bottom) bare = true }
            if (bare) w.bare++
            const now = zz.reading(), top = Math.round(zz.list.scrollTop)
            if (last) { const is = zz.whereIs({ id: last.id, para: null }); if (is !== null && top === last.top && Math.abs(is - last.at) > 2) w.moves.push(Math.round(is - last.at)) }
            last = now ? { id: now.id, at: zz.whereIs({ id: now.id, para: null }), top } : null; requestAnimationFrame(f) }
        requestAnimationFrame(f) })
    if (move === 'opened') await z(page, 'switchTo', 'a')
    if (move === 'jump') await z(page, 'jump', 'to', 30)
    if (move === 'PageUp held') { for (let i = 0; i < 25; i++) { await page.keyboard.down('PageUp'); await page.waitForTimeout(33) } await page.keyboard.up('PageUp') }
    await settle(page, 1600)
    const watch = await page.evaluate(() => { const w = (window as any).zz.watch; w.on = false; return w })
    note('inside', { wrap, part, move, watch, asked: Object.keys(asked).length, twice: Object.entries(asked).filter(([, n]) => n > 1), top: (await at(page)).top, left: await left(page), errors: errors.slice(0, 2) })
})
