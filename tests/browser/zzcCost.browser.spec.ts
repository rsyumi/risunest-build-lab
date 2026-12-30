import { test } from '@playwright/test'
import { log } from './zzLib'
import { flat, openHtml, settle, z } from './zzcLib'
const words = 'he said that the light in the hall was still on and nobody had been there since noon'.split(' ')
/** Markup with about `count` elements, nested as that of a card whose rules mark speech and thoughts. */
const markup = (count: number) => {
    let out = '', made = 0, i = 0
    while (made < count) {
        out += '<p>'; made++
        for (let k = 0; k < 6 && made < count; k++, i++) { out += `<span class="q${i % 12}"><mark class="k"><em>${words[i % words.length]}</em> ${words[(i * 7) % words.length]}</mark></span> `; made += 3 }
        out += '</p>'
    }
    return out
}
const css = Array.from({ length: 120 }, (_, i) => `.zz-card .q${i % 12} .k${i ? `:not(.n${i})` : ''}{padding:${i % 3}px}`).join('\n') + Array.from({ length: 12 }, (_, i) => `.q${i}{color:hsl(${i * 30} 60% 60%)}`).join('\n') + '.k{background:none;color:inherit}'
const BIG = 31000
const CHAT: Record<string, () => [any[], Record<string, string>]> = {
    'long message': () => [flat(20, { 19: { kind: 'html', ms: 'x' } }), { x: `<div class="zz-card">${markup(BIG)}</div>` }],
    'long message, one auto box': () => [flat(20, { 19: { kind: 'html', ms: 'x' } }), { x: `<div class="zz-card">${markup(BIG)}</div><section style="content-visibility:auto">${markup(50)}</section>` }],
    'closed details': () => [flat(20, { 19: { kind: 'html', ms: 'x' } }), { x: `<div class="zz-card"><details><summary>more</summary>${markup(BIG)}</details>${markup(300)}</div>` }],
    'hidden panels': () => [flat(20, { 19: { kind: 'html', ms: 'x' } }), { x: `<div class="zz-card"><div style="display:none">${markup(BIG)}</div>${markup(300)}</div>` }],
    ordinary: () => [flat(80, Object.fromEntries(Array.from({ length: 80 }, (_, i) => [i, { kind: 'html', ms: 'x' }]))), { x: `<div class="zz-card">${markup(90)}</div>` }],
    '8,000 characters': () => [flat(20, { 19: { kind: 'html', ms: 'x' } }), { x: `<div class="zz-card">${markup(6200)}</div>` }],
}
for (const rate of [1, 4, 6]) for (const chat of Object.keys(CHAT)) test(`cost ${rate} ${chat}`, async ({ page, browserName }) => {
    test.skip(browserName !== 'chromium' && rate > 1)
    const cdp = browserName === 'chromium' ? await page.context().newCDPSession(page) : null
    await cdp?.send('Performance.enable')
    const get = async () => cdp ? Object.fromEntries((await cdp.send('Performance.getMetrics')).metrics.map((m: any) => [m.name, m.value])) as any : {}
    const [rows, htmls] = CHAT[chat]()
    await openHtml(page, rows, htmls, css, { first: 'b' })
    await cdp?.send('Emulation.setCPUThrottlingRate', { rate })
    const until = (what: string, arg: any) => page.evaluate(async ([what, arg]: any) => {
        const zz = window.zz as any, list = () => zz.list as HTMLElement, frame = () => new Promise(done => requestAnimationFrame(() => setTimeout(done)))
        const busy = () => list().querySelector('[data-chat-height-pending], [data-chat-measuring-content], [data-chat-mount-pending]')
        const t = performance.now()
        if (what === 'open') zz.switchTo(arg); else list().style.width = `${arg}px`
        await frame(); await frame()
        while (busy() || (what === 'open' && !list().querySelector(arg === 'a' ? '.zz-card' : '[data-zz-id^="b"]'))) await frame()
        const ms = performance.now() - t
        for (let i = 0; i < 6; i++) await frame()
        return Math.round(ms * 10) / 10
    }, [what, arg] as any)
    const D = ['RecalcStyleDuration', 'LayoutDuration', 'ScriptDuration', 'TaskDuration', 'RecalcStyleCount']
    const sample = async (what: string, arg: any) => { const a = await get(), ms = await until(what, arg), b = await get(); return { ms, ...Object.fromEntries(D.map(k => [k.replace('Duration', ''), k.endsWith('Count') ? b[k] - a[k] : Math.round((b[k] - a[k]) * 10000) / 10])) } }
    await until('open', 'a'); await until('open', 'b')
    const open: any[] = [], width: any[] = []
    for (let i = 0; i < (rate > 1 ? 4 : 7); i++) { open.push(await sample('open', 'a')); if (i < (rate > 1 ? 3 : 6)) await until('open', 'b') }
    for (let i = 0; i < (rate > 1 ? 4 : 6); i++) width.push(await sample('width', i % 2 ? 800 : 740))
    // The walks alone, on styles that are up to date.
    const walks = await page.evaluate(() => {
        const zz = window.zz as any, rows = [...document.querySelectorAll<HTMLElement>('.chat-message-container')], out: any = { rows: rows.length, elements: rows.reduce((n, r) => n + r.querySelectorAll('*').length, 0) }
        const time = (f: () => void) => { const t = performance.now(); f(); return Math.round((performance.now() - t) * 10) / 10 }
        getComputedStyle(rows[0]).color
        if (zz.visibility.measureAutoContent) {
            out.measure = [0, 1, 2].map(() => { const ms = time(() => zz.visibility.measureAutoContent(rows)); for (const row of rows) zz.visibility.finishContentMeasurement(row); getComputedStyle(rows[0]).color; return ms })
        }
        out.skipped = [0, 1, 2].map(() => time(() => rows.forEach(row => zz.visibility.hasSkippedAutoContent(row))))
        return out
    })
    log({ kind: 'cost', engine: test.info().project.name, scene: 'cost', rate, chat, open, width, walks })
})
