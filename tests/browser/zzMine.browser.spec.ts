import { test, type Page } from '@playwright/test'
import { log, measure, openPage, rng, rows, settle, touchEnd, z } from './zzLib'

const engine = () => test.info().project.name
const note = (scene: string, value: any) => log({ kind: 'mine', engine: engine(), scene, ...value })
const small = { width: 800, height: 380 }, full = { width: 800, height: 700 }
const N = 60
async function state(page: Page) {
    const m = await measure(page)
    const last = (await z(page, 'ids')).at(-1)
    const end = await page.evaluate(id => {
        const row = document.querySelector(`[data-zz-id="${id}"]`), box = window.zz.list.getBoundingClientRect()
        return row ? Math.round(row.getBoundingClientRect().bottom - box.bottom) : null
    }, last)
    return { top: Math.round(m.scrollTop * 10) / 10, below: end, last, read: m.read?.id ?? null, holes: m.holes, rows: m.visible.map((v: any) => [v.id, Math.round(v.top * 10) / 10, Math.round(v.h)]) }
}
type Event = (page: Page, at: any) => Promise<any>
const middle = (at: any) => at.rows[Math.floor(at.rows.length / 2)][0]
const indexOf = (id: string) => Number(id.slice(1))
const heightOf = (i: number) => 80 + (i * 97) % 400
const last = N - 1
const EVENTS: Record<string, Event> = {
    keyboard: page => page.setViewportSize(small),
    input: page => z(page, 'composer', 160),
    'grow in': (page, at) => z(page, 'toggle', middle(at), 600),
    'grow read': (page, at) => z(page, 'toggle', at.read, 900),
    'grow last': page => z(page, 'toggle', `m${last}`, heightOf(last) + 400),
    'grow above': (page, at) => z(page, 'toggle', `m${indexOf(at.rows[0][0]) - 1}`, 700),
    'grow below': (page, at) => z(page, 'toggle', `m${Math.min(last, indexOf(at.rows.at(-1)[0]) + 1)}`, 700),
    'shrink in': (page, at) => z(page, 'toggle', middle(at), 40),
    'shrink read': (page, at) => z(page, 'toggle', at.read, 40),
    'remove last': page => z(page, 'remove', last),
    'remove in': (page, at) => z(page, 'remove', indexOf(middle(at))),
    'remove read': (page, at) => z(page, 'remove', indexOf(at.read)),
    'remove above': (page, at) => z(page, 'remove', indexOf(at.rows[0][0]) - 1),
    'remove below': (page, at) => z(page, 'remove', Math.min(last, indexOf(at.rows.at(-1)[0]) + 1)),
    'remove far': page => z(page, 'remove', 3),
    'remove 8': page => z(page, 'removeMany', last - 7, 8),
    'insert far': page => z(page, 'insert', 3, { id: 'n', height: 300 }),
    'insert in': (page, at) => z(page, 'insert', indexOf(middle(at)), { id: 'n', height: 300 }),
    'append 120': page => z(page, 'append', [{ id: 'n', height: 120, role: 'user' }]),
    'append 1100': page => z(page, 'append', [{ id: 'n', height: 1100 }]),
    'append late': page => z(page, 'append', [{ id: 'n', height: 500, kind: 'late', ms: 300 }]),
    'swipe 100': page => z(page, 'replace', last, { id: 'n', height: 100 }),
    'swipe 1100': page => z(page, 'replace', last, { id: 'n', height: 1100 }),
    'swipe late': page => z(page, 'replace', last, { id: 'n', height: 700, kind: 'late', ms: 300 }),
    'edit last': page => z(page, 'edit', last, { id: `m${last}`, height: heightOf(last) + 300 }),
    'edit in': (page, at) => z(page, 'edit', indexOf(middle(at)), { id: middle(at), height: 500 }),
    'other device last': page => z(page, 'replace', last, { id: `m${last}`, height: heightOf(last) + 300 }),
    'other device in': (page, at) => z(page, 'replace', indexOf(middle(at)), { id: middle(at), height: 500 }),
    'reroll 100': async page => { await z(page, 'remove', last); await page.waitForTimeout(350); await z(page, 'append', [{ id: 'n', height: 100 }]) },
    'reroll 1100': async page => { await z(page, 'remove', last); await page.waitForTimeout(350); await z(page, 'append', [{ id: 'n', height: 1100 }]) },
    'reroll late': async page => { await z(page, 'remove', last); await page.waitForTimeout(350); await z(page, 'append', [{ id: 'n', height: 700, kind: 'late', ms: 300 }]) },
    'leave': async page => { await z(page, 'switchTo', 'b'); await settle(page, 300); await z(page, 'switchTo', 'a') },
    'branch': page => z(page, 'branch', 'c', N - 10),
    'grow+commit': page => z(page, 'pair', ['toggle', `m${last}`, heightOf(last) + 400], -1, ['touch']),
    'grow 5 commit': page => z(page, 'pair', ['toggle', `m${last}`, heightOf(last) + 400], 5, ['touch']),
    'commit+grow': page => z(page, 'pair', ['touch'], -1, ['toggle', `m${last}`, heightOf(last) + 400]),
    'opens slowly': page => z(page, 'growOver', `m${last}`, heightOf(last), heightOf(last) + 500, 500, 0),
    'opens slowly, commits': page => z(page, 'growOver', `m${last}`, heightOf(last), heightOf(last) + 500, 500, 45),
    'keyboard, commits': async page => { const storm = z(page, 'storm', 30, 500); await page.waitForTimeout(150); await page.setViewportSize(small); await storm },
}
const only = process.env.ZZ_EVENTS?.split(',')
function factorial(name: string, positions: number[], priors: string[], kinds: string[], autos: boolean[], events = Object.keys(EVENTS)) {
    for (const auto of autos) for (const kind of kinds) for (const up of positions) for (const prior of priors) for (const event of events) {
        if (only && !only.includes(event)) continue
        test(`${name} ${auto} ${kind || 'plain'} ${up} ${prior || 'scrolled'} ${event}`, async ({ page }) => {
            const errors = await openPage(page, { a: rows(N, heightOf).map(row => ({ ...row, kind, ms: 120 })), b: rows(30, () => 150, 'b') }, 'a', { db: { autoScrollToNewMessage: auto } })
            await touchEnd(page)
            if (up) { await page.mouse.wheel(0, -up); await settle(page, 450) }
            const first = await state(page)
            if (prior === 'commit') { await z(page, 'touch'); await settle(page, 450) }
            const before = await state(page)
            await z(page, 'record')
            await EVENTS[event](page, before); await settle(page, 900)
            const after = await state(page)
            const frames: any[] = await z(page, 'stopRecord')
            // The row that was read, or the nearest that is left, in each frame.
            const seen = before.rows.find((r: any) => r[0] === before.read)
            const path = frames.map(f => { const row = f[3].find((r: any) => r[0] === seen[0]); return row ? Math.round(row[1] - seen[1]) : null })
            const steps = path.filter((p, i) => !i || p !== path[i - 1]).slice(0, 14)
            const tops = frames.map(f => Math.round(f[1])).filter((p, i, all) => !i || p !== all[i - 1]).slice(0, 14)
            if (event === 'keyboard' || event === 'keyboard, commits') { await page.setViewportSize(full); await settle(page, 400) }
            const back = await state(page)
            if (event !== 'keyboard' && event !== 'keyboard, commits') { await z(page, 'record'); await page.evaluate(() => { (window as any).__log = []; (window as any).__t0 = performance.now() }); await z(page, 'touch'); await settle(page, 450) }
            const touched = await state(page)
            const later: any[] = event !== 'keyboard' && event !== 'keyboard, commits' ? await z(page, 'stopRecord') : []
            const way = later.map(f => [Math.round(f[1]), Math.round(f[3].find((r: any) => r[0] === seen[0])?.[1] - seen[1])].join('/')).filter((p, i, all) => !i || p !== all[i - 1]).slice(0, 20)
            note(name, { auto, rows: kind, up, prior, event, first, before, after, back, touched, way, trace: await page.evaluate(() => (window as any).__log?.slice(0, 90)), steps, tops, holes: frames.filter(f => f[2]).length, errors: errors.slice(0, 2) })
        })
    }
}
factorial('place', [0, 3, 20, 90, 700, 5000], ['', 'commit'], [''], [true])
factorial('place', [0, 3, 90, 700], ['commit'], ['late'], [true])
factorial('place', [0, 20], [''], [''], [false])
test.describe('as iOS', () => {
    test.use({ userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148' })
    factorial('ios', [0, 20, 700], ['', 'commit'], ['late'], [true])
})
