import { test } from '@playwright/test'
import { settle, z } from './zzLib'
import { at } from './zzNewLib'
import { flat, openHtml } from './zzcLib'
import { left, say } from './zzdLib'
const note = say('focus'), N = 60
const active = (page: any) => page.evaluate(() => { const e = document.activeElement as HTMLElement | null, row = e?.closest<HTMLElement>('.chat-message-container'), box = (window as any).zz.list.getBoundingClientRect(), r = e?.getBoundingClientRect()
    return { what: !e || e === document.body ? 'body' : e.dataset.what ?? e.localName, row: row?.querySelector<HTMLElement>('[data-zz-id]')?.dataset.zzId ?? null, waits: !!row?.dataset.chatHeightPending, seen: !!r && r.bottom > box.top && r.top < box.bottom } })
const card = (n: number) => `<button data-what="button ${n}">b</button> <a data-what="link ${n}" href="#x${n}">l</a> <div data-what="box ${n}" style="overflow:auto;height:60px"><div style="height:300px">scrolls</div></div><input data-what="field ${n}"><div style="height:${60 + n * 37 % 300}px">text ${n}</div>`
// Tab and a click while rows are held by a key or by the scrollbar, and what is left afterwards.
for (const hold of ['PageUp', 'ArrowUp', 'scrollbar']) for (const does of ['nothing', 'Tab', 'Shift+Tab', 'click', 'Tab before', 'script']) for (const slow of [false, true]) test(`focus ${hold} ${does} ${slow}`, async ({ page }) => {
    const special = Object.fromEntries(Array.from({ length: N }, (_, i) => [i, { kind: 'html', ms: `x${i}` }]))
    const errors = await openHtml(page, flat(N, special), Object.fromEntries(Object.keys(special).map(i => [`x${i}`, card(Number(i))])), '', slow ? { order: { mode: 'random', seed: 3, spread: 150 } } : {})
    await settle(page, 700)
    if (does === 'Tab before') { await page.evaluate(() => { const list = (window as any).zz.list as HTMLElement, box = list.getBoundingClientRect(); [...list.querySelectorAll<HTMLElement>('[data-what^="button"]')].find(b => b.getBoundingClientRect().top > box.top + 100)!.focus({ preventScroll: true }) }) }
    else await page.mouse.click(700, 300)
    await settle(page, 300)
    const start = await active(page)
    if (hold === 'scrollbar') await page.evaluate(() => (window as any).zz.list.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerType: 'mouse' })))
    const during: any[] = [], held: any[] = []
    const act = async () => {
        if (does.startsWith('Tab') || does === 'Shift+Tab') await page.keyboard.press(does.replace(' before', ''))
        if (does === 'click') { const p = await page.evaluate(() => { const list = (window as any).zz.list as HTMLElement, box = list.getBoundingClientRect(); const row = [...list.querySelectorAll<HTMLElement>('[data-chat-height-pending]')].find(r => { const b = r.getBoundingClientRect(); return b.bottom > box.top + 40 && b.top < box.bottom - 60 }); if (!row) return null; const b = row.getBoundingClientRect(); return [b.left + 12, Math.max(b.top, box.top) + 12] }); if (p) { await page.mouse.click(p[0], p[1]); during.push('clicked') } }
        if (does === 'script') during.push(await page.evaluate(() => { const got: string[] = []; for (const e of document.querySelectorAll<HTMLElement>('[data-chat-height-pending] [data-what]')) { e.focus({ preventScroll: true }); if (document.activeElement === e) got.push(e.dataset.what!) } return got.slice(0, 5) }))
        if (does !== 'nothing') during.push(await active(page))
    }
    for (let i = 0; i < (hold === 'ArrowUp' ? 45 : 16); i++) {
        if (hold === 'scrollbar') await page.evaluate(() => { (window as any).zz.list.scrollTop -= 420 }); else await page.keyboard.down(hold)
        await page.waitForTimeout(33)
        if (i % 6 === 5) { held.push(await left(page)); await act() }
    }
    if (hold === 'scrollbar') await page.evaluate(() => window.dispatchEvent(new PointerEvent('pointerup'))); else await page.keyboard.up(hold)
    const rest = await at(page); await settle(page, 1500)
    note('focus', { hold, does, slow, start, during, held: held.map(h => [h.pending, h.inert, h.aria]), rest: rest.top, top: (await at(page)).top, end: await active(page), left: await left(page), errors: errors.slice(0, 2) })
})
// A field that is open in a message while rows around it are drawn, held and let go, and while its own message is drawn again.
for (const change of ['width', 'width twice', 'own message again', 'others again', 'PageUp held', 'scrollbar', 'width and own message', 'chat and back']) for (const composing of [false, true]) test(`editor ${change} ${composing}`, async ({ page, browserName }) => {
    test.skip(composing && browserName !== 'chromium')
    const errors = await openHtml(page, flat(30, { 27: { kind: 'edit' } }), {}, '', { order: { mode: 'random', seed: 5, spread: 100 } })
    await settle(page, 800)
    await page.evaluate(() => { const zz = (window as any).zz, field = document.querySelector('textarea.message-edit-area') as HTMLTextAreaElement; zz.field0 = field; zz.events = []
        for (const type of ['blur', 'compositionend', 'compositioncancel']) field.addEventListener(type, () => zz.events.push(type)); field.focus({ preventScroll: true }); field.setSelectionRange(5, 5) })
    await page.keyboard.type('abc')
    const cdp = composing ? await page.context().newCDPSession(page) : null
    await cdp?.send('Input.imeSetComposition', { text: 'ka', selectionStart: 2, selectionEnd: 2 })
    const state = () => page.evaluate(() => { const zz = (window as any).zz, field = document.querySelector('textarea.message-edit-area') as HTMLTextAreaElement | null
        return { same: field === zz.field0, focused: !!field && document.activeElement === field, value: field?.value.slice(0, 16), caret: field?.selectionStart, events: [...zz.events] } })
    const before = await state()
    if (change.startsWith('width')) await page.setViewportSize({ width: 700, height: 700 })
    if (change === 'width twice') { await page.waitForTimeout(60); await page.setViewportSize({ width: 800, height: 700 }) }
    if (change === 'own message again' || change === 'width and own message') await z(page, 'again', 'm27', null, 'edit')
    if (change === 'others again') for (const id of ['m25', 'm26', 'm28', 'm29']) await z(page, 'again', id, 400)
    if (change === 'PageUp held') await page.evaluate(async () => { const list = (window as any).zz.list as HTMLElement; for (let i = 0; i < 14; i++) { document.activeElement!.dispatchEvent(new KeyboardEvent('keydown', { key: 'PageUp', bubbles: true })); list.scrollTop -= 400; await new Promise(done => setTimeout(done, 33)) } })
    if (change === 'scrollbar') await page.evaluate(async () => { const list = (window as any).zz.list as HTMLElement; list.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerType: 'mouse' })); for (let i = 0; i < 14; i++) { list.scrollTop -= 400; await new Promise(done => setTimeout(done, 33)) } window.dispatchEvent(new PointerEvent('pointerup')) })
    if (change === 'chat and back') { await z(page, 'switchTo', 'b'); await settle(page, 400); await z(page, 'switchTo', 'a') }
    await page.waitForTimeout(80)
    const soon = await state()
    if (!composing) await page.keyboard.type('de'); else await cdp!.send('Input.imeSetComposition', { text: 'kan', selectionStart: 3, selectionEnd: 3 })
    await settle(page, 900)
    if (composing) await cdp!.send('Input.insertText', { text: 'KAN' })
    note('editor', { change, composing, before, soon, after: await state(), left: await left(page), errors: errors.slice(0, 2) })
})
