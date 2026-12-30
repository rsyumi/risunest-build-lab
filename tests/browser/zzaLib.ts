import type { Page } from '@playwright/test'
/** The text that the reader has, in every frame that was painted for `ms`: how far it went from where it is now. */
export const frames = (page: Page, ms: number) => page.evaluate(async ms => {
    const zz = window.zz as any, painted = () => new Promise(done => requestAnimationFrame(() => setTimeout(done)))
    await painted()
    const from = zz.reading(), far: number[] = [], end = performance.now() + ms
    while (performance.now() < end) { await painted(); const now = zz.whereIs(from); far.push(now === null ? 9999 : Math.round(now - from.top)) }
    return { from, n: far.length, off: far.filter(x => Math.abs(x) > 3).length, least: Math.min(...far), most: Math.max(...far), last: far.at(-1), top: Math.round(zz.list.scrollTop) }
}, ms)
/** Where the text of `from` is now, after a painted frame. */
export const now = (page: Page, from: any = null) => page.evaluate(async from => {
    await new Promise(done => requestAnimationFrame(() => setTimeout(done)))
    const zz = window.zz as any, is = from && zz.whereIs(from.reading)
    return { top: Math.round(zz.list.scrollTop), reading: zz.reading(), moved: from && is !== null ? Math.round(is - from.reading.top) : null }
}, from)
