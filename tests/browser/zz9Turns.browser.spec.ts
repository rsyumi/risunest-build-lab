import { test } from '@playwright/test'
import { openPage, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
import { add, begin, finish, iphone, mark, removeLast, write } from './zz9Lib'
// Several replies one after another (a group, or a reply that is stopped, dropped or taken again), and messages that sync or a script brings.
type Do = (page: any) => Promise<any>
const wait = (ms: number): Do => page => page.waitForTimeout(ms), wheel = (by: number): Do => async page => { await page.mouse.wheel(0, by); await page.waitForTimeout(500) }
const reply = (id: string, to: number): Do => async page => { await begin(page, id); await write(page, id, 48, to); await finish(page, id, to) }
const rows = (...list: [string, string, number][]): Do => page => page.evaluate(async (list: any) => { const zz = window.zz as any, made = list.map(([id, role, height]: any) => ({ id, role, height, kind: 'text' })); if (zz.put) { zz.put(zz.shown(), 0, made); await zz.save() } else zz.append(made) }, list)
const plans: Record<string, Do[]> = {
    'group, soon': [reply('r', 300), reply('s', 480)], 'group, later': [reply('r', 300), wait(1500), reply('s', 480)],
    'group, reader leaves in the first': [async page => { await begin(page, 'r'); const w = write(page, 'r', 48, 700); await page.waitForTimeout(400); await page.mouse.wheel(0, -200); await w; await finish(page, 'r', 700) }, wait(300), reply('s', 480)],
    'group, reader leaves between': [reply('r', 300), wait(200), wheel(-120), reply('s', 480)],
    'group, reader leaves and comes back': [reply('r', 300), wheel(-300), wheel(900), reply('s', 480)],
    'finished group': [rows(['r', 'char', 300]), wait(1200), rows(['s', 'char', 480]), wait(1200)],
    'finished, then live': [rows(['r', 'char', 300]), wait(200), reply('s', 480)],
    'finished, then live, later': [rows(['r', 'char', 300]), wait(1500), reply('s', 480)],
    'taken again three times': [reply('r', 700), removeLast, wait(200), reply('s', 480), removeLast, wait(200), reply('t', 900)],
    'reader above, taken again twice': [reply('r', 700), wheel(-120), removeLast, wait(300), reply('s', 480), removeLast, wait(300), reply('t', 900)],
    'last message deleted': [removeLast, wait(700), rows(['r', 'char', 300]), wait(1000)],
    'own deleted': [removeLast, removeLast, wait(700), reply('r', 480)],
    'sync: a reply': [rows(['r', 'char', 480])], 'sync: own and reply': [rows(['x', 'user', 60], ['r', 'char', 480])], 'sync: reply and own': [rows(['r', 'char', 480], ['x', 'user', 60])],
    'sync: own': [rows(['x', 'user', 480])], 'sync: six': [rows(['x', 'user', 60], ['r', 'char', 480], ['y', 'user', 60], ['s', 'char', 480], ['v', 'user', 60], ['t', 'char', 480])],
}
function scenes(mode: string) {
    for (const auto of [true, false]) for (const start of ['at the end', 'sent', 'opened', 'up 50', 'up 300']) for (const plan of Object.keys(plans)) test(`turns ${mode} ${auto} ${start} ${plan}`, async ({ page }) => {
        const errors = await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, paged: true, db: { autoScrollToNewMessage: auto } })
        await z(page, 'header', 80); await settle(page)
        if (start !== 'opened') await up(page, start.startsWith('up') ? Number(start.split(' ')[1]) : 0)
        await settle(page, 900)
        if (start === 'sent') { await add(page, { id: 'own', height: 60, role: 'user', kind: 'text' }); await page.waitForTimeout(400) }
        const before = await at(page), marks: any[] = []
        for (const step of plans[plan]) { await step(page); marks.push(await mark(page, before.reading, ['own', 'r', 's', 't', 'x'])) }
        await page.waitForTimeout(1800)
        note('turns', { mode, auto, start, plan, before: { top: before.top, reading: before.reading }, marks, done: await mark(page, before.reading, ['own', 'r', 's', 't', 'x']), moved: await shift(page, before), errors: errors.slice(0, 2) })
    })
}
scenes('page')
if (process.env.ZZ_IOS) test.describe('as iOS', () => { test.use({ userAgent: iphone }); test.skip(({ browserName }) => browserName !== 'webkit'); scenes('ios') })
