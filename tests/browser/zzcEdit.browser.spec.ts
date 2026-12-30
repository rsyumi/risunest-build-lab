import { test } from '@playwright/test'
import { log } from './zzLib'
import { flat, openHtml, rowOf, settle, z } from './zzcLib'
const note = (scene: string, value: any) => log({ kind: 'edit', engine: test.info().project.name, scene, ...value })
const support = () => [CSS.supports('content-visibility', 'hidden'), CSS.supports('content-visibility', 'auto'), typeof (Element.prototype as any).checkVisibility, 'oncontentvisibilityautostatechange' in document.body]
// An editor that is open when its message is drawn: a draft that a person comes back to.
for (const way of ['opened', 'and back']) test(`edit ${way}`, async ({ page }) => {
    const errors = await openHtml(page, flat(30, { 28: { kind: 'edit' } }), {}, '', { first: way === 'opened' ? 'a' : 'b' })
    if (way === 'and back') { await z(page, 'switchTo', 'a'); await settle(page, 600) }
    note('editor', { way, support: await page.evaluate(support), field: await page.evaluate(() => { const t = document.querySelector('textarea.message-edit-area') as HTMLTextAreaElement; return t && { height: Math.round(t.getBoundingClientRect().height), scroll: t.scrollHeight, style: t.style.height } }), row: await rowOf(page, 'm28'), errors: errors.slice(0, 2) })
})
// What a script or a plugin reads of a message that waits.
test('read', async ({ page }) => {
    await openHtml(page, flat(5), {})
    note('read', { support: await page.evaluate(support), values: await page.evaluate(() => {
        const row = document.createElement('div'); row.className = 'chat-message-container'; row.style.minHeight = '100px'; row.dataset.chatHeightPending = 'true'; row.dataset.chatMeasuringContent = 'true'
        row.innerHTML = '<div id="in" style="height:300px;width:200px;color:rgb(1,2,3);overflow:auto"><div style="height:900px">inner text</div></div>'
        document.querySelector('.chat-message-container')!.parentElement!.append(row)
        const e = row.querySelector<HTMLElement>('#in')!
        const read = () => { const r = e.getBoundingClientRect(); e.scrollTop = 50; return { rect: [Math.round(r.width), Math.round(r.height)], offset: e.offsetHeight, scroll: e.scrollHeight, scrollTop: e.scrollTop, color: getComputedStyle(e).color, width: getComputedStyle(e).width, text: e.innerText.trim().slice(0, 20), row: Math.round(row.getBoundingClientRect().height), width_: Math.round(row.getBoundingClientRect().width) } }
        const waiting = read(); delete row.dataset.chatHeightPending; delete row.dataset.chatMeasuringContent; row.style.minHeight = ''
        return { waiting, shown: read() }
    }) })
})
