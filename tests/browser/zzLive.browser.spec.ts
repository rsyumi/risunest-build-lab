import { test, type Page } from '@playwright/test'
import { log, measure, openPage, rows, settle, touchEnd, z } from './zzLib'

// A reply as it is written on main: into the pages of a chat or into the whole chat, which the page takes for it and gives back.
const N = 60, small = { width: 800, height: 380 }, full = { width: 800, height: 700 }
type Mode = 'paged' | 'whole'
async function state(page: Page) {
    const m = await measure(page), id = await z(page, 'lastShown')
    const at = await page.evaluate(id => {
        const row = document.querySelector(`[data-zz-id="${id}"]`), box = window.zz.list.getBoundingClientRect(), r = row?.getBoundingClientRect()
        return r ? [Math.round(r.top - box.top), Math.round(r.bottom - box.bottom)] : null
    }, id)
    return { top: Math.round(m.scrollTop), last: id, at, read: m.read && [m.read.id, Math.round(m.read.top)], rows: m.visible.map((v: any) => [v.id, Math.round(v.top), Math.round(v.h)]), unread: m.unread }
}
const wait = (page: Page, ms: number) => page.waitForTimeout(ms)
async function begin(page: Page, mode: Mode) { if (mode === 'whole') await z(page, 'promote') }
async function end(page: Page, mode: Mode) { await z(page, 'streaming', false); await z(page, 'save'); if (mode === 'whole') { await wait(page, 300); await z(page, 'demote') } }
type Mark = (name: string) => Promise<void>
async function reply(page: Page, id: string, mark: Mark, to = 600, meanwhile?: () => Promise<any>) {
    await z(page, 'beginReply', id); await wait(page, 60)
    // The list goes to a new reply 700 ms after it came.
    await z(page, 'stream', id, 48, 192, 24, 40); await mark('early')
    if (!meanwhile) { await z(page, 'stream', id, 216, to, 24, 40); return }
    await z(page, 'stream', id, 216, to / 2, 24, 40); await meanwhile(); await z(page, 'stream', id, to / 2 + 24, to, 24, 40)
}
const send = async (page: Page, mark: Mark) => { await z(page, 'put', await z(page, 'shown'), 0, [{ id: 'u', height: 60, role: 'user' }]); await z(page, 'save'); await wait(page, 400); await mark('sent') }
const ACTIONS: Record<string, (page: Page, mode: Mode, mark: Mark) => Promise<any>> = {
    send: async (page, mode, mark) => { await begin(page, mode); await send(page, mark); await reply(page, 'r', mark); await settle(page, 150); await mark('written'); await z(page, 'last', 'r', 640); await end(page, mode) },
    'send, picture at the end': async (page, mode, mark) => { await begin(page, mode); await send(page, mark); await reply(page, 'r', mark); await settle(page, 150); await mark('written'); await z(page, 'last', 'r', 900, 'late', 300); await end(page, mode) },
    stop: async (page, mode, mark) => { await begin(page, mode); await send(page, mark); await reply(page, 'r', mark, 312); await mark('written'); await end(page, mode) },
    reroll: async (page, mode, mark) => {
        await begin(page, mode); await z(page, 'put', await z(page, 'shown') - 1, 1, []); await z(page, 'save'); await wait(page, 250)
        await reply(page, 'r', mark); await settle(page, 150); await mark('written'); await end(page, mode)
    },
    swipe: async (page, mode) => { await begin(page, mode); await z(page, 'put', await z(page, 'shown') - 1, 1, [{ id: 'r', height: 500 }]); await end(page, mode) },
    'swipe short': async (page, mode) => { await begin(page, mode); await z(page, 'put', await z(page, 'shown') - 1, 1, [{ id: 'r', height: 100 }]); await end(page, mode) },
    'keyboard closes and opens': async (page, mode, mark) => {
        await begin(page, mode); await send(page, mark)
        await reply(page, 'r', mark, 600, async () => { await page.setViewportSize(small); await wait(page, 250); await mark('keyboard'); await page.setViewportSize(full); await wait(page, 250) })
        await settle(page, 150); await mark('written'); await end(page, mode)
    },
    'saved meanwhile': async (page, mode, mark) => { await begin(page, mode); await send(page, mark); await reply(page, 'r', mark, 600, () => z(page, 'save')); await settle(page, 150); await mark('written'); await end(page, mode) },
    'reader leaves the end': async (page, mode, mark) => {
        await begin(page, mode); await send(page, mark)
        await reply(page, 'r', mark, 1200, async () => { await page.mouse.wheel(0, -500); await wait(page, 200); await mark('scrolled') })
        await settle(page, 150); await mark('written'); await end(page, mode)
    },
    'reader comes to the end': async (page, mode, mark) => {
        await begin(page, mode); await send(page, mark)
        await reply(page, 'r', mark, 1200, async () => { await page.mouse.wheel(0, 9000); await wait(page, 200); await mark('scrolled') })
        await settle(page, 150); await mark('written'); await end(page, mode)
    },
}
for (let turn = 1; turn <= Number(process.env.ZZ_TURNS ?? 1); turn++) for (const mode of ['paged', 'whole'] as Mode[]) for (const auto of [true, false]) for (const prior of ['opened', 'scrolled']) for (const up of prior === 'opened' ? [0] : [0, 3, 20, 90, 700, 3000]) for (const action of Object.keys(ACTIONS))
    test(`live ${mode} ${auto} ${prior} ${up} ${action} ${turn}`, async ({ page }) => {
        await page.setViewportSize(full)
        const errors = await openPage(page, { a: rows(N, i => 80 + (i * 97) % 400), b: rows(30, () => 150, 'b') }, 'a', { paged: true, db: { autoScrollToNewMessage: auto } })
        if (prior === 'scrolled') await touchEnd(page)
        if (up) { await page.mouse.wheel(0, -up); await settle(page, 450) }
        const marks: Record<string, any> = { before: await state(page) }
        await z(page, 'record')
        await ACTIONS[action](page, mode, async name => { marks[name] = await state(page) })
        await settle(page, 900)
        const frames: any[] = await z(page, 'stopRecord')
        marks.after = await state(page)
        await z(page, 'touch'); await settle(page, 450); marks.touched = await state(page)
        await page.setViewportSize(small); await settle(page, 400); await page.setViewportSize(full); await settle(page, 400); marks.back = await state(page)
        const read = marks.before.read
        const path = frames.map(f => { const row = f[3].find((r: any) => r[0] === read[0]); return row ? Math.round(row[1] - read[1]) : null })
        const steps = path.filter((p, i) => !i || p !== path[i - 1])
        log({ traced: await page.evaluate(() => (window as any).__log), kind: 'mine', engine: test.info().project.name, scene: 'live', mode, auto, prior, up, action, turn, marks, steps: steps.length > 14 ? [...steps.slice(0, 7), '..', ...steps.slice(-6)] : steps, holes: frames.filter(f => f[2]).length, tops: frames.map(f => Math.round(f[1])).filter((p, i, all) => !i || p !== all[i - 1]).slice(0, 14), errors: errors.slice(0, 3) })
    })
