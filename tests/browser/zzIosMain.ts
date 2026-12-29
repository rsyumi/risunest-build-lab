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
    'swipe 100, later grow': async () => { zz.replace(last, { id: 'n', height: 100 }); await wait(1600); zz.toggle('n', 400) },
    'swipe 100, later narrower': async () => { zz.replace(last, { id: 'n', height: 100 }); await wait(1600); document.querySelector('main')!.style.width = '65%' },
    'touch, later grow in': async at => { zz.touch(); await wait(1600); zz.toggle(middle(at), 600) },
    narrower: () => { document.querySelector('main')!.style.width = '65%' },
    'touch, narrower': async () => { zz.touch(); await wait(1600); document.querySelector('main')!.style.width = '65%' },
    'narrower and back': async () => { document.querySelector('main')!.style.width = '65%'; await wait(1600); document.querySelector('main')!.style.width = '' },
    'opened again, narrower': async () => { zz.switchTo('b'); await zz.settle(300); zz.switchTo('a'); await zz.settle(2600); document.querySelector('main')!.style.width = '65%' },
    'opened again': async () => { zz.switchTo('b'); await zz.settle(300); zz.switchTo('a') },
    'remove, lower': async () => { zz.remove(last); await wait(400); document.querySelector('main')!.style.height = '60%' },
}
const query = new URLSearchParams(location.search), n = Number(query.get('n') ?? 0), kind = query.get('kind') ?? 'late'
const CASES: [string, number, string][] = []
// A reply as it is written on main: into the pages of a chat or into the whole chat.
type Mode = 'paged' | 'whole'
const begin = (mode: Mode) => { if (mode === 'whole') zz.promote() }
const end = async (mode: Mode) => { zz.streaming(false); await zz.save(); if (mode === 'whole') { await wait(300); zz.demote() } }
let mark = (_: string) => {}
const send = async () => { zz.put(zz.shown(), 0, [{ id: 'u', height: 60, role: 'user' }]); await zz.save(); await wait(400); mark('sent') }
async function reply(to = 600, meanwhile?: () => any) {
    zz.beginReply('r'); await wait(60)
    await zz.stream('r', 48, 192, 24, 40); mark('early')
    if (!meanwhile) { await zz.stream('r', 216, to, 24, 40); return }
    await zz.stream('r', 216, to / 2, 24, 40); await meanwhile(); await zz.stream('r', to / 2 + 24, to, 24, 40)
}
const LIVE: Record<string, (mode: Mode) => Promise<any>> = {
    send: async mode => { begin(mode); await send(); await reply(); zz.last('r', 640); await end(mode) },
    'send, picture at the end': async mode => { begin(mode); await send(); await reply(); zz.last('r', 900, 'late', 300); await end(mode) },
    stop: async mode => { begin(mode); await send(); await reply(312); await end(mode) },
    reroll: async mode => { begin(mode); zz.put(zz.shown() - 1, 1, []); await zz.save(); await wait(250); await reply(); await end(mode) },
    swipe: async mode => { begin(mode); zz.put(zz.shown() - 1, 1, [{ id: 'r', height: 500 }]); await end(mode) },
    'swipe short': async mode => { begin(mode); zz.put(zz.shown() - 1, 1, [{ id: 'r', height: 100 }]); await end(mode) },
    'lower meanwhile': async mode => { begin(mode); await send(); await reply(600, async () => { document.querySelector('main')!.style.height = '60%'; await wait(250) }); await end(mode) },
    'saved meanwhile': async mode => { begin(mode); await send(); await reply(600, () => zz.save()); await end(mode) },
}
const WIDTH = ['narrower', 'touch, narrower', 'narrower and back', 'opened again, narrower', 'swipe 100, later narrower']
if (kind === 'live') for (const mode of ['paged', 'whole']) for (const auto of [1, 0]) for (const up of [0, 20, 90, 900]) for (const action of Object.keys(LIVE)) CASES.push([`live ${mode} ${auto}`, up, action])
const ONLY = kind === 'text' ? WIDTH : query.has('all') ? Object.keys(EVENTS) : ['swipe 100, later grow', 'swipe 100, later narrower', 'touch, later grow in', 'opened again', 'touch', 'input', 'grow in', 'touch, grow in', 'touch, grow below', 'remove last', 'remove above', 'remove far', 'append late', 'swipe late', 'swipe 1100', 'reroll 1100', 'reroll late', 'edit last', 'opened again, grow last']
// A chat that was only opened, with pictures that come late, and what happens while nobody has touched it.
const FRESH: Record<string, () => any> = {
    nothing: () => {},
    again: async () => { zz.switchTo('b'); await zz.settle(200); zz.switchTo('a') },
    'again at once': () => { zz.switchTo('b'); zz.switchTo('a') },
    lower: async () => { document.querySelector('main')!.style.height = '60%'; await wait(300) },
    'lower and back': async () => { document.querySelector('main')!.style.height = '60%'; await wait(400); document.querySelector('main')!.style.height = '' },
    input: () => zz.composer(160),
    append: () => zz.append([{ id: 'n', height: 1100 }]),
    'append late': () => zz.append([{ id: 'n', height: 500, kind: 'late', ms: 300 }]),
    'grow last': () => zz.toggle(zz.ids().at(-1), 900),
    edit: () => zz.edit(zz.ids().length - 1, { id: zz.ids().at(-1), height: 700 }),
    remove: () => zz.remove(zz.ids().length - 1),
    'removed far above': () => zz.remove(1),
    reply: async () => { await send(); await reply(); zz.last('r', 640); await end('paged') },
    'up and button': async () => { input(); await wait(50); list.scrollTop = -4000; await wait(120); await zz.jump('bottom') },
    'up, button, grow last': async () => { input(); await wait(50); list.scrollTop = -4000; await wait(700); await zz.jump('bottom'); await wait(100); zz.toggle(zz.ids().at(-1), 900) },
}
if (kind === 'fresh') for (let seed = 1; seed <= 6; seed++) for (const after of [0, 60, 700]) for (const event of Object.keys(FRESH)) CASES.push([`fresh ${after}`, seed, event])
if (kind !== 'live' && kind !== 'fresh') for (const up of [0, 20, 90, 900]) for (const event of ONLY) CASES.push(['place', up, event])
if (kind !== 'text' && kind !== 'live' && kind !== 'fresh') for (let seed = 1; seed <= 8; seed++) CASES.push(['again', seed, ''])
// One case, traced: ?pick=whole 0,900,send
if (query.has('pick')) { const all = CASES.splice(0); CASES.push(...all.filter(x => `live ${query.get('pick')}` === x.join())) }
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
        zz.record()
        await zz.settle(600); input(); await wait(50)
        list.scrollTop = -up
        await zz.settle(1500)
        const before = state(), begun: any[] = zz.stopRecord()
        const odd = before.top === -up ? undefined : begun.map(f => [f[0], f[1], f[2], ...f[3].slice(0, 4).map((x: any) => x.join())].join(' ')).filter((x, i, all) => !i || x.split(' ').slice(1).join() !== all[i - 1].split(' ').slice(1).join()).slice(0, 40)
        zz.record()
        await EVENTS[event](before); await zz.settle(1300)
        const after = state(), frames: any[] = zz.stopRecord()
        const seen = before.rows.find((r: any) => r[0] === before.read)
        const path = frames.map(f => { const row = seen && f[3].find((r: any) => r[0] === seen[0]); return row ? Math.round(row[1] - seen[1]) : null })
        zz.touch(); await zz.settle(700)
        say({ scene, n, kind, up, event, odd, before, after, touched: state(), steps: path.filter((p, i) => !i || p !== path[i - 1]).slice(0, 16) })
    } else if (scene.startsWith('fresh')) {
        const next = rng(up * 77 + 5), int = (a: number, b: number) => a + Math.floor(next() * (b - a + 1)), kinds = ['', 'late', 'late', 'slow']
        zz.options({ paged: true, db: { autoScrollToNewMessage: true } })
        zz.setup({ a: rows(N, () => int(60, 900)).map(row => ({ ...row, kind: kinds[int(0, 3)], ms: int(40, 500) })), b: rows(30, () => 150, 'b') }, 'a')
        await wait(Number(scene.split(' ')[1]))
        zz.record()
        await FRESH[event](); await zz.settle(2600)
        const after = state(), frames: any[] = zz.stopRecord()
        zz.touch(); await zz.settle(700)
        say({ scene: 'fresh', n, wait: Number(scene.split(' ')[1]), seed: up, event, after, touched: state(), tops: frames.map(f => f[0]).filter((t, i, all) => !i || t !== all[i - 1]).slice(-14) })
    } else if (scene.startsWith('live')) {
        const [, mode, auto] = scene.split(' ')
        zz.options({ paged: true, db: { autoScrollToNewMessage: auto === '1' } })
        zz.setup({ a: rows(N, heightOf), b: rows(30, () => 150, 'b') }, 'a')
        await zz.settle(600); input(); await wait(50)
        list.scrollTop = -up
        await zz.settle(1500)
        const shot = () => { const m = zz.measure(), box = list.getBoundingClientRect(), row = list.querySelector(`[data-zz-id="${zz.lastShown()}"]`)?.getBoundingClientRect(); return { top: Math.round(m.scrollTop), at: row ? [Math.round(row.top - box.top), Math.round(row.bottom - box.bottom)] : null, read: m.read && [m.read.id, Math.round(m.read.top)], rows: m.visible.map((v: any) => [v.id, Math.round(v.top), Math.round(v.h)]) } }
        const marks: any = { before: shot() }
        mark = name => { marks[name] = shot() }
        zz.record()
        await LIVE[event](mode as Mode); await zz.settle(1300)
        const frames: any[] = zz.stopRecord()
        marks.after = shot()
        zz.touch(); await zz.settle(700); marks.touched = shot()
        const read = marks.before.read, path = frames.map(f => { const row = f[3].find((r: any) => r[0] === read[0]); return row ? Math.round(row[1] - read[1]) : null })
        const steps = path.filter((p, i) => !i || p !== path[i - 1])
        say({ scene: 'live', n, engine: 'ios', mode, auto: auto === '1', prior: 'scrolled', up, action: event, marks, steps: steps.length > 14 ? [...steps.slice(0, 7), '..', ...steps.slice(-6)] : steps, holes: frames.filter(f => f[2]).length, errors: [] })
        for (const [i, line] of ((window as any).__log ?? []).slice(-90).entries()) say({ scene: 'trace', i, line })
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
    location.replace(`${location.pathname}?kind=${kind}&n=${n + 1}${query.has('all') ? '&all' : ''}${query.has('pick') ? `&pick=${query.get('pick')}` : ''}`)
}
const guard = setTimeout(() => { say({ n, stuck: true }); next() }, 40000)
run().catch(error => say({ n, error: String(error) })).finally(() => { clearTimeout(guard); next() })
