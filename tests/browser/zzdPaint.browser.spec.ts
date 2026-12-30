import { test } from '@playwright/test'
import { inflateSync } from 'node:zlib'
import { flat, openHtml, settle } from './zzcLib'
import { say } from './zzdLib'
// Is anything of a held message painted or hit by the pointer?
const note = say('paint')
const inks = (png: Buffer) => { let at = 8, w = 0, h = 0, type = 6; const parts: Buffer[] = []
    while (at < png.length) { const n = png.readUInt32BE(at), t = png.toString('latin1', at + 4, at + 8), d = png.subarray(at + 8, at + 8 + n); if (t === 'IHDR') { w = d.readUInt32BE(0); h = d.readUInt32BE(4); type = d[9] } if (t === 'IDAT') parts.push(d); at += n + 12 }
    const raw = inflateSync(Buffer.concat(parts)), bpp = type === 6 ? 4 : 3, line = w * bpp; let prev = Buffer.alloc(line), red = 0, off = 0
    for (let y = 0; y < h; y++) { const f = raw[off++], cur = Buffer.from(raw.subarray(off, off + line)); off += line
        for (let x = 0; x < line; x++) { const a = x >= bpp ? cur[x - bpp] : 0, b = prev[x], c = x >= bpp ? prev[x - bpp] : 0
            if (f === 1) cur[x] += a; else if (f === 2) cur[x] += b; else if (f === 3) cur[x] += (a + b) >> 1; else if (f === 4) { const p = a + b - c, pa = Math.abs(p - a), pb = Math.abs(p - b), pc = Math.abs(p - c); cur[x] += pa <= pb && pa <= pc ? a : pb <= pc ? b : c } }
        for (let x = 0; x < line; x += bpp) if (cur[x] > cur[x + 1] + 24 && cur[x] > cur[x + 2] + 24) red++
        prev = cur }
    return { w, h, red } }
for (const dpr of [1, 1.5, 2]) test(`paint ${dpr}`, async ({ browser }) => {
    const context = await browser.newContext({ deviceScaleFactor: dpr, viewport: { width: 1000, height: 701 } }), page = await context.newPage()
    const N = 60, html = '<div style="background:red;height:700px;width:100%;position:relative"><button style="background:red;visibility:visible!important">b</button><video controls style="background:red;height:60px"></video><div style="position:absolute;inset:-6px;outline:3px solid red"></div></div>'
    const errors = await openHtml(page, flat(N, Object.fromEntries(Array.from({ length: N - 6 }, (_, i) => [i, { kind: 'html', ms: 'x' }]))), { x: html }, '', { first: 'a' })
    await page.evaluate(() => { const list = (window as any).zz.list; list.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerType: 'mouse' })); list.scrollTop = -4000 })
    await page.waitForTimeout(500)
    const held = await page.evaluate(() => { const list = (window as any).zz.list as HTMLElement, box = list.getBoundingClientRect(); const rows = [...list.querySelectorAll<HTMLElement>('[data-chat-height-pending]')], inView = rows.filter(r => { const b = r.getBoundingClientRect(); return b.bottom > box.top && b.top < box.bottom })
        const hits = new Set<string>(); for (let y = box.top + 2; y < box.bottom; y += 7) for (let x = box.left + 2; x < box.right; x += 41) { const e = document.elementFromPoint(x, y); if (e?.closest('[data-chat-height-pending]')) hits.add(e.tagName) }
        return { rows: rows.length, inView: inView.length, clip: inView[0] ? getComputedStyle(inView[0]).clipPath : '', hits: [...hits] } })
    const ink = inks(await page.screenshot())
    await page.evaluate(() => window.dispatchEvent(new PointerEvent('pointerup'))); await settle(page, 700)
    note('paint', { dpr, held, ink, after: inks(await page.screenshot()), errors })
    await context.close()
})
