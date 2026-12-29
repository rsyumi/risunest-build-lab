import { test } from '@playwright/test'
import { log, measure, openPage, rows, settle, touchEnd, z } from './zzLib'
// Which part of the screen ends the smooth scroll of a key in Chromium?
const VARIANT: Record<string, { screen: boolean, header?: number, style?: string, run?: () => void, mouse?: number[], end?: boolean, drop?: boolean }> = {
    'bare': { screen: false },
    'bare, 620 high': { screen: false, style: '[data-zz-list]{height:620px !important}' },
    'bare, a box at the end': { screen: false, run: () => { const box = document.createElement('div'); box.style.cssText = 'height:60px;flex:none;width:100%'; (window as any).zz.list.prepend(box) } },
    'screen': { screen: true, header: 80 },
    'screen, no header': { screen: true },
    'screen, no box at the end': { screen: true, header: 80, style: '[data-zz-composer]{display:none !important}' },
    'screen, no anchoring': { screen: true, header: 80, style: '[data-zz-list],[data-zz-list] *{overflow-anchor:none !important}' },
    'screen, no scroll handler': { screen: true, header: 80, run: () => { (window as any).zz.list.onscroll = null; (window as any).zz.list.addEventListener('scroll', (e: Event) => e.stopImmediatePropagation(), true) } },
    'screen, opaque list': { screen: true, header: 80, style: '[data-zz-list]{background:#222 !important}' },
    'screen, own layer': { screen: true, header: 80, style: '[data-zz-list]{will-change:transform !important}' },
    'bare, no layout read after': { screen: false, drop: true },
    'screen, layout read after': { screen: true, header: 80, run: () => { const list = (window as any).zz.list; list.addEventListener('scroll', () => { void list.scrollHeight }) } },
    'screen, layout read in a microtask': { screen: true, header: 80, run: () => { const list = (window as any).zz.list; list.addEventListener('scroll', () => queueMicrotask(() => { void list.scrollHeight })) } },
    'screen, layout read in a frame': { screen: true, header: 80, run: () => { const list = (window as any).zz.list; list.addEventListener('scroll', () => requestAnimationFrame(() => { void list.scrollHeight })) } },
    'screen, full height of a block': { screen: true, style: '[data-zz-list]{height:100% !important;flex:none !important} main > div{display:block !important}' },
    'screen, full height in a flex column': { screen: true, style: '[data-zz-list]{height:100% !important;flex:none !important}' },
    'screen, full height that may shrink': { screen: true, header: 80, style: '[data-zz-list]{height:100% !important;flex:0 1 auto !important}' },
    'bare, that grows': { screen: false, style: 'main{display:flex !important;flex-direction:column !important} [data-zz-list]{height:auto !important;min-height:0 !important;flex:1 1 auto !important}' },
    'screen, fixed basis': { screen: true, header: 80, style: '[data-zz-list]{flex:1 1 0px !important}' },
    'screen, pointer outside': { screen: true, header: 80, mouse: [400, 20] },
}
for (const name of Object.keys(VARIANT)) for (const key of ['PageUp', 'Home']) for (const turn of [1, 2, 3]) test(`keyswhy ${name} ${key} ${turn}`, async ({ page, browserName }) => {
    test.skip(browserName !== 'chromium')
    const v = VARIANT[name]
    if (v.drop) await page.addInitScript(() => { const add = EventTarget.prototype.addEventListener; EventTarget.prototype.addEventListener = function (type: string, f: any, ...rest: any[]) { if (type === 'scroll' && /isAtBottom/.test(String(f))) { (window as any).__dropped = true; return } return add.call(this, type, f, ...rest as [any]) } })
    const errors = await openPage(page, { a: rows(60, i => 80 + (i * 97 + turn * 31) % 400).map(row => ({ ...row, kind: 'text' })), b: rows(30, () => 150, 'b') }, 'a', { screen: v.screen } as any)
    if (v.style) await page.addStyleTag({ content: v.style })
    if (v.header) await z(page, 'header', v.header)
    if (v.run) await page.evaluate(v.run)
    await touchEnd(page); await settle(page, 600); await page.mouse.move(400, 400)
    for (let i = 0; i < 6; i++) { await page.mouse.wheel(0, -400); await page.waitForTimeout(60) }
    await settle(page, 1500); await page.mouse.click(400, 400); if (v.mouse) await page.mouse.move(v.mouse[0], v.mouse[1]); await settle(page, 2500)
    const m = await measure(page)
    await page.evaluate(() => { const w = window as any, list = w.zz.list as HTMLElement, start = performance.now(); w.__f = []; w.__go = true
        list.addEventListener('scrollend', () => w.__f.push([Math.round(performance.now() - start), 'scrollend', Math.round(list.scrollTop)]))
        const f = () => { w.__f.push([Math.round(performance.now() - start), Math.round(list.scrollTop), list.scrollHeight, list.clientHeight]); if (w.__go) requestAnimationFrame(f) }; requestAnimationFrame(f) })
    await page.keyboard.press(key); await page.waitForTimeout(1200)
    const frames = await page.evaluate(() => { (window as any).__go = false; return (window as any).__f }) as any[]
    log({ scene: 'keyswhy', engine: browserName, name, key, turn, from: Math.round(m.scrollTop), moved: Math.round((await measure(page)).scrollTop - m.scrollTop), frames: frames.filter((f, i) => !i || f[1] !== frames[i - 1][1] || f[2] !== frames[i - 1][2]).slice(0, 24), errors: errors.slice(0, 2), dropped: await page.evaluate(() => (window as any).__dropped ?? false) })
})
