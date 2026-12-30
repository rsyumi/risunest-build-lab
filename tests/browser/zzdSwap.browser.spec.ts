import { test } from '@playwright/test'
import { excess, flat, openHtml, rowOf, settle, z } from './zzcLib'
import { left, say } from './zzdLib'
const note = say('swap'), N = 60, AT = 51
// The chat gets another source while its messages wait: is the height of a message far above the view still the true one?
const text = `line-height:20px;font-size:14px;white-space:pre">${'text\n'.repeat(79)}text</article>`, child = `">${'<p style="margin:0;height:20px">line</p>'.repeat(80)}</article>`
const cv = 'content-visibility:auto;contain-intrinsic-height:500px;'
for (const [name, html] of Object.entries({ text: `<article style="${cv}${text}`, child: `<article style="${cv}${child}`, plain: `<article style="${text}` })) for (const act of ['source', 'commit', 'edit others', 'screen']) for (const wait of [0, 20, 40, 60, 80, 100, 130, 160]) test(`swap ${name} ${act} ${wait}`, async ({ page }) => {
    const errors = await openHtml(page, flat(N, { [AT]: { kind: 'html', ms: 'x' } }), { x: html }, '', { first: 'b', order: { mode: 'random', seed: wait + 1, spread: 120 } })
    await page.evaluate(async ([act, wait]: any) => { const zz = (window as any).zz; zz.switchTo('a'); await new Promise(done => setTimeout(done, wait))
        if (act === 'source') zz.switchTo('a'); else if (act === 'commit') zz.touch(); else if (act === 'edit others') { zz.again('m59', 300); zz.again('m50', 300); zz.again('m52', 300) } else { zz.closeScreen(); zz.openScreen() } }, [act, wait] as any)
    await settle(page, 1000)
    const row = await rowOf(page, `m${AT}`), l = await left(page)
    await z(page, 'jump', 'to', 5); await settle(page, 900)
    const changed = act === 'edit others' ? 3 * (300 - 256) : 0
    note('swap', { name, act, wait, row, left: l, gone: await rowOf(page, `m${AT}`) === null, believed: await excess(page, N) - changed, errors: errors.slice(0, 2) })
})
