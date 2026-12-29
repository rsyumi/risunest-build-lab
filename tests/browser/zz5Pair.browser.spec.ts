import { test, type Page } from '@playwright/test'
import { openPage, rng, settle, z } from './zzLib'
import { at, many, note, other, shift, up } from './zzNewLib'
// Two or three things that a person does one after another in a chat, at the end or further up, with the pauses of a person.
const wait = (page: Page, ms: number) => page.waitForTimeout(ms)
type Do = (page: Page, int: (a: number, b: number) => number, way: string) => Promise<any>
const begin = (page: Page, way: string) => way === 'whole' ? z(page, 'promote') : null
async function end(page: Page, way: string) { await z(page, 'streaming', false); await z(page, 'save'); if (way === 'whole') { await wait(page, 300); await z(page, 'demote') } }
let made = 0
async function reply(page: Page, to: number, late: number) {
    const id = `r${made++}`
    await z(page, 'beginReply', id); await wait(page, 60); await z(page, 'stream', id, 48, to, 24, 30)
    if (late) await z(page, 'last', id, to + late, 'late', 400)
}
const DO: Record<string, Do> = {
    'send and reply': async (page, int, way) => { await begin(page, way); await z(page, 'put', await z(page, 'shown'), 0, [{ id: `u${made++}`, height: int(50, 200), role: 'user', kind: 'text' }]); await z(page, 'save'); await wait(page, 250); await reply(page, int(200, 1300), int(0, 1) * 300); await end(page, way) },
    reroll: async (page, int, way) => { await begin(page, way); await z(page, 'put', await z(page, 'shown') - 1, 1, []); await z(page, 'save'); await wait(page, 250); await reply(page, int(100, 1300), int(0, 1) * 300); await end(page, way) },
    swipe: async (page, int, way) => { await begin(page, way); await z(page, 'put', await z(page, 'shown') - 1, 1, [{ id: `s${made++}`, height: int(80, 1200), kind: ['text', 'late', 'slow'][int(0, 2)], ms: int(100, 600) }]); await end(page, way) },
    'edit the last': async page => { const n = await z(page, 'shown'); await z(page, 'put', n - 1, 1, [{ id: await z(page, 'lastShown'), height: 333, kind: 'text' }]); await z(page, 'save') },
    'remove the last': async page => { await z(page, 'put', await z(page, 'shown') - 1, 1, []); await z(page, 'save') },
    'remove two': async page => { await z(page, 'put', await z(page, 'shown') - 2, 2, []); await z(page, 'save') },
    'edit an early one': async (page, int) => { const i = int(3, 12); await z(page, 'put', i, 1, [{ id: `m${i}`, height: int(60, 600), kind: 'text' }]); await z(page, 'save') },
    'a thought opens in the last': async (page, int) => { await z(page, 'toggle', await z(page, 'lastShown'), int(200, 900)); await wait(page, 900) },
    'a thought opens and closes in the last': async (page, int) => { const id = await z(page, 'lastShown'); await z(page, 'toggle', id, int(200, 900)); await wait(page, 700); await z(page, 'toggle', id, null) },
    'settings and back': async page => { await z(page, 'closeScreen'); await wait(page, 700); await z(page, 'openScreen'); await wait(page, 900) },
    'another chat and back': async page => { await z(page, 'switchTo', 'b'); await wait(page, 700); await z(page, 'switchTo', 'a'); await wait(page, 900) },
    'keyboard opens and closes': async page => { await page.setViewportSize({ width: 800, height: 380 }); await wait(page, 900); await page.setViewportSize({ width: 800, height: 700 }); await wait(page, 300) },
    'writes four lines': async page => { await z(page, 'composer', 140); await wait(page, 500); await z(page, 'composer', 44) },
    'picture comes above': async (page, int) => { await page.evaluate(h => { const box = window.zz.list.getBoundingClientRect(), over = ([...window.zz.list.querySelectorAll('[data-zz-id]')] as HTMLElement[]).filter(e => e.getClientRects().length && e.getBoundingClientRect().bottom < box.top - 5).sort((a, b) => b.getBoundingClientRect().top - a.getBoundingClientRect().top)[0]; if (over) window.zz.toggle(over.dataset.zzId, h) }, int(200, 800)) },
    'scrolls up': async (page, int) => { await page.mouse.wheel(0, -int(1, 8) * 120) },
    'scrolls to the end': async page => { await page.mouse.wheel(0, 9000) },
    'goes to the end': async page => { await z(page, 'jump', 'latest') },
}
const names = Object.keys(DO)
for (const place of ['opened', '0', '10', '60', '700', '3000']) for (let seed = 1; seed <= Number(process.env.ZZ_N ?? 50); seed++) test(`pair ${place} ${seed}`, async ({ page }) => {
    const next = rng(seed * 104729 + (place === 'opened' ? 77 : Number(place)) * 31), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1))
    const auto = next() < 0.6, way = next() < 0.5 ? 'paged' : 'whole'
    const errors = await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, paged: true, db: { autoScrollToNewMessage: auto } })
    await page.mouse.move(400, 300)
    if (place !== 'opened') await up(page, Number(place))
    const steps: any[] = []
    for (let i = 0; i < 3; i++) {
        const name = names[int(0, names.length - 1)], before = { ...await at(page), below: await z(page, 'below') }
        await z(page, 'record')
        await DO[name](page, int, way); await settle(page, 1100)
        const frames: any[] = await z(page, 'stopRecord'), id = before.reading?.id
        const way2 = frames.map(f => f[3].find((r: any) => r[0] === id)?.[1]).map(y => y === undefined ? null : Math.round(y - before.reading.top))
        steps.push({ name, before, after: { ...await at(page), below: await z(page, 'below') }, moved: await shift(page, before), most: Math.max(0, ...way2.filter(y => y !== null).map(y => Math.abs(y as number))), gone: way2.filter(y => y === null).length })
    }
    note('pair', { place, seed, auto, way, steps, errors: errors.slice(0, 2) })
})
