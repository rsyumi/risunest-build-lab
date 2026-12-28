import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { many, note, up } from './zzNewLib'
// The work of a frame while a reply is written.
for (const round of [1, 2, 3]) for (const n of [200, 5000]) for (const by of [0, 900]) for (const what of ['live', 'commits']) test(`cost ${round} ${n} ${by} ${what}`, async ({ page, browserName }) => {
    await page.addInitScript(() => {
        const count: any = (window as any).zzCount = { rects: 0, scrolls: 0 }
        const own = Element.prototype.getBoundingClientRect
        Element.prototype.getBoundingClientRect = function () { count.rects++; return own.call(this) }
        for (const name of ['scrollBy', 'scrollTo'] as const) { const scroll = Element.prototype[name] as any; (Element.prototype as any)[name] = function (...args: any[]) { count.scrolls++; return scroll.apply(this, args) } }
    })
    await openPage(page, { a: many(n, 'text') }, 'a')
    await up(page, by)
    if (what === 'live') { await z(page, 'startLive', 'r', 30); await page.waitForTimeout(1200) }
    const cdp = browserName === 'chromium' ? await page.context().newCDPSession(page) : null
    if (cdp) await cdp.send('Performance.enable')
    const metrics = async () => cdp ? Object.fromEntries((await cdp.send('Performance.getMetrics')).metrics.map(m => [m.name, m.value])) : {}
    const a = await metrics(), counted = await page.evaluate(() => ({ ...(window as any).zzCount }))
    const frames = await page.evaluate(async what => {
        let frames = 0, on = true, worst = 0, last = performance.now()
        const start = last
        const tick = (now: number) => { frames++; worst = Math.max(worst, now - last); last = now; if (on) requestAnimationFrame(tick) }
        requestAnimationFrame(tick)
        if (what === 'live') await window.zz.eachGrow(40, 3040, 20, 30)
        else await window.zz.storm(60, 5000)
        on = false
        return { frames, ms: Math.round(performance.now() - start), worst: Math.round(worst) }
    }, what)
    const b = await metrics(), after = await page.evaluate(() => ({ ...(window as any).zzCount }))
    const d = (name: string) => cdp ? Math.round((b[name] - a[name]) * 1000) : null
    note('cost', { round, n, by, what, ...frames, rects: after.rects - counted.rects, scrolls: after.scrolls - counted.scrolls, script: d('ScriptDuration'), layout: d('LayoutDuration'), style: d('RecalcStyleDuration'), task: d('TaskDuration'), layouts: cdp ? b.LayoutCount - a.LayoutCount : null })
})
