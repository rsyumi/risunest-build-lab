import { test } from './fixture'
import type { Page } from '@playwright/test'
import { appendFileSync } from 'node:fs'

type Own = { reviewHeights?: Record<number, string>, reviewReload(indexes: number[]): void, reviewRefreshed: number[], reviewReplace?: boolean }
const say = (line: string) => appendFileSync(process.env.EXEC_OUT + '/both.txt', line + '\n')
const rest = (page: Page) => page.evaluate(() => new Promise<void>(resolve => {
    let last = NaN, still = 0
    const frame = () => {
        const now = window.chatPlace.list.scrollTop
        still = now === last ? still + 1 : 0
        last = now
        if (still < 10) requestAnimationFrame(frame)
        else resolve()
    }
    frame()
}))
async function open(page: Page, query: string, up: number) {
    const errors: string[] = []
    page.on('pageerror', error => errors.push(error.message))
    await page.setViewportSize({ width: 800, height: 700 })
    await page.goto(`/chatPlace.html${query}`)
    await page.waitForFunction(() => document.querySelector('[data-message="29"]') && !document.querySelector('[data-chat-height-pending], [data-growing]'))
    await page.mouse.move(400, 300)
    await page.mouse.wheel(0, -200)
    await rest(page)
    if (up) { await page.mouse.wheel(0, -up); await rest(page) }
    return errors
}
test.setTimeout(600_000)

// A script draws rows again that still wait for their first height. The place, the text and every mark of a waiting row are checked.
for (const query of ['?slow=first', '?whole&slow=first']) for (const height of ['300', '700', '60', '300+400']) for (const again of [0, 1, 3]) test(`waiting rows ${query} ${height} ${again}`, async ({ page }, info) => {
    const errors = await open(page, query, 400)
    const result = await page.evaluate(async ({ height, again }) => {
        const own = window as unknown as Own
        const list = window.chatPlace.list
        own.reviewReplace = true
        const rows = () => [...document.querySelectorAll<HTMLElement>('[data-chat-viewport-index]')].map(row => ({ row, index: Number(row.dataset.chatViewportIndex), waits: !!row.dataset.chatHeightPending, box: row.getBoundingClientRect() }))
        const box = list.getBoundingClientRect()
        list.scrollTop = -3000
        const inView = () => rows().filter(({ box: row }) => row.bottom > box.top && row.top < box.bottom)
        for (let turn = 0; turn < 120 && !inView().some(({ waits }) => waits); turn++) await new Promise(requestAnimationFrame)
        const waiting = rows().filter(({ waits }) => waits).map(({ index }) => index)
        // One above the view, those in it and one below it.
        const seen = inView().sort((a, b) => a.box.top - b.box.top)
        const targets = [seen[0].index - 1, ...seen.map(({ index }) => index), seen.at(-1)!.index + 1].filter(index => waiting.includes(index))
        own.reviewHeights = Object.fromEntries(targets.map(index => [index, height]))
        own.reviewRefreshed = []
        const keep = seen[0], start = keep.box.top
        for (let turn = 0; turn < again; turn++) {
            own.reviewReload(targets)
            await new Promise(resolve => setTimeout(resolve, 40))
        }
        let worst = 0, focusable = 0
        const at = () => rows().find(({ index }) => index === keep.index)?.box.top
        const until = performance.now() + 1500
        while (performance.now() < until) {
            await new Promise(resolve => requestAnimationFrame(() => setTimeout(resolve)))
            const now = at()
            if (now !== undefined) worst = Math.max(worst, Math.abs(now - start))
            if (rows().some(({ row, waits }) => !waits && (row.inert || row.hasAttribute('aria-hidden')))) focusable++
        }
        const now = at()
        return { waiting: waiting.length, targets, heights: targets.map(index => Math.round(document.querySelector(`[data-message="${index}"]`)?.getBoundingClientRect().height ?? -1)),
            kept: keep.index, moved: now === undefined ? null : Math.round(now - start), worst: Math.round(worst), hiddenFrames: focusable, position: Math.round(list.scrollTop),
            left: rows().filter(({ row }) => row.dataset.chatHeightPending || row.dataset.chatMountPending || row.inert || row.hasAttribute('aria-hidden') || row.dataset.chatMeasuringContent || row.style.minHeight).length }
    }, { height, again })
    say(`WAITING ${info.project.name}${query} | ${height} x${again} | ${JSON.stringify(result)} | errors ${JSON.stringify(errors)}`)
})

// Rows held by a scrollbar press are inert. A script draws them again before the press ends.
for (const query of ['', '?whole', '?slow=quick', '?whole&slow=quick']) for (const height of ['300', '700', '300+400']) test(`held rows ${query} ${height}`, async ({ page }, info) => {
    const errors = await open(page, query, 0)
    const held = await page.evaluate(async height => {
        const own = window as unknown as Own
        const list = window.chatPlace.list
        own.reviewReplace = true
        list.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerType: 'mouse' }))
        list.scrollTop = -1500
        await new Promise(resolve => setTimeout(resolve, 400))
        const rows = () => [...document.querySelectorAll<HTMLElement>('[data-chat-height-pending]')]
        const before = rows().map(row => [Number(row.dataset.chatViewportIndex), row.inert, !!row.querySelector('[data-message]')])
        const targets = before.map(([index]) => index as number)
        own.reviewHeights = Object.fromEntries(targets.map(index => [index, height]))
        own.reviewRefreshed = []
        own.reviewReload(targets)
        await new Promise(resolve => setTimeout(resolve, 500))
        return { before, during: rows().map(row => [Number(row.dataset.chatViewportIndex), row.inert]), refreshed: own.reviewRefreshed.length, targets }
    }, height)
    const result = await page.evaluate(async targets => {
        const top = [...document.querySelectorAll<HTMLElement>('[data-message]')].filter(row => !row.closest('[data-chat-height-pending]') && row.getBoundingClientRect().bottom > 0 && row.getBoundingClientRect().top < 700)
            .sort((a, b) => a.getBoundingClientRect().top - b.getBoundingClientRect().top)[0]
        const index = top?.dataset.message, start = top?.getBoundingClientRect().top ?? 0
        window.dispatchEvent(new PointerEvent('pointerup'))
        let worst = 0
        const until = performance.now() + 1200
        while (performance.now() < until) {
            await new Promise(resolve => requestAnimationFrame(() => setTimeout(resolve)))
            const now = index && document.querySelector(`[data-message="${index}"]`)
            if (now) worst = Math.max(worst, Math.abs(now.getBoundingClientRect().top - start))
        }
        const rows = [...document.querySelectorAll<HTMLElement>('[data-chat-viewport-index]')]
        const focus = targets.map(index => {
            const element = document.querySelector<HTMLElement>(`[data-message="${index}"]`)
            if (!element) return null
            const button = document.createElement('button')
            element.append(button)
            button.focus({ preventScroll: true })
            return document.activeElement === button
        })
        return { kept: index, worst: Math.round(worst), focus, heights: targets.map(index => Math.round(document.querySelector(`[data-message="${index}"]`)?.getBoundingClientRect().height ?? -1)),
            left: rows.filter(row => row.dataset.chatHeightPending || row.dataset.chatMountPending || row.inert || row.hasAttribute('aria-hidden') || row.dataset.chatMeasuringContent).length }
    }, held.targets)
    say(`HELD ${info.project.name}${query} | ${height} | ${JSON.stringify(held)} | ${JSON.stringify(result)} | errors ${JSON.stringify(errors)}`)
})

// A width change measures a box that the browser skips. A script draws the message again meanwhile, which replaces the box.
for (const when of ['before the width', 'with the width', 'after the width', 'only the script']) test(`auto box, script ${when}`, async ({ page }, info) => {
    await page.setViewportSize({ width: 800, height: 700 })
    await page.goto('/chatPlace.html?whole')
    await page.waitForFunction(() => document.querySelector('[data-message="24"]') && !document.querySelector('[data-chat-height-pending]'))
    await page.addStyleTag({ content: `[data-message="24"] { transform: translateY(-6000px); height: auto !important; line-height: 900px; content-visibility: auto; contain-intrinsic-height: 500px }` })
    const seen = await page.evaluate(async when => {
        const own = window as unknown as Own
        const list = window.chatPlace.list
        own.reviewReplace = true
        own.reviewHeights = {}
        const wait = (time: number) => new Promise(resolve => setTimeout(resolve, time))
        if (when !== 'after the width') own.reviewReload([24])
        if (when === 'before the width') await wait(10)
        if (when !== 'only the script') list.style.width = '650px'
        if (when === 'after the width') { await wait(5); own.reviewReload([24]) }
        await wait(700)
        return { shown: document.querySelector('[data-message="24"]')!.getBoundingClientRect().height, left: document.querySelectorAll('[data-chat-height-pending], [data-chat-measuring-content], [data-chat-measure-auto]').length }
    }, when)
    await page.evaluate(() => window.chatPlace.jump(0))
    await page.waitForFunction(() => !document.querySelector('[data-message="24"]'))
    const gap = await page.evaluate(() => document.querySelector('[data-chat-gap]')!.getBoundingClientRect().height)
    // Messages 6 through 23 are estimates. Messages 25 through 27 were measured at 300 px.
    say(`AUTO ${info.project.name} | script ${when} | ${JSON.stringify(seen)} | noted height of the message ${Math.round(gap - 18 * 256 - 900)} (900 laid out, 500 skipped)`)
})

// A scroll of the reader that is under way when a script draws rows again.
for (const query of ['?slow=quick', '?whole&slow=quick']) for (const input of ['wheel', 'keys']) for (const height of ['300', '700', '300+400']) test(`scroll under way ${query} ${input} ${height}`, async ({ page }, info) => {
    const ends: Record<string, unknown[]> = {}
    let errors: string[] = []
    for (const mode of ['none', 'script']) for (let turn = 0; turn < 3; turn++) {
        errors = errors.concat(await open(page, query, 1500))
        await page.mouse.click(400, 300)
        const start = await page.evaluate(() => window.chatPlace.list.scrollTop)
        await page.evaluate(({ mode, height }) => {
            const own = window as unknown as Own
            const rows = [...document.querySelectorAll<HTMLElement>('[data-message]')].filter(row => row.getBoundingClientRect().top < 700).map(row => Number(row.dataset.message))
            const target = Math.max(...rows) + 1
            const state = window as unknown as { reviewTrace: number[] }
            state.reviewTrace = []
            window.chatPlace.list.addEventListener('scroll', () => {
                if (state.reviewTrace.push(window.chatPlace.list.scrollTop) !== 1 || mode === 'none') return
                setTimeout(() => {
                    own.reviewHeights = { [target]: height }
                    own.reviewRefreshed = []
                    window.chatPlace.variables(false)
                    own.reviewReload([target])
                }, 5)
            })
        }, { mode, height })
        if (input === 'wheel') for (let step = 0; step < 6; step++) { await page.mouse.wheel(0, -100); await page.waitForTimeout(16) }
        else { await page.evaluate(() => { const list = window.chatPlace.list; list.tabIndex = -1; list.focus({ preventScroll: true }) }); for (let step = 0; step < 5; step++) await page.keyboard.press('ArrowUp', { delay: 20 }) }
        await rest(page)
        await page.waitForTimeout(400)
        const end = await page.evaluate(start => {
            const trace = (window as unknown as { reviewTrace: number[] }).reviewTrace
            const back = trace.reduce((most, value, index) => index ? Math.max(most, value - trace[index - 1]) : most, 0)
            return { by: Math.round(window.chatPlace.list.scrollTop - start), back: Math.round(back) }
        }, start)
        ;(ends[mode] ??= []).push(end)
    }
    say(`SCROLL ${info.project.name}${query} | ${input} | ${height} | ${JSON.stringify(ends)} | errors ${JSON.stringify([...new Set(errors)])}`)
})
