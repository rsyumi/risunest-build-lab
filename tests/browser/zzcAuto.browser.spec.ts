import { test } from '@playwright/test'
import { log } from './zzLib'
import { excess, flat, openHtml, rowOf, settle, z } from './zzcLib'
const note = (scene: string, value: any) => log({ kind: 'auto', engine: test.info().project.name, scene, ...value })
const lines = (n: number) => '<p style="margin:0;height:20px">line</p>'.repeat(n)
const cv = 'content-visibility:auto;contain-intrinsic-size:auto 500px;'
const N = 60
// Each box is 1,600 px high in truth.
const BOX: Record<string, [string, string?]> = {
    plain: [`<article>${lines(80)}</article>`],
    class: [`<article class="cv">${lines(80)}</article>`, `.cv{${cv}}`],
    important: [`<article class="cv">${lines(80)}</article>`, `.cv{content-visibility:auto!important;contain-intrinsic-size:auto 500px}`],
    'more specific important': [`<main id="q" class="a b"><article class="cv">${lines(80)}</article></main>`, `#q.a.b .cv{content-visibility:auto!important;contain-intrinsic-size:auto 500px}`],
    'inline important': [`<article style="content-visibility:auto!important;contain-intrinsic-size:auto 500px">${lines(80)}</article>`],
    nested: [`<article class="cv">${`<section class="cv">${lines(20)}</section>`.repeat(4)}</article>`, `.cv{${cv}}`],
    contents: [`<div style="display:contents"><article class="cv">${lines(80)}</article></div>`, `.cv{${cv}}`],
    'open details': [`<details open style="display:block"><summary style="height:20px;list-style:none">s</summary><article class="cv">${lines(79)}</article></details>`, `.cv{${cv}}`],
    'cv on details': [`<details open class="cv"><summary style="height:20px;list-style:none">s</summary>${lines(79)}</details>`, `.cv{${cv}}`],
    'authored hidden inside': [`<article>${lines(80)}</article><aside style="content-visibility:hidden">${lines(30)}</aside>`],
    'text only': [`<article style="${cv}line-height:20px;font-size:14px;white-space:pre">${'text\n'.repeat(79)}text</article>`],
    'text box is wide only': [`<article class="cv">${lines(80)}</article>`, `@media (max-width:760px){.cv{${cv}}}`],
}
for (const [name, [html, css = '']] of Object.entries(BOX)) for (const how of ['drawn above the view', 'width', 'width and drawn again', 'drawn again', 'class later']) test(`auto ${name} ${how}`, async ({ page }) => {
    const errors = await openHtml(page, flat(N, { 40: { kind: 'html', ms: how === 'class later' ? 'late' : 'x' } }), { x: html, y: `${html}<!-- again -->`, late: html.replaceAll('class="cv"', 'class="ab"') }, css)
    // The box is prepared while it lies above the view.
    await z(page, 'jump', 'to', 42); await settle(page, 900)
    const drawn = await rowOf(page, 'm40')
    // Far enough for the browser to skip it (1.5 screens), near enough for the list to keep the row (3 screens).
    for (let i = 0; i < 5; i++) { await page.mouse.wheel(0, 280); await settle(page, 60) }
    await settle(page, 700)
    const inside = () => page.evaluate(() => { const e = document.querySelector('[data-zz-id="m40"]')?.querySelector('p, b') ?? null
        return e ? (e as any).checkVisibility({ contentVisibilityAuto: true }) : null })
    const first = await rowOf(page, 'm40'), seen = await inside()
    if (how === 'width') { await page.setViewportSize({ width: 700, height: 700 }); await settle(page, 700) }
    if (how === 'width and drawn again') {
        await page.evaluate(() => { const zz = window.zz as any
            zz.order({ mode: 'random', spread: 120 })
            zz.list.style.width = '700px'
            // In the frame in which the list measures the rows for the new width.
            requestAnimationFrame(() => setTimeout(() => zz.edit(40, { id: 'm40', height: 256, role: 'user', kind: 'html', ms: 'y' }))) })
        await settle(page, 1200)
    }
    if (how === 'drawn again') { await z(page, 'edit', 40, { id: 'm40', height: 256, role: 'user', kind: 'html', ms: 'y' }); await settle(page, 900) }
    if (how === 'class later') { await page.evaluate(() => { for (const e of document.querySelectorAll('.ab')) e.className = 'cv' }); await settle(page, 900) }
    const then = await rowOf(page, 'm40')
    await z(page, 'jump', 'latest'); await settle(page, 1200)
    note('box', { name, how, drawn, seen, first, then, gone: await rowOf(page, 'm40') === null, excess: await excess(page, N), want: 1600, errors: errors.slice(0, 2) })
})
// A text-only box in the view, and a height that comes later in the same message.
for (const where of ['in view', 'out of view']) for (const widths of [0, 1, 2, 3]) for (const box of ['text only', 'with a child', 'none']) test(`later ${where} ${widths} ${box}`, async ({ page }) => {
    const html = box === 'none' ? '<div style="height:100px">x</div>' : box === 'text only' ? `<div style="${cv}height:100px">text</div>` : `<div style="${cv}height:100px"><b>text</b></div>`
    const at = 30
    const errors = await openHtml(page, flat(N, { [at]: { kind: 'html', ms: 'x' } }), { x: html })
    await z(page, 'jump', 'to', where === 'in view' ? at : at + 2); await settle(page, 900)
    if (where === 'out of view') for (let i = 0; i < 5; i++) { await page.mouse.wheel(0, 280); await settle(page, 60) }
    await settle(page, 600)
    for (let i = 0; i < widths; i++) { await page.setViewportSize({ width: i % 2 ? 800 : 700, height: 700 }); await settle(page, 500) }
    const skipped = await page.evaluate((at: number) => { const zz = window.zz as any; const row = document.querySelector(`[data-zz-id="m${at}"]`)?.closest('.chat-message-container'); return row ? zz.visibility.hasSkippedAutoContent(row) : null }, at)
    if (where === 'out of view') { await z(page, 'jump', 'to', at); await settle(page, 700) }
    await z(page, 'toggle', `m${at}`, 700); await settle(page, 900)
    const row = await rowOf(page, `m${at}`)
    await z(page, 'jump', 'latest'); await settle(page, 1200)
    note('later', { where, widths, box, skipped, row, gone: await rowOf(page, `m${at}`) === null, excess: await excess(page, N), want: 800, errors: errors.slice(0, 2) })
})
