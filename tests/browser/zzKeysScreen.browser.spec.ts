import { test } from '@playwright/test'
import { log, measure, openPage, rows, settle, touchEnd, z } from './zzLib'
// One key in the middle of a chat at rest, in the bare list and in the whole screen, whose scroll handler asks the list where it is.
for (const screen of [false, true]) for (const from of ['scrolled', 'end']) for (const key of ['PageUp', 'Shift+Space', 'PageDown', 'Home', 'End']) for (const turn of [1, 2, 3]) test(`keysscreen ${screen} ${from} ${key} ${turn}`, async ({ page, browserName }) => {
    const errors = await openPage(page, { a: rows(60, i => 80 + (i * 97 + turn * 31) % 400).map(row => ({ ...row, kind: 'text' })), b: rows(30, () => 150, 'b') }, 'a', { screen } as any)
    if (screen) await z(page, 'header', 80)
    await touchEnd(page); await settle(page, 600); await page.mouse.move(400, 400)
    if (from === 'scrolled') for (let i = 0; i < 6; i++) { await page.mouse.wheel(0, -400); await page.waitForTimeout(60) }
    await settle(page, 1500); await page.mouse.click(400, 400); await settle(page, 2500)
    const m = await measure(page), pending = (await z(page, 'pending')).length
    await page.evaluate(() => {
        const w = window as any, list = w.zz.list as HTMLElement, start = performance.now(), d = Object.getOwnPropertyDescriptor(Element.prototype, 'scrollTop')!; w.__writes = []; w.__log = []
        const where = () => (new Error().stack ?? '').split('\n').slice(2, 7).map(line => line.trim().replace(/https?:\/\/[^/]+\//, '').slice(0, 60)).join(' < ')
        Object.defineProperty(list, 'scrollTop', { configurable: true, get() { return d.get!.call(this) }, set(v) { w.__writes.push([Math.round(performance.now() - start), 'set', d.get!.call(this), v, where()]); d.set!.call(this, v) } })
        for (const name of ['scrollTo', 'scrollBy', 'scroll']) { const f = (Element.prototype as any)[name]; (list as any)[name] = function (...a: any[]) { w.__writes.push([Math.round(performance.now() - start), name, d.get!.call(this), JSON.stringify(a), where()]); return f.apply(this, a) } }
        new MutationObserver(changes => { for (const c of changes) w.__writes.push([Math.round(performance.now() - start), 'dom', c.type, c.attributeName ?? `+${c.addedNodes.length} -${c.removedNodes.length}`, (c.target as HTMLElement).dataset?.zzId ?? (c.target as HTMLElement).className?.slice?.(0, 40) ?? c.target.nodeName]) }).observe(list, { childList: true, subtree: true, attributes: true })
    })
    await z(page, 'record'); await page.keyboard.press(key); await page.waitForTimeout(1500)
    const frames: any[] = await z(page, 'stopRecord')
    const path = frames.map(f => [f[0], f[1]]).filter((f, i, all) => !i || f[1] !== all[i - 1][1])
    log({ scene: 'keysscreen', engine: browserName, screen, start: from, key, turn, pending, height: await page.evaluate(() => (window as any).zz.list.clientHeight), from: Math.round(m.scrollTop), moved: Math.round((await measure(page)).scrollTop - m.scrollTop), path: path.slice(0, 30), errors: errors.slice(0, 2),
        traced: await page.evaluate(() => ((window as any).__log ?? []).slice(0, 80)), writes: await page.evaluate(() => (window as any).__writes.slice(0, 80)) })
})
