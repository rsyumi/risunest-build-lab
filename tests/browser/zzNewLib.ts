import { test, type Page } from '@playwright/test'
import { log, measure, rows, settle, z } from './zzLib'
export const note = (scene: string, value: any) => log({ kind: 'third', engine: test.info().project.name, scene, ...value })
export const heightOf = (i: number) => 80 + (i * 97) % 400
export async function at(page: Page) {
    const m = await measure(page), ids = await z(page, 'ids')
    return { top: Math.round(m.scrollTop), reading: await z(page, 'reading'), last: ids.at(-1), holes: m.holes, seams: await z(page, 'seams'),
        end: await page.evaluate(id => { const row = [...document.querySelectorAll<HTMLElement>(`[data-zz-id="${id}"]`)].find(e => e.getClientRects().length), box = window.zz.list.getBoundingClientRect()
            return row ? [Math.round(row.getBoundingClientRect().top - box.top), Math.round(row.getBoundingClientRect().bottom - box.bottom)] : null }, ids.at(-1)) }
}
/** How far what the reader read moved. */
export async function shift(page: Page, before: any) {
    const now = await z(page, 'whereIs', before.reading)
    return now === null || !before.reading ? null : Math.round(now - before.reading.top)
}
export const many = (n: number, kind = '', ms = 120, height: (i: number) => number = heightOf) => rows(n, height).map(row => ({ ...row, kind, ms }))
export const other = rows(30, () => 150, 'b')
export async function up(page: Page, by: number) {
    await page.mouse.wheel(0, -300); await settle(page)
    await page.mouse.wheel(0, 3000); await settle(page)
    if (by) { await page.mouse.wheel(0, -by); await settle(page, 700) }
}
