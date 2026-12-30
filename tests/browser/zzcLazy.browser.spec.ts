import { test } from '@playwright/test'
import { log } from './zzLib'
import { flat, openHtml, settle, z } from './zzcLib'
// A key that is held down holds every new row. What does the text do once the key is up, by the kind of picture?
const N = 80
const svg = '<svg xmlns="http://www.w3.org/2000/svg" width="300" height="400"><rect width="300" height="400" fill="red"/></svg>'
const HTML: Record<string, (n: number) => string> = {
    lazy: n => `<img loading="lazy" src="/zzimg-${n}.svg">`,
    'lazy, known size': n => `<img loading="lazy" width="300" height="400" src="/zzimg-${n}.svg">`,
    eager: n => `<img src="/zzimg-${n}.svg">`,
}
for (const what of Object.keys(HTML)) for (const key of ['PageUp', 'PageDown', 'ArrowUp']) for (const delay of [0, 150]) test(`lazy ${what} ${key} ${delay}`, async ({ page }) => {
    await page.route('**/zzimg*', async route => { await new Promise(done => setTimeout(done, delay)); await route.fulfill({ contentType: 'image/svg+xml', body: svg, headers: { 'cache-control': 'no-store' } }) })
    const special = Object.fromEntries(Array.from({ length: N - 4 }, (_, i) => [i, i % 2 ? {} : { kind: 'html', ms: `x${i}` }]))
    const errors = await openHtml(page, flat(N, special), Object.fromEntries(Object.keys(special).map(i => [`x${i}`, HTML[what](Number(i))])))
    if (key === 'PageDown') { await z(page, 'jump', 'to', 12); await settle(page, 1200) }
    await page.mouse.click(400, 300); await settle(page, 600)
    for (let i = 0; i < (key === 'ArrowUp' ? 60 : 25); i++) { await page.keyboard.down(key); await page.waitForTimeout(33) }
    await z(page, 'record')
    await page.keyboard.up(key)
    await settle(page, 2500)
    const frames: any[] = await z(page, 'stopRecord')
    log({ kind: 'lazy', engine: test.info().project.name, scene: 'lazy', what, key, delay, frames: frames.map(f => [f[0], f[1], f[3], f[5]?.id]), errors: errors.slice(0, 2) })
})
