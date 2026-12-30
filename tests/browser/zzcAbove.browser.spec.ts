import { test } from '@playwright/test'
import { log, rng } from './zzLib'
import { at, shift } from './zzNewLib'
import { iphone } from './zz9Lib'
import { flat, openHtml, settle, z } from './zzcLib'
// A message above the reader is drawn again, beside a height that changes by itself or by a commit. The control has no redraw above.
const N = 60, above = [54, 55, 52]
const CAUSE: Record<string, (page: any, id: number) => Promise<any>> = {
    nothing: async () => {},
    'last grows': page => z(page, 'toggle', 'm59', 556),
    'last shrinks': page => z(page, 'toggle', 'm59', 90),
    'one before grows': page => z(page, 'toggle', 'm58', 556),
    'last taller by commit': page => z(page, 'edit', 59, { id: 'm59', height: 556 }),
    'last taller by commit, late': page => z(page, 'edit', 59, { id: 'm59', height: 556, kind: 'slow', ms: 250 }),
    'last lower by commit, late': page => z(page, 'edit', 59, { id: 'm59', height: 90, kind: 'slow', ms: 250 }),
    'new message': page => z(page, 'append', [{ id: 'n', height: 400 }]),
    input: page => z(page, 'composer', 160),
    'reply': page => page.evaluate(async () => { const zz = window.zz as any; zz.startLive('r', 60); await zz.eachGrow(60, 460, 40, 40) }),
}
const START: Record<string, (page: any) => Promise<any>> = {
    'at the end': async page => { await page.mouse.wheel(0, -300); await settle(page); await page.mouse.wheel(0, 3000); await settle(page, 1500) },
    opened: async page => { await z(page, 'switchTo', 'b'); await settle(page, 400); await z(page, 'switchTo', 'a'); await settle(page, 300) },
    'up 12': async page => { await page.mouse.wheel(0, -300); await settle(page); await page.mouse.wheel(0, 3000); await settle(page); await page.mouse.wheel(0, -12); await settle(page, 1500) },
    'up 300': async page => { await page.mouse.wheel(0, -300); await settle(page, 1500) },
}
function scenes(mode: string) {
    for (const start of Object.keys(START)) for (const cause of Object.keys(CAUSE)) for (const again of ['no', 'before', 'with', 'after 10', 'after 40', 'after 300', 'after 1300', 'slow, before']) test(`above ${mode} ${start} ${cause} ${again}`, async ({ page }) => {
        const errors = await openHtml(page, flat(N), {})
        await START[start](page)
        const before = await at(page)
        await z(page, 'record')
        const redraw = async (kind = '', ms = 0) => { for (const [i, index] of above.entries()) await z(page, 'edit', index, { id: `m${index}`, height: 256 + 90 * (i + 1), kind, ms }) }
        if (again === 'before') await redraw()
        if (again === 'slow, before') { await redraw('slow', 180); await page.waitForTimeout(60) }
        if (again === 'with') await Promise.all([redraw(), CAUSE[cause](page, 0)])
        else await CAUSE[cause](page, 0)
        if (again.startsWith('after')) { await page.waitForTimeout(Number(again.split(' ')[1])); await redraw() }
        await settle(page, 1700)
        const after = await at(page), moved = await shift(page, before), frames: any[] = await z(page, 'stopRecord')
        const id = before.reading?.id, way = frames.map(f => [f[0], f[3].find((r: any) => r[0] === id)?.[1]]).map(([t, y]) => [t, y === undefined ? null : Math.round(y - before.reading.top)]).filter((f, i, all) => !i || f[1] !== all[i - 1][1]).slice(0, 25)
        log({ kind: 'above', engine: test.info().project.name, scene: 'above', mode, start, cause, again, before, after, moved, way, errors: errors.slice(0, 2) })
    })
}
scenes('page')
test.describe('as iOS', () => { test.use({ userAgent: iphone }); test.skip(({ browserName }) => browserName !== 'webkit'); scenes('ios') })
