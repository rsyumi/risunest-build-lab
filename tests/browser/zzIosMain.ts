import './zzProbeMain'
// Runs one case after another by itself in the web view of iOS and tells the host what it measured.
const zz = window.zz
const say = (value: any) => (window as any).webkit?.messageHandlers?.zz?.postMessage(JSON.stringify(value))
const wait = (ms: number) => new Promise(done => setTimeout(done, ms))
const N = 60, heightOf = (i: number) => 80 + (i * 97) % 400
const rows = (count: number, height: (i: number) => number, prefix = 'm', kind = '', ms = 0) => Array.from({ length: count }, (_, i) => ({ id: `${prefix}${i}`, height: height(i), role: i % 2 ? 'char' : 'user', kind, ms }))
const query = new URLSearchParams(location.search), n = Number(query.get('n') ?? 0)
const CASES: any[][] = []
for (const by of [0, 20]) for (const away of ['nothing', 'append 1100', 'narrower']) CASES.push(['screen', by, 'text', away])
for (let round = 0; round < 8; round++) for (const by of [200, 900]) for (const gap of [100, 900]) for (const what of ['nothing', 'input']) CASES.push(['stream', by, gap, what])
function rng(seed: number) {
    let a = seed >>> 0
    return () => { a = (a + 0x6D2B79F5) >>> 0; let t = a; t = Math.imul(t ^ (t >>> 15), t | 1); t ^= t + Math.imul(t ^ (t >>> 7), t | 61); return ((t ^ (t >>> 14)) >>> 0) / 4294967296 }
}
const at = () => ({ top: Math.round(zz.list.scrollTop), reading: zz.reading(), holes: zz.measure().holes })
const shift = (before: any) => { const now = zz.whereIs(before.reading); return now === null ? null : Math.round(now - before.reading.top) }
const input = () => zz.list.dispatchEvent(new WheelEvent('wheel', { deltaY: -10, bubbles: true }))
const width = (value: string) => { document.querySelector('main')!.style.width = value }
const other = rows(30, () => 150, 'b')
async function to(by: number) { input(); await wait(50); zz.list.scrollTop = -by; await zz.settle(1300) }
async function run() {
    const [scene, a, b, c] = CASES[n]
    if (scene === 'paras') {
        const next = rng(a * 17), int = (x: number, y: number) => x + Math.floor(next() * (y - x + 1))
        zz.setup({ a: rows(40, () => int(1500, 4000), 'm', 'paras'), b: other }, 'a', true)
        await zz.settle(700)
        await zz.jump('to', int(15, 25)); await zz.settle(1300)
        input(); await wait(50); zz.list.scrollTop += int(1700, 2600); await zz.settle(1300)
        if (b === 'commit') { zz.remove(3); await zz.settle(1600) }
        if (b === 'reopened') { zz.switchTo('b'); await zz.settle(300); zz.switchTo('a'); await zz.settle(2200) }
        const before = at()
        zz.record()
        if (c === 'narrower') width('65%')
        else if (c === 'slides') for (let w = 98; w >= 65; w -= 3) { width(`${w}%`); await wait(16) }
        else zz.toggle(before.reading.id, 300)
        await zz.settle(1600)
        const frames: any[] = zz.stopRecord(), moved = shift(before), after = at()
        width(''); await zz.settle(1600)
        say({ scene, n, seed: a, prior: b, what: c, moved, back: shift(before), before, after, path: frames.map(f => f[5] && `${f[5].id}.${f[5].para}:${Math.round(f[5].top)}`).filter((p, i, all) => !i || p !== all[i - 1]).slice(0, 12) })
    } else if (scene === 'screen') {
        zz.setup({ a: rows(N, heightOf, 'm', b, 120), b: other }, 'a', true)
        zz.header(64); await zz.settle(700); await to(a)
        const before = at()
        zz.closeScreen()
        const saved = zz.saved('a')
        await wait(300)
        if (c === 'append 1100') zz.append([{ id: 'n', height: 1100, kind: 'text' }]); else if (c === 'narrower') width('65%')
        await wait(150)
        zz.openScreen(); await zz.settle(2600)
        const back = at(), moved = shift(before)
        zz.toggle('m57', 700); await zz.settle(1300)
        say({ scene, n, by: a, kind: b, away: c, before, saved, back, moved, grown: at() })
    } else {
        zz.options({ db: { autoScrollToNewMessage: a === 0 } })
        zz.setup({ a: rows(N, heightOf, 'm', 'text', 120), b: other }, 'a', true)
        await zz.settle(700); await to(a)
        // The message of the user is stored, and the reply begins soon after it.
        const first = at()
        zz.append([{ id: 'u', height: 80, role: 'user' }]); await wait(b)
        zz.startLive('r', 30)
        const grown = zz.eachGrow(30, 1800, 20, 40)
        await wait(1500)
        const before = at()
        if (c === 'narrower') width('65%'); else if (c === 'input') zz.composer?.(160); else if (c === 'a message goes') zz.remove(5)
        else if (c === 'another chat and back') { zz.switchTo('b'); await wait(500); zz.switchTo('a') }
        await wait(700)
        const after = at(), moved = shift(before)
        await grown; await zz.settle(400)
        const streamed = at(), during = shift(after)
        zz.record()
        await zz.finishLive(1800, '', 0, 200); await zz.settle(1600)
        const frames: any[] = zz.stopRecord()
        say({ scene, n, by: a, gap: b, what: c, path: frames.map(f => [f[0], f[1], f[2], ...f[3].slice(0, 5).map((r: any) => r.join(':'))]).filter((f, i, all) => !i || f.slice(1).join() !== all[i - 1].slice(1).join()).slice(0, 14), sent: shift(first), moved, during, finish: shift(streamed), tops: [first.top, before.top, after.top, streamed.top, at().top], reads: [before.reading, after.reading, streamed.reading, at().reading] })
    }
}
const next = () => {
    if (n + 1 >= CASES.length) { say({ done: true, cases: CASES.length, agent: navigator.userAgent }); return }
    location.replace(`${location.pathname}?n=${n + 1}`)
}
const guard = setTimeout(() => { say({ n, stuck: true }); next() }, 45000)
run().catch(error => say({ n, error: String(error) })).finally(() => { clearTimeout(guard); next() })
