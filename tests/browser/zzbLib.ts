import { z, openPage, settle } from './zzLib'
import { many, other, up } from './zzNewLib'
import { add, begin, write } from './zz9Lib'
/** Changes that the page of the main line and the one of the Rust line make in their own way. */
export const put = (page: any, start: number, remove: number, rows: any[]) => page.evaluate(async ([start, remove, rows]: any) => {
    const zz = window.zz as any
    if (zz.put) { zz.put(start, remove, rows); await zz.save(); return }
    if (remove === rows.length && rows.length === 1) zz.replace(start, rows[0]); else { if (remove) zz.removeMany(start, remove); if (rows.length) zz.insert(start, rows[0]) }
}, [start, remove, rows])
export const count = (page: any) => page.evaluate(() => { const zz = window.zz as any; return zz.shown ? zz.shown() : zz.count() })
export const drop = (page: any) => page.evaluate(async () => { const zz = window.zz as any; if (zz.put) { zz.put(zz.shown() - 1, 1, []); zz.streaming(false); zz.as('a', false); await zz.save() } else zz.dropLive() })
/** A chat whose reader went along with a reply until it is `to` px high. */
export async function tall(page: any, to = 1200, options: any = {}) {
    const errors = await openPage(page, { a: many(60, 'text'), b: other }, 'a', { screen: true, paged: true, db: { autoScrollToNewMessage: options.auto ?? true } })
    await z(page, 'header', 80); await settle(page); await up(page, 0); await page.mouse.click(400, 300); await settle(page, 900)
    await add(page, { id: 'own', height: 60, role: 'user', kind: 'text' }); await page.waitForTimeout(500)
    await begin(page, 'r', 48, 'paras'); await write(page, 'r', 120, to, 120, 30, 'paras'); await page.waitForTimeout(500)
    if (options.bottom !== false) await z(page, 'jump', 'bottom'); await page.waitForTimeout(400)
    return errors
}
export const stop = (page: any) => page.evaluate(() => { (window.zz as any).stopWriting = true })
export const iosOnly = (browserName: string) => browserName !== 'webkit'
export const stored = (page: any, id: string, height: number, kind: string) => page.evaluate(async ([id, height, kind]: any) => { const zz = window.zz as any; if (zz.put) { zz.last(id, height, kind); zz.as('a', false); await zz.save() } else await zz.finishLive(height, kind) }, [id, height, kind])
