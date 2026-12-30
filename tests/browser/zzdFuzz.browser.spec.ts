import { test } from '@playwright/test'
import { rng } from './zzLib'
import { excess, flat, openHtml, rowOf, settle, z } from './zzcLib'
import { left, say } from './zzdLib'
const note = say('fuzz'), N = 60, AT = 38
// The same steps with a message whose box the browser may skip, and with one that it never skips. The list has to believe the same height of both.
const cv = 'content-visibility:auto;contain-intrinsic-size:auto 500px;'
const CSS = `.t{line-height:20px;font-size:14px;white-space:pre}.p p{margin:0;height:20px}@media (max-width:760px){.t{line-height:30px}.p p{height:30px}}.cv{${cv}}`
const text = (c: string) => `<article class="t ${c}">${'text\n'.repeat(79)}text</article>`, child = (c: string) => `<article class="p ${c}">${'<p>line</p>'.repeat(80)}</article>`
const sum = '<summary style="height:20px;list-style:none">s</summary>'
const WRAP: Record<string, (body: string) => string> = {
    none: b => b,
    details: b => `<details data-open>${sum}${b}</details>`,
    'nested details': b => `<details data-open>${sum}<details open>${sum}${b}</details></details>`,
    'details in details': b => `<details open>${sum}<details data-open>${sum}${b}</details></details>`,
    'details without a summary': b => `<details data-open>${b}</details>`,
    panel: b => `<div data-panel style="display:none">${b}</div>`,
    'panel in contents': b => `<div style="display:contents"><div data-panel style="display:none"><section>${b}</section></div></div>`,
    'second summary': b => `<details data-open>${sum}<summary style="display:block">${b}</summary></details>`,
    contents: b => `<div style="display:contents">${b}</div>`,
}
const BOX: Record<string, (c: string) => string> = { text, child }
const STEP: Record<string, (page: any, s: { narrow: boolean; again: number }) => Promise<any>> = {
    near: async page => { await z(page, 'jump', 'to', AT) },
    far: async page => { await z(page, 'jump', 'to', AT + 2); for (let i = 0; i < 5; i++) { await page.mouse.wheel(0, 280); await settle(page, 60) } },
    width: async (page, s) => { s.narrow = !s.narrow; await page.setViewportSize({ width: s.narrow ? 700 : 800, height: 700 }) },
    again: async (page, s) => { s.again++; await z(page, 'edit', AT, { id: `m${AT}`, height: 256, role: 'user', kind: 'html', ms: s.again % 2 ? 'y' : 'x' }) },
    open: async page => { await page.evaluate(() => { for (const e of document.querySelectorAll<HTMLElement>('[data-open]')) e.toggleAttribute('open'); for (const e of document.querySelectorAll<HTMLElement>('[data-panel]')) e.style.display = e.style.display === 'none' ? 'block' : 'none' }) },
    'width and open': async (page, s) => { s.narrow = !s.narrow
        await page.evaluate((w: number) => { const row = document.querySelector('[data-open], [data-panel]')?.closest<HTMLElement>('.chat-message-container'); if (row) new MutationObserver((_, o) => { if (!row.dataset.chatMeasuringContent) return; o.disconnect(); for (const e of row.querySelectorAll<HTMLElement>('[data-open]')) e.toggleAttribute('open'); for (const e of row.querySelectorAll<HTMLElement>('[data-panel]')) e.style.display = e.style.display === 'none' ? 'block' : 'none' }).observe(row, { attributes: true }) }, 0)
        await page.setViewportSize({ width: s.narrow ? 700 : 800, height: 700 }) },
    grow: async page => { const now = await page.evaluate((id: string) => (window as any).zz.extra.get(id) ?? 0, `m${AT}`); await z(page, 'toggle', `m${AT}`, now ? null : 700) },
}
const FIXED: Record<string, string[]> = {
    opened: ['open'], 'opened far': ['far', 'open'], 'opened near, left': ['near', 'open', 'far'], 'opened far, new width': ['far', 'open', 'width'], 'new width, opened far': ['far', 'width', 'open'], 'opened in the new width': ['far', 'width and open'],
    'opened near in the new width': ['near', 'width and open', 'far'], 'far, near, grows': ['far', 'near', 'grow'], 'near, width, grows': ['near', 'width', 'grow'], 'near, width, width, grows': ['near', 'width', 'width', 'grow'], 'near, width, far, width, near, grows': ['near', 'width', 'far', 'width', 'near', 'grow'],
    'far, grows': ['far', 'grow'], 'far, again': ['far', 'again'], 'far, width, again': ['far', 'width', 'again'],
}
const seeds: [string, string[]][] = Array.from({ length: Number(process.env.ZZ_SEEDS ?? 14) }, (_, i) => { const r = rng(100 + i), k = Object.keys(STEP); return [`seed ${i}`, Array.from({ length: 5 }, () => k[Math.floor(r() * k.length)])] })
for (const wrap of Object.keys(WRAP)) for (const box of Object.keys(BOX)) for (const [name, steps] of [...Object.entries(FIXED), ...seeds]) test(`fuzz ${wrap} ${box} ${name}`, async ({ page }) => {
    const got: any = {}
    for (const c of ['', 'cv']) {
        await page.setViewportSize({ width: 800, height: 700 })
        const html = WRAP[wrap](BOX[box](c)), errors = await openHtml(page, flat(N, { [AT]: { kind: 'html', ms: 'x' } }), { x: html, y: `${html}<!-- again -->` }, CSS)
        await z(page, 'jump', 'to', AT + 2); await settle(page, 700)
        const s = { narrow: false, again: 0 }, rows: any[] = []
        for (const step of steps) { await STEP[step](page, s); await settle(page, 500); rows.push((await rowOf(page, `m${AT}`))?.h ?? null) }
        await z(page, 'jump', 'latest'); await settle(page, 900)
        got[c || 'plain'] = { rows, gone: await rowOf(page, `m${AT}`) === null, excess: await excess(page, N), left: await left(page), errors: errors.slice(0, 2) }
    }
    note('fuzz', { wrap, box, name, steps, off: got.cv.excess - got.plain.excess, ...got })
})
