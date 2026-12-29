import { test, type Page } from '@playwright/test'
import { log, measure, openPage, rng, rows, settle, z } from './zzLib'

// Scrolling while rows get their height late: does the text go where the hand moves it, and does it rest after?
type Frame = [number, number, number, [string, number, number][]]
export function motion(frames: Frame[]) {
    const out: [number, number][] = []
    let lost = 0
    for (let i = 1; i < frames.length; i++) {
        const last = new Map(frames[i - 1][3].map(r => [r[0], r]))
        const deltas = frames[i][3].filter(r => last.has(r[0])).map(r => r[1] - last.get(r[0])![1]).sort((a, b) => a - b)
        if (!deltas.length) { lost++; continue }
        // The row nearest to the upper edge, as the reader has it.
        const read = frames[i - 1][3].reduce((best, r) => Math.abs(r[1]) < Math.abs(best[1]) ? r : best)
        const now = frames[i][3].find(r => r[0] === read[0])
        const move = now ? now[1] - read[1] : deltas[Math.floor(deltas.length / 2)]
        if (Math.abs(move) >= 1) out.push([frames[i][0], Math.round(move)])
    }
    return { moves: out, lost }
}
export function judge(frames: Frame[], dir: number, lastInput: number) {
    const { moves, lost } = motion(frames)
    const sum = (list: [number, number][]) => Math.round(list.reduce((s, m) => s + m[1], 0))
    const against = moves.filter(m => Math.sign(m[1]) === -dir)
    const rest = moves.filter(m => m[0] > lastInput + 600)
    return { net: sum(moves), against: sum(against), worst: Math.max(0, ...against.map(m => Math.abs(m[1]))), most: Math.max(0, ...moves.map(m => Math.abs(m[1]))), rest: rest.slice(0, 6), lost, holes: frames.filter(f => f[2]).length, n: frames.length }
}
const [from, to] = (process.env.ZZ_SEEDS ?? '9-28').split('-').map(Number)
export const seeds = Array.from({ length: to - from + 1 }, (_, i) => from + i)
export async function begin(page: Page, seed: number, start: string) {
    const next = rng(seed * 977), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1))
    const kinds = ['', 'late', 'slow', 'late']
    await openPage(page, { a: rows(200, () => int(60, 900)).map(row => ({ ...row, kind: kinds[int(0, 3)], ms: int(60, 500) })), b: rows(30, () => 150, 'b') }, 'a')
    await z(page, 'jump', 'to', int(60, 140)); await settle(page, 900)
    await page.mouse.wheel(0, -int(20, 300)); await settle(page, 900)
    if (start === 'reopened') { await z(page, 'switchTo', 'b'); await settle(page, 200); await z(page, 'switchTo', 'a'); await page.waitForTimeout(150) }
    if (start === 'commit') { await z(page, 'remove', 5); await page.waitForTimeout(60) }
    return int
}
export const note = (scene: string, value: any) => log({ kind: 'mine', engine: test.info().project.name, scene, ...value })
export const since = (page: Page) => page.evaluate(() => performance.now())
