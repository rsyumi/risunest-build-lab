import { test } from '@playwright/test'
import { settle } from './zzLib'
import { flat, openHtml } from './zzcLib'
import { base, say } from './zzdLib'
const note = say('wait')
const svg = '<svg xmlns="http://www.w3.org/2000/svg" width="300" height="100"><rect width="300" height="100" fill="red"/></svg>'
// What of a message starts while it waits, by its place in the message: pictures, frames, films, and what a script watches. `held` is a row that a key holds.
for (const where of ['view', 'above']) for (const held of [false, true]) for (const wrap of ['', '<div tabindex="0">', '<button>', '<a href="#x">', '<div style="visibility:visible">', '<div style="visibility:visible!important">']) test(`waits ${where} ${held} ${wrap}`, async ({ page }) => {
    const asked: string[] = []
    await page.route('**/zzpic*', route => { asked.push(route.request().url().split('zzpic-')[1]); return route.fulfill({ contentType: 'image/svg+xml', body: svg, headers: { 'cache-control': 'no-store' } }) })
    await page.route('**/zzframe*', route => { asked.push(route.request().url().split('zzframe-')[1]); return route.fulfill({ contentType: 'text/html', body: '<p>frame</p>', headers: { 'cache-control': 'no-store' } }) })
    const errors = await openHtml(page, flat(8), {})
    const result = await page.evaluate(async ([where, held, wrap, base]: any) => {
        const wait = (ms: number) => new Promise(done => setTimeout(done, ms))
        let film = ''
        try {
            const canvas = document.createElement('canvas'); canvas.width = canvas.height = 64
            const pen = canvas.getContext('2d')!, recorder = new MediaRecorder(canvas.captureStream(30)), parts: Blob[] = []
            recorder.ondataavailable = event => parts.push(event.data)
            const stopped = new Promise(done => { recorder.onstop = done })
            recorder.start(); for (let i = 0; i < 20; i++) { pen.fillStyle = `hsl(${i * 18} 80% 50%)`; pen.fillRect(0, 0, 64, 64); await wait(33) }
            recorder.stop(); await stopped
            film = URL.createObjectURL(new Blob(parts, { type: recorder.mimeType }))
        } catch { /* no recorder in this browser */ }
        const row = document.createElement('div'); row.className = 'chat-message-container'; row.style.minHeight = '256px'; row.dataset.chatHeightPending = 'true'; row.dataset.chatMeasuringContent = 'true'
        if (!base) { row.setAttribute('aria-hidden', 'true'); row.inert = held }
        const part = (p: string) => `<div data-watch="${p}" style="height:10px"></div><img loading="lazy" src="/zzpic-${p}-lazy.svg"><iframe loading="lazy" style="height:60px" src="/zzframe-${p}-lazy"></iframe><iframe style="height:60px" src="/zzframe-${p}-eager"></iframe>${film ? `<video data-film="${p}" autoplay muted loop playsinline src="${film}" style="height:40px"></video><video data-film="${p}-controls" controls autoplay muted loop playsinline src="${film}" style="height:40px"></video>` : ''}`
        const inner = `${part('top')}<div style="height:150px"></div>${part('middle')}<div style="height:150px"></div>${part('bottom')}<audio data-audio controls></audio>`
        row.innerHTML = wrap ? `${wrap}${inner}</${wrap.match(/^<(\w+)/)[1]}>` : inner
        const seen: Record<string, any[]> = {}, start = performance.now(), watch = new IntersectionObserver(entries => { for (const e of entries) (seen[(e.target as HTMLElement).dataset.watch!] ??= []).push([Math.round(performance.now() - start), e.isIntersecting, Math.round(e.intersectionRatio * 10) / 10]) }, { rootMargin: '256px 0px', threshold: [0, 0.5, 1] })
        row.querySelectorAll('[data-watch]').forEach(e => watch.observe(e))
        // A list is drawn from its end: the first child stands lowest.
        const parent = document.querySelector('.chat-message-container')!.parentElement!
        if (where === 'view') parent.prepend(row); else parent.insertBefore(row, parent.children[4])
        for (const v of row.querySelectorAll('video')) { v.muted = true }
        const state = () => ({ loaded: Object.fromEntries([...row.querySelectorAll('img')].map(i => [i.getAttribute('src')!.slice(7, -4), i.naturalWidth > 0])), films: Object.fromEntries([...row.querySelectorAll('video')].map(v => [v.dataset.film, [v.paused, v.currentTime > 0]])), row: Math.round(row.getBoundingClientRect().height) })
        await wait(900)
        const waiting = state(), seenWaiting = JSON.parse(JSON.stringify(seen))
        delete row.dataset.chatHeightPending; delete row.dataset.chatMeasuringContent; row.style.minHeight = ''; row.removeAttribute('aria-hidden'); row.inert = false
        await wait(900)
        return { waiting, seenWaiting, shown: state(), seen }
    }, [where, held, wrap, base] as any)
    await settle(page)
    note('wait', { where, held, wrap, ...result, asked: asked.sort(), errors: errors.slice(0, 2) })
})
// Which elements of a waiting row a key or a script can reach. The list and the page have something before and after it.
for (const held of [false, true]) test(`reach ${held}`, async ({ page }) => {
    const errors = await openHtml(page, flat(5), {})
    await page.evaluate(([held, base]: any) => {
        const row = document.createElement('div'); row.className = 'chat-message-container'; row.id = 'waits'; row.dataset.chatHeightPending = 'true'; row.dataset.chatMeasuringContent = 'true'
        if (!base) { row.setAttribute('aria-hidden', 'true'); row.inert = held }
        row.innerHTML = `<a href="#x">link</a><svg width="20" height="20"><a href="#y"><rect width="20" height="20"/></a></svg><button>b</button><input><select><option>1</option></select><textarea>t</textarea>
            <details><summary>s</summary>x</details><details>without a summary</details><div tabindex="0">t</div><div tabindex="-1">t</div><div contenteditable>c</div><div contenteditable="plaintext-only">c</div>
            <div style="overflow:auto;height:30px"><div style="height:200px">scrolls</div></div><button style="visibility:visible">v</button><button style="visibility:visible!important">w</button><img usemap="#m" width="20" height="20" src="data:,"><map name="m"><area href="#z" shape="default"></map>
            <label><input type="checkbox">l</label><video controls style="height:40px"></video><audio controls></audio><iframe srcdoc="<button>in a frame</button>" style="height:40px"></iframe><fieldset disabled><legend><button>in a legend</button></legend></fieldset>`
        document.querySelector('.chat-message-container')!.parentElement!.prepend(row)
        const before = document.createElement('button'); before.id = 'before'; before.textContent = 'before'; document.body.prepend(before)
        const after = document.createElement('button'); after.id = 'after'; after.textContent = 'after'; document.body.append(after)
    }, [held, base] as any)
    await page.waitForTimeout(300)
    const byScript = await page.evaluate(() => [...document.querySelectorAll<HTMLElement>('#waits *')].filter(e => { e.focus?.({ preventScroll: true }); const is = document.activeElement === e; e.blur?.(); return is }).map(e => e.outerHTML.slice(0, 60)))
    await page.evaluate(() => document.querySelector<HTMLElement>('#before')!.focus())
    const byTab: string[] = []
    for (let i = 0; i < 40; i++) { await page.keyboard.press('Tab'); const on = await page.evaluate(() => { const e = document.activeElement as HTMLElement; return e === document.body || !e ? 'body' : e.closest('#waits') ? `IN ${e.outerHTML.slice(0, 60)}` : e.id || e.className || e.localName }); byTab.push(on); if (on === 'after') break }
    note('reach', { held, byScript, byTab, errors: errors.slice(0, 2) })
})
