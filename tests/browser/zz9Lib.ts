import type { Page } from '@playwright/test'
import { z } from './zzLib'
export const iphone = 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148'
/** What is on the screen of the reader: the place read before, the own message and the replies as [top, bottom under the view], the marker. */
export const mark = (page: Page, place: any, ids: string[] = ['own', 'r']) => page.evaluate(([place, ids]: any) => {
    const zz = window.zz as any, box = zz.list.getBoundingClientRect()
    const of = (id: string) => { const e = [...document.querySelectorAll<HTMLElement>(`[data-zz-id="${id}"]`)].find(e => e.getClientRects().length); if (!e) return null; const r = e.getBoundingClientRect(); return [Math.round(r.top - box.top), Math.round(r.bottom - box.bottom)] }
    const now = zz.whereIs(place)
    return { top: Math.round(zz.list.scrollTop), ...Object.fromEntries(ids.map((id: string) => [id, of(id)])), moved: now === null || !place ? null : Math.round(now - place.top), unread: zz.measure().unread }
}, [place, ids] as any)
export const add = (page: Page, row: any) => page.evaluate(async (row: any) => { const zz = window.zz as any; if (zz.put) { zz.put(zz.shown(), 0, [row]); await zz.save() } else zz.append([row]) }, row)
export const removeLast = (page: Page) => page.evaluate(async () => { const zz = window.zz as any; if (zz.put) { zz.put(zz.shown() - 1, 1, []); await zz.save() } else zz.remove(zz.count() - 1) })
/** A streamed reply, a live row on the Rust line. */
export const begin = (page: Page, id: string, height = 24, kind = 'text') => page.evaluate(([id, height, kind]: any) => { const zz = window.zz as any; zz.kind = kind; if (zz.put) { zz.beginReply(id); if (height > 24) zz.last(id, height, kind) } else zz.startLive(id, height) }, [id, height, kind] as any)
export const write = (page: Page, id: string, from: number, to: number, step = 24, every = 40, kind = 'text') => page.evaluate(async ([id, from, to, step, every, kind]: any) => {
    const zz = window.zz as any; zz.stopWriting = false
    for (let height = from; height <= to && !zz.stopWriting; height += step) { if (zz.put) zz.last(id, height, kind); else zz.grow(height); await new Promise(done => setTimeout(done, every)) }
}, [id, from, to, step, every, kind] as any)
export const finish = (page: Page, id: string, height: number, kind = 'text', ms = 0) => page.evaluate(async ([id, height, kind, ms]: any) => { const zz = window.zz as any; if (zz.put) { zz.last(id, height, kind, ms); zz.streaming(false); await zz.save() } else await zz.finishLive(height, kind, ms) }, [id, height, kind, ms] as any)
export { z }
