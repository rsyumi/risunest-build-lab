import { test } from '@playwright/test'
import { flat, openHtml, settle, z } from './zzcLib'
import { say } from './zzdLib'
import { heavyCss, heavyMarkup } from './zzdHeavy'
// The wheel is turned up by 7,000 px over long messages that are not drawn yet: how far does the reader come, and who moved the list?
const note = say('wheel'), N = 60
for (const count of [300, 1000, 2400]) for (const [steps, step, gap] of [[14, 500, 40], [40, 175, 16], [7, 1000, 150], [5, 100, 100]]) test(`wheel ${count} ${steps}x${step}/${gap}`, async ({ page }) => {
    await openHtml(page, flat(N, Object.fromEntries(Array.from({ length: N - 6 }, (_, i) => [i, { kind: 'html', ms: `x${i % 5}` }]))), Object.fromEntries([0, 1, 2, 3, 4].map(i => [`x${i}`, `<div class="zz-card">${heavyMarkup(count + i * count / 12)}</div>`])), heavyCss, { first: 'a' })
    await page.mouse.click(700, 300); await settle(page, 700)
    await page.evaluate(() => { const list = (window as any).zz.list as HTMLElement, w = (window as any).zz.moves = { t: performance.now(), log: [] as any[], wheels: 0, wheelPx: 0 }
        const at = () => Math.round(performance.now() - w.t)
        for (const name of ['scrollBy', 'scrollTo'] as const) { const real = list[name].bind(list) as any; (list as any)[name] = (o: any) => { const from = Math.round(list.scrollTop); real(o); w.log.push([at(), name, Math.round(o.top), o.behavior ?? '', from, Math.round(list.scrollTop)]) } }
        list.addEventListener('wheel', e => { w.wheels++; w.wheelPx += e.deltaY; w.log.push([at(), 'wheel', Math.round(e.deltaY), '', Math.round(list.scrollTop), 0]) }, { passive: true, capture: true })
        list.addEventListener('scroll', () => w.log.push([at(), 'scroll', 0, '', Math.round(list.scrollTop), list.querySelectorAll('[data-chat-height-pending]').length]), { passive: true, capture: true }) })
    await z(page, 'record')
    for (let i = 0; i < steps; i++) { await page.mouse.wheel(0, -step); await page.waitForTimeout(gap) }
    await settle(page, 3000)
    const frames: any[] = await z(page, 'stopRecord'), moves = await page.evaluate(() => (window as any).zz.moves)
    const first = frames[0]?.[5]?.id, last = frames.at(-1)
    note('wheel', { count, steps, step, gap, asked: steps * step, wheels: moves.wheels, wheelPx: moves.wheelPx, from: first, to: last[5]?.id, top: last[1], rowH: last[3].map((r: any) => r[2]), lastMove: moves.log.at(-1)?.[0], corrections: moves.log.filter((m: any) => m[1] === 'scrollBy' || m[1] === 'scrollTo').length, frames: frames.map(f => [f[0], f[1], f[5]?.id]), log: moves.log.slice(0, 500) })
})
