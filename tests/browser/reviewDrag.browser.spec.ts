import { test } from './fixture'
import { appendFileSync } from 'node:fs'

type Own = { reviewHeights?: Record<number, string>, reviewReload(indexes: number[]): void, reviewRefreshed: number[], reviewReplace?: boolean }
type Trace = { frames: number[][], given: number, stop: boolean }
test.setTimeout(300_000)
// The mouse holds the scrollbar and moves the list. A script draws the rows again that wait for the end of the press.
for (const query of ['?slow=quick', '?whole&slow=quick']) for (const height of ['none', '300', '700', '300+400', '60']) for (const turn of [1, 2, 3]) test(`drag ${query} ${height} ${turn}`, async ({ page }, info) => {
    const errors: string[] = []
    page.on('pageerror', error => errors.push(error.message))
    await page.setViewportSize({ width: 800, height: 700 })
    await page.goto(`/chatPlace.html${query}`)
    await page.addStyleTag({ content: '.default-chat-screen { padding-left: 60px }' })
    await page.waitForFunction(() => document.querySelector('[data-message="29"]') && !document.querySelector('[data-chat-height-pending], [data-growing]'))
    await page.mouse.move(400, 300)
    await page.mouse.wheel(0, -300)
    await page.waitForTimeout(600)
    await page.mouse.move(20, 600)
    await page.mouse.down()
    await page.evaluate(() => {
        const state = ((window as unknown as { drag: Trace }).drag = { frames: [], given: 0, stop: false })
        const list = window.chatPlace.list
        const view = list.getBoundingClientRect()
        let last: { index: number, top: number, given: number } | undefined
        const frame = () => setTimeout(() => {
            const rows = [...document.querySelectorAll<HTMLElement>('[data-chat-viewport-index]')].map(row => ({ index: Number(row.dataset.chatViewportIndex), waits: !!row.dataset.chatHeightPending, box: row.getBoundingClientRect() }))
            const before = last && rows.find(({ index }) => index === last!.index)
            if (before) state.frames.push([Math.round(before.box.top - last!.top - (state.given - last!.given)), rows.filter(({ waits }) => waits).length, Math.round(list.scrollTop)])
            // The row the reader reads: the first drawn one from the top of the view, else the first one.
            const seen = rows.filter(({ box }) => box.bottom > view.top && box.top < view.bottom).sort((a, b) => a.box.top - b.box.top)
            const next = seen.find(({ waits, box }) => !waits && box.top >= view.top) ?? seen.find(({ waits }) => !waits) ?? seen[0]
            last = next && { index: next.index, top: next.box.top, given: state.given }
            if (!state.stop) requestAnimationFrame(frame)
        })
        requestAnimationFrame(frame)
    })
    let targets: number[] = []
    for (let step = 0; step < 24; step++) {
        await page.mouse.move(20, 600 - step * 2)
        await page.evaluate(() => {
            const state = (window as unknown as { drag: Trace }).drag
            window.chatPlace.list.scrollTop -= 60
            state.given += 60
        })
        await page.waitForTimeout(30)
        if (step === 12) targets = await page.evaluate(height => {
            const own = window as unknown as Own
            const waiting = [...document.querySelectorAll<HTMLElement>('[data-chat-height-pending]')].map(row => Number(row.dataset.chatViewportIndex))
            if (height === 'none') return waiting
            own.reviewReplace = true
            own.reviewHeights = Object.fromEntries(waiting.map(index => [index, height]))
            window.chatPlace.variables(false)
            own.reviewReload(waiting)
            return waiting
        }, height)
    }
    const during = await page.evaluate(() => (window as unknown as { drag: Trace }).drag.frames.length)
    await page.mouse.up()
    await page.waitForTimeout(1000)
    const result = await page.evaluate(({ during, targets }) => {
        const state = (window as unknown as { drag: Trace }).drag
        state.stop = true
        const sum = (frames: number[][]) => ({ jumps: frames.map(([jump]) => jump).filter(jump => Math.abs(jump) > 1), waiting: Math.max(0, ...frames.map(([, waiting]) => waiting)) })
        return { during: sum(state.frames.slice(0, during)), after: sum(state.frames.slice(during)), targets,
            heights: targets.map(index => Math.round(document.querySelector(`[data-message="${index}"]`)?.getBoundingClientRect().height ?? -1)),
            left: [...document.querySelectorAll<HTMLElement>('[data-chat-viewport-index]')].filter(row => row.dataset.chatHeightPending || row.dataset.chatMountPending || row.inert || row.hasAttribute('aria-hidden') || row.dataset.chatMeasuringContent).length }
    }, { during, targets })
    appendFileSync(process.env.EXEC_OUT + '/drag.txt', `DRAG ${info.project.name}${query} | ${height} #${turn} | ${JSON.stringify(result)} | errors ${JSON.stringify(errors)}\n`)
})
