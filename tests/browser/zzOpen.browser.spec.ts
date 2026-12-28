import { test } from '@playwright/test'
import { log, measure, openPage, rng, rows, settle, z } from './zzLib'

// Chats that are opened again, with more seeds than the first review.
const place = (m: any) => m.read && { id: m.read.id, top: Math.round(m.read.top) }
const from = Number(process.env.ZZ_FROM ?? 1), to = Number(process.env.ZZ_TO ?? 40)
function again(scene: string, count: number, seed: number, gap: number) {
    test(`${scene} ${count} ${seed} ${gap}`, async ({ page }) => {
        const next = rng(seed * 101 + count), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1))
        const kinds = ['', '', 'late', 'slow']
        const errors = await openPage(page, { a: rows(count, () => int(60, 900)).map(row => ({ ...row, kind: kinds[int(0, 3)], ms: int(60, 700) })), b: rows(30, () => 150, 'b') }, 'a')
        await settle(page, 1000)
        if (seed % 2) { await page.mouse.wheel(0, -int(300, 5000)); await settle(page, 1000) }
        else { await z(page, 'jump', 'to', int(10, count - 10)); await settle(page, 1000); await page.mouse.wheel(0, int(-200, 200)); await settle(page, 1000) }
        const top = (id: string) => page.evaluate(id => {
            const row = document.querySelector(`[data-zz-id="${id}"]`), box = window.zz.list.getBoundingClientRect()
            return row ? Math.round(row.getBoundingClientRect().top - box.top) : null
        }, id)
        const out: any[] = [], frames: any[] = []
        for (let round = 0; round < 2; round++) {
            const m = await measure(page), before = place(m)
            const pending = await z(page, 'pending')
            await z(page, 'switchTo', 'b'); await settle(page, gap)
            await page.evaluate(() => { (window as any).zzLog = [] }); await z(page, 'record')
            await z(page, 'switchTo', 'a'); await settle(page, 1800)
            const all: any[] = await z(page, 'stopRecord')
            const path = all.map(f => { const row = f[3].find((r: any) => r[0] === before?.id); return row ? [f[0], Math.round(row[1]), row[2], Math.round(f[1])] : [f[0], null, null, Math.round(f[1])] })
            frames.push({ log: await page.evaluate(() => (window as any).zzLog.slice(0, 160)), pending: pending.slice(0, 8), path: path.filter((p, i) => !i || p.slice(1).join() !== path[i - 1].slice(1).join()).slice(0, 25), visible: m.visible.map((v: any) => [v.id, Math.round(v.top), Math.round(v.h)]) })
            const after = before && await top(before.id)
            out.push([before, after])
        }
        const off = out.some(([b, a]) => b && (a === null || Math.abs(a - b.top) > 1))
        const source = rowsOf(count, seed)
        log({ kind: 'mine', engine: test.info().project.name, scene, count, seed, gap, out, errors: errors.slice(0, 3), ...(off || seed === 3 ? { frames, kinds: frames[0].visible.map((v: any) => [v[0], source[v[0]]]) } : {}) })
    })
}
function rowsOf(count: number, seed: number): Record<string, string> {
    const next = rng(seed * 101 + count), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1))
    const kinds = ['', '', 'late', 'slow']
    const heights = Array.from({ length: count }, () => int(60, 900))
    return Object.fromEntries(heights.map((height, i) => { const kind = kinds[int(0, 3)]; return [`m${i}`, `${kind}:${height}:${int(60, 700)}`] }))
}
for (let seed = from; seed <= to; seed++) again('reopened', 60, seed, seed % 3 ? 300 : 30)
for (let seed = from; seed <= Math.min(to, from + 15); seed++) again('reopened', 2000, seed, 30)
test.describe('as iOS', () => {
    test.use({ userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148' })
    for (let seed = from; seed <= Math.min(to, from + 19); seed++) again('reopened ios', 60, seed, 30)
})
