import './zzProbeMain'
// Runs one case after another by itself in the web view of iOS and tells the host what it measured.
const zz = window.zz, list: HTMLElement = zz.list
const say = (value: any) => (window as any).webkit?.messageHandlers?.zz?.postMessage(JSON.stringify(value))
const wait = (ms: number) => new Promise(done => setTimeout(done, ms))
const N = 60, last = N - 1
const heightOf = (i: number) => 80 + (i * 97) % 400
const indexOf = (id: string) => Number(id.slice(1))
const rows = (count: number, height: (i: number) => number, prefix = 'm', kind = '', ms = 0) => Array.from({ length: count }, (_, i) => ({ id: `${prefix}${i}`, height: height(i), role: i % 2 ? 'char' : 'user', kind, ms }))
const middle = (at: any) => at.rows[Math.floor(at.rows.length / 2)][0]
const EVENTS: Record<string, (at: any) => any> = {
    touch: () => zz.touch(),
    input: () => zz.composer(160),
    'lower': () => { document.querySelector('main')!.style.height = '60%' },
    'grow in': at => zz.toggle(middle(at), 600),
    'grow last': () => zz.toggle(`m${last}`, heightOf(last) + 400),
    'grow below': at => zz.toggle(`m${Math.min(last, indexOf(at.rows.at(-1)[0]) + 1)}`, 700),
    'grow above': at => zz.toggle(`m${indexOf(at.rows[0][0]) - 1}`, 700),
    'touch, grow in': async at => { zz.touch(); await wait(300); zz.toggle(middle(at), 600) },
    'touch, grow below': async at => { zz.touch(); await wait(300); zz.toggle(`m${Math.min(last, indexOf(at.rows.at(-1)[0]) + 1)}`, 700) },
    'touch, input': async () => { zz.touch(); await wait(300); zz.composer(160) },
    'remove last': () => zz.remove(last),
    'remove in': at => zz.remove(indexOf(middle(at))),
    'remove above': at => zz.remove(indexOf(at.rows[0][0]) - 1),
    'remove below': at => zz.remove(Math.min(last, indexOf(at.rows.at(-1)[0]) + 1)),
    'remove far': () => zz.remove(3),
    'insert far': () => zz.insert(3, { id: 'n', height: 300 }),
    'append late': () => zz.append([{ id: 'n', height: 500, kind: 'late', ms: 300 }]),
    'append 1100': () => zz.append([{ id: 'n', height: 1100 }]),
    'swipe late': () => zz.replace(last, { id: 'n', height: 700, kind: 'late', ms: 300 }),
    'swipe 1100': () => zz.replace(last, { id: 'n', height: 1100 }),
    'opened again, grow last': async () => { zz.switchTo('b'); await zz.settle(300); zz.switchTo('a'); await zz.settle(2600); zz.toggle(`m${last}`, heightOf(last) + 400) },
    'edit last': () => zz.edit(last, { id: `m${last}`, height: heightOf(last) + 300 }),
    'reroll 1100': async () => { zz.remove(last); await wait(350); zz.append([{ id: 'n', height: 1100 }]) },
    'reroll late': async () => { zz.remove(last); await wait(350); zz.append([{ id: 'n', height: 700, kind: 'late', ms: 300 }]) },
    'remove, lower': async () => { zz.remove(last); await wait(400); document.querySelector('main')!.style.height = '60%' },
}
const query = new URLSearchParams(location.search), n = Number(query.get('n') ?? 0), kind = query.get('kind') ?? 'late'
const CASES: [string, number, string][] = []
const ONLY = ['touch', 'input', 'grow in', 'touch, grow in', 'touch, grow below', 'remove last', 'remove above', 'remove far', 'append late', 'swipe late', 'swipe 1100', 'reroll 1100', 'reroll late', 'edit last', 'opened again, grow last']
for (const up of [0, 90, 900]) for (const event of ONLY) CASES.push(['place', up, event])
for (let seed = 1; seed <= 8; seed++) CASES.push(['again', seed, ''])
function rng(seed: number) {
    let a = seed >>> 0
    return () => { a = (a + 0x6D2B79F5) >>> 0; let t = a; t = Math.imul(t ^ (t >>> 15), t | 1); t ^= t + Math.imul(t ^ (t >>> 7), t | 61); return ((t ^ (t >>> 14)) >>> 0) / 4294967296 }
}
const state = () => {
    const m = zz.measure(), box = list.getBoundingClientRect(), row = list.querySelector(`[data-zz-id="${zz.ids().at(-1)}"]`)
    return { top: Math.round(m.scrollTop), height: Math.round(box.height), below: row ? Math.round(row.getBoundingClientRect().bottom - box.bottom) : null, read: m.read?.id ?? null, holes: m.holes, rows: m.visible.map((v: any) => [v.id, Math.round(v.top), Math.round(v.h)]) }
}
const input = () => list.dispatchEvent(new WheelEvent('wheel', { deltaY: -10, bubbles: true }))
async function run() {
    const [scene, up, event] = CASES[n]
    if (scene === 'place') {
        zz.options({ db: { autoScrollToNewMessage: true } })
        zz.setup({ a: rows(N, heightOf, 'm', kind, 120), b: rows(30, () => 150, 'b') }, 'a')
        await zz.settle(600); input(); await wait(50)
        list.scrollTop = -up
        await zz.settle(1500)
        const before = state()
        zz.record()
        await EVENTS[event](before); await zz.settle(1300)
        const after = state(), frames: any[] = zz.stopRecord()
        const seen = before.rows.find((r: any) => r[0] === before.read)
        const path = frames.map(f => { const row = seen && f[3].find((r: any) => r[0] === seen[0]); return row ? Math.round(row[1] - seen[1]) : null })
        zz.touch(); await zz.settle(700)
        say({ scene, n, kind, up, event, before, after, touched: state(), steps: path.filter((p, i) => !i || p !== path[i - 1]).slice(0, 16) })
    } else {
        const next = rng(up * 101 + 60), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1)), kinds = ['', '', 'late', 'slow']
        zz.setup({ a: rows(60, () => int(60, 900)).map(row => ({ ...row, kind: kinds[int(0, 3)], ms: int(60, 700) })), b: rows(30, () => 150, 'b') }, 'a')
        await zz.settle(900); input(); await wait(50)
        list.scrollTop = -int(300, 15000)
        await zz.settle(2000)
        const out: any[] = []
        for (let round = 0; round < 3; round++) {
            const before = zz.measure().read
            zz.switchTo('b'); await zz.settle(round ? 300 : 30)
            zz.switchTo('a'); await zz.settle(2600)
            const row = list.querySelector(`[data-zz-id="${before.id}"]`)
            const back = row ? Math.round(row.getBoundingClientRect().top - list.getBoundingClientRect().top - before.top) : null
            // A deleted message far above, once the place is not held any more.
            const read = zz.measure().read
            zz.remove(1); await zz.settle(1300)
            const then = list.querySelector(`[data-zz-id="${read.id}"]`)
            out.push([back, then ? Math.round(then.getBoundingClientRect().top - list.getBoundingClientRect().top - read.top) : null])
        }
        say({ scene, n, seed: up, out })
    }
}
const next = () => {
    if (n + 1 >= CASES.length) { say({ done: true, cases: CASES.length, agent: navigator.userAgent }); return }
    location.replace(`${location.pathname}?kind=${kind}&n=${n + 1}`)
}
const guard = setTimeout(() => { say({ n, stuck: true }); next() }, 40000)
run().catch(error => say({ n, error: String(error) })).finally(() => { clearTimeout(guard); next() })
