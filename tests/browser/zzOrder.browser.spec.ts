import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// The text of each row is prepared apart, as in the product: rows are drawn in several frames and in either order.
const path = (frames: any[]) => frames.map(f => [f[0], f[1], f[2], ...f[3].slice(-4).map((r: any) => r.join(':'))]).filter((f, i, all) => !i || f.slice(1).join() !== all[i - 1].slice(1).join()).slice(0, 14)
const DO: Record<string, { by: number; auto?: boolean; act: (page: any) => Promise<any> }> = {}
const shut = async (page: any) => { await z(page, 'closeScreen'); await page.waitForTimeout(400); await z(page, 'openScreen') }
const chat = async (page: any) => { await z(page, 'switchTo', 'b'); await settle(page, 400); await z(page, 'switchTo', 'a') }
for (const by of [0, 700]) { DO[`settings ${by}`] = { by, act: shut }; DO[`chat ${by}`] = { by, act: chat } }
DO['from afar to the bottom'] = { by: 0, act: async page => { await z(page, 'jump', 'to', 5); await settle(page, 700); await z(page, 'jump', 'bottom') } }
DO['from afar to the latest'] = { by: 0, act: async page => { await z(page, 'jump', 'to', 5); await settle(page, 700); await z(page, 'jump', 'latest') } }
DO['from afar, End'] = { by: 0, act: async page => { await z(page, 'jump', 'to', 5); await settle(page, 700); await page.mouse.click(400, 300); await page.keyboard.press('End') } }
DO['jump to 20'] = { by: 0, act: page => z(page, 'jump', 'to', 20) }
for (const auto of [true, false]) for (const [name, act] of Object.entries({
    'append 1100': (page: any) => z(page, 'append', [{ id: 'n', height: 1100, kind: 'text' }]),
    'swipe 1100': (page: any) => z(page, 'replace', 59, { id: 'n', height: 1100, kind: 'text' }),
    'remove last': (page: any) => z(page, 'remove', 59),
    'reply ends': async (page: any) => { await z(page, 'startLive', 'r', 30); await z(page, 'eachGrow', 30, 900, 30, 20); await z(page, 'finishLive', 900, 'text', 0, 200) },
})) for (const by of auto ? [0] : [0, 700]) DO[`${name} ${auto ? 'auto' : 'still'} ${by}`] = { by, auto, act }
const heights = (tall: boolean) => (i: number) => tall && i > 55 ? [700, 900, 500, 1800][i - 56] : 80 + (i * 97) % 400
const SHORT = new Set(['settings 0', 'chat 0', 'from afar to the bottom', 'from afar to the latest', 'append 1100 auto 0', 'append 1100 still 0', 'swipe 1100 still 0', 'remove last still 0', 'reply ends auto 0', 'reply ends still 0'])
for (const tall of [false, true]) for (const mode of ['last late', 'last first', 'upwards', 'random']) for (const kind of ['text', 'late']) for (const what of Object.keys(DO)) if (!tall || SHORT.has(what)) test(`order ${tall ? 'tall' : 'short'} ${mode} ${kind} ${what}`, async ({ page }) => {
    const { by, auto = true, act } = DO[what]
    const errors = await openPage(page, { a: many(60, kind, 120, heights(tall)), b: other }, 'a', { screen: true, db: { autoScrollToNewMessage: auto }, order: { mode, seed: 7, spread: 120 } })
    await settle(page, 900)
    const opened = await at(page)
    await up(page, by); await settle(page, 600)
    const before = await at(page)
    if (!what.startsWith('settings')) await z(page, 'record')
    await act(page)
    if (what.startsWith('settings')) await z(page, 'record')
    await settle(page, 2600)
    const frames: any[] = await z(page, 'stopRecord')
    const after = await at(page), moved = await shift(page, before), to20 = what === 'jump to 20' ? await z(page, 'whereIs', { id: 'm20', para: null }) : null
    note('order', { tall, mode, rows: kind, what, opened: opened.top, before, after, moved, to20, path: path(frames), errors: errors.slice(0, 2) })
})

for (let seed = 1; seed <= 20; seed++) for (const kind of ['text', 'late']) for (const what of ['settings 700', 'chat 700']) test(`again ${seed} ${kind} ${what}`, async ({ page }) => {
    const errors = await openPage(page, { a: many(60, kind), b: other }, 'a', { screen: true, order: { mode: 'random', seed, spread: 120 } })
    await settle(page, 900)
    await up(page, 700); await settle(page, 600)
    const before = await at(page)
    if (!what.startsWith('settings')) await z(page, 'record')
    await DO[what].act(page)
    if (what.startsWith('settings')) await z(page, 'record')
    await settle(page, 2000)
    const frames: any[] = await z(page, 'stopRecord')
    note('again', { seed, rows: kind, what, before, after: await at(page), moved: await shift(page, before), path: path(frames), errors: errors.slice(0, 2) })
})
