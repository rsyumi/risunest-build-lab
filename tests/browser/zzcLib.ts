import type { Page } from '@playwright/test'
import { openPage, z, settle, type Row } from './zzLib'
import { other } from './zzNewLib'
/** Rows of 256 px, the height that the list expects of a row it never drew. */
export const flat = (n: number, special: Record<number, Partial<Row> & { ms?: any }> = {}): any[] =>
    Array.from({ length: n }, (_, i) => ({ id: `m${i}`, height: 256, role: i % 2 ? 'char' : 'user', ...(special[i] ?? {}) }))
export async function openHtml(page: Page, rows: any[], htmls: Record<string, string>, css = '', options: any = {}) {
    const errors: string[] = []
    page.on('pageerror', error => errors.push(error.message))
    await page.goto('/zzProbe.html')
    await page.evaluate(([rows, other, htmls, css, options]: any) => {
        const zz = window.zz as any
        for (const [name, html] of Object.entries(htmls)) zz.htmls.set(name, html)
        zz.css(css); zz.options(options); zz.setup({ a: rows, b: other }, options.first ?? 'a', true)
    }, [rows, other, htmls, css, options] as any)
    await settle(page)
    await page.mouse.move(400, 300)
    return errors
}
/** What the list believes that its rows are high beyond 256 px each, where they are not drawn. */
export const excess = (page: Page, n: number) => page.evaluate((n: number) => {
    const list = (window.zz as any).list as HTMLElement, composer = list.querySelector('[data-zz-composer]')!.parentElement!
    const style = getComputedStyle(composer)
    return Math.round(list.scrollHeight - composer.offsetHeight - parseFloat(style.marginTop) - parseFloat(style.marginBottom) - n * 256)
}, n)
export const rowOf = (page: Page, id: string) => page.evaluate((id: string) => {
    const e = document.querySelector<HTMLElement>(`[data-zz-id="${id}"]`)?.closest<HTMLElement>('.chat-message-container')
    return e ? { h: Math.round(e.getBoundingClientRect().height), measuring: e.dataset.chatMeasuringContent ?? null, marks: e.querySelectorAll('[data-chat-measure-auto]').length } : null
}, id)
export { z, settle, openPage }
