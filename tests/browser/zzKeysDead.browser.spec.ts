import { test } from '@playwright/test'
import { log, measure, openPage, rows, settle, touchEnd, z } from './zzLib'
// Page Down or Page Up again and again after a click on a message, or on a place that stays. Rows are drawn at once. Then another click.
for (const where of ['message', 'composer']) for (const key of ['PageUp', 'PageDown']) for (const turn of [1, 2]) test(`keysdead ${where} ${key} ${turn}`, async ({ page, browserName }) => {
    const errors = await openPage(page, { a: rows(120, i => 80 + (i * 97 + turn * 31) % 400).map(row => ({ ...row, kind: 'text' })), b: rows(30, () => 150, 'b') }, 'a')
    await touchEnd(page); await settle(page, 600)
    const top = async () => Math.round((await measure(page)).scrollTop), clicked = async () => page.evaluate(() => !!(window as any).__pressed?.isConnected)
    await page.evaluate(() => window.addEventListener('mousedown', event => { (window as any).__pressed = event.target }, true))
    if (where === 'composer') await page.evaluate(() => { const box = (window as any).zz.list.querySelector('[data-zz-composer]') as HTMLElement; box.style.height = '200px' })
    if (where === 'composer') { const box = await page.evaluate(() => { const r = (window as any).zz.list.querySelector('[data-zz-composer]')!.getBoundingClientRect(); return [r.left + 20, r.top + 100] }); await page.mouse.click(box[0], box[1]) }
    if (key === 'PageDown') { await z(page, 'jump', 'to', 5); await settle(page, 1500) }
    if (where === 'message') await page.mouse.click(400, 300)
    const tops = [await top()], there = [await clicked()]
    for (let i = 0; i < 24; i++) { await page.keyboard.press(key); await page.waitForTimeout(450); tops.push(await top()); there.push(await clicked()) }
    if (where === 'message') await page.mouse.click(400, 300)
    const before = await top(); await page.keyboard.press(key); await page.waitForTimeout(700)
    log({ scene: 'keysdead', engine: browserName, where, key, turn, tops, gone: there.indexOf(false), afterClick: await top() - before, errors: errors.slice(0, 2) })
})
