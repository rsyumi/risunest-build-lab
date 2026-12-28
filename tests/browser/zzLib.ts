import { appendFileSync } from 'node:fs'
import type { Page } from '@playwright/test'
export const V = process.env.ZZ_VERSION ?? 'x'
export const log = (value: any) => appendFileSync(process.env.ZZ_OUT ?? 'zz.jsonl', JSON.stringify({ v: V, ...value }) + '\n')
export type Row = { id: string; height: number; role?: string; kind?: string; ms?: number }
export function rng(seed: number) {
    let a = seed >>> 0
    return () => { a = (a + 0x6D2B79F5) >>> 0; let t = a; t = Math.imul(t ^ (t >>> 15), t | 1); t ^= t + Math.imul(t ^ (t >>> 7), t | 61); return ((t ^ (t >>> 14)) >>> 0) / 4294967296 }
}
export const rows = (count: number, height: (i: number) => number = () => 200, prefix = 'm'): Row[] =>
    Array.from({ length: count }, (_, i) => ({ id: `${prefix}${i}`, height: height(i), role: i % 2 ? 'char' : 'user' }))
export async function openPage(page: Page, chats: Record<string, Row[]>, first: string, options: any = {}) {
    const errors: string[] = []
    page.on('pageerror', error => errors.push(error.message))
    page.on('console', message => { if (message.type() === 'error') errors.push(`console: ${message.text()}`.slice(0, 200)) })
    await page.goto('/zzProbe.html')
    await page.evaluate(([chats, first, options]) => { window.zz.options(options); window.zz.setup(chats, first, options.screen) }, [chats, first, options] as any)
    await page.evaluate(() => window.zz.settle())
    await page.mouse.move(400, 300)
    return errors
}
export const z = (page: Page, call: string, ...args: any[]) => page.evaluate(([call, args]) => (window.zz as any)[call as string](...(args as any[])), [call, args] as any)
export const settle = (page: Page, min = 260) => page.evaluate(min => window.zz.settle(min), min)
export const measure = (page: Page) => page.evaluate(() => window.zz.measure())
/** Ends the time in which a list stays at its end by itself. */
export async function touchEnd(page: Page) {
    await page.mouse.wheel(0, -300); await settle(page)
    await page.mouse.wheel(0, 2000); await settle(page)
}
/** What a step moved: the row the reader has at the top, before and after. */
export function moved(before: any, after: any) {
    const row = after.visible.find((r: any) => r.id === before.read?.id)
    if (row) return Math.round((row.top - before.read.top) * 10) / 10
    // The row left the screen: another common row tells it.
    for (const b of before.visible) { const a = after.visible.find((r: any) => r.id === b.id); if (a && a.h === b.h) return Math.round((a.top - b.top) * 10) / 10 }
    return null
}
export const brief = (m: any) => ({ top: Math.round(m.scrollTop * 10) / 10, read: m.read ? [m.read.id, Math.round(m.read.top)] : null, last: m.visible.at(-1) ? [m.visible.at(-1).id, Math.round(m.visible.at(-1).top + m.visible.at(-1).h)] : null, n: m.visible.length, holes: m.holes })
