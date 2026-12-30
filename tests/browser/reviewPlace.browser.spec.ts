import { test } from './fixture'
import type { Page } from '@playwright/test'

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

test.setTimeout(600_000)
const main = !!process.env.REVIEW_MAIN
for (const query of main ? ['?slow=quick&pointers', '?whole&slow=quick&pointers'] : ['?slow=quick', '?whole&slow=quick']) test(`rows after a commit of variables ${query}`, async ({ page }, info) => {
    const errors: string[] = []
    page.on('pageerror', error => errors.push(error.message))
    await page.setViewportSize({ width: 800, height: 700 })
    const lines: string[] = []
    for (const up of [250, 2000]) for (const place of ['above, not in view', 'at the top of the view', 'below, in view', 'below, not in view', 'three rows']) {
        for (const height of ['700', '60', '300+400']) for (const mode of main ? ['main'] : ['change', 'base']) {
            await page.goto(`/chatPlace.html${query}`)
            await page.waitForFunction(() => document.querySelector('[data-message="29"]') && !document.querySelector('[data-chat-height-pending], [data-growing]'))
            await page.mouse.move(400, 300)
            await page.mouse.wheel(0, -200)
            await rest(page)
            await page.mouse.wheel(0, 400)
            await rest(page)
            if (up) { await page.mouse.wheel(0, -up); await rest(page) }
            const result = await page.evaluate(async ({ place, height, mode }) => {
                const own = window as unknown as { reviewHeights: Record<number, string>, reviewReload(indexes: number[]): void, reviewRefreshed: number[] }
                const rows = () => [...document.querySelectorAll<HTMLElement>('[data-message]')].map(row => ({ index: Number(row.dataset.message), box: row.getBoundingClientRect() }))
                const seen = rows().filter(({ box }) => box.bottom > 0 && box.top < 700).sort((a, b) => a.index - b.index)
                const top = seen[0].index, last = seen.at(-1)!.index
                const mounted = rows().map(({ index }) => index)
                const targets = (place === 'above, not in view' ? [top - 2] : place === 'at the top of the view' ? [top] : place === 'below, in view' ? [last]
                    : place === 'below, not in view' ? [last + 1] : [top - 2, last, last + 1]).filter(index => mounted.includes(index))
                if (!targets.length) return null
                const at = () => rows().find(({ index }) => index === top)!.box.top
                const bottom = () => window.chatPlace.list.scrollTop
                const start = at(), end = bottom()
                own.reviewHeights = Object.fromEntries(targets.map(index => [index, height]))
                own.reviewRefreshed = []
                const took = window.chatPlace.variables(mode === 'base')
                own.reviewReload(targets)
                let worst = 0, frames = 0
                const until = performance.now() + 700
                while (performance.now() < until) {
                    await new Promise(resolve => requestAnimationFrame(() => setTimeout(resolve)))
                    worst = Math.max(worst, Math.abs(at() - start)); frames++
                }
                return { moved: Math.round(at() - start), worst: Math.round(worst), end: [Math.round(end), Math.round(bottom())], refreshed: own.reviewRefreshed.length, targets: targets.length, took }
            }, { place, height, mode })
            if (result) lines.push(`PLACE ${info.project.name}${query} | ${up} up | ${place} | ${height} | ${mode} | moved ${result.moved} worst ${result.worst} | position ${result.end.join(' to ')} | rows ${result.refreshed}/${result.targets} ${result.took}`)
        }
    }
    console.log(lines.join('\n') + `\nERRORS ${JSON.stringify(errors)}`)
})
