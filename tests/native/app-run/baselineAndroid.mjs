import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { createInterface } from 'node:readline'
import { pathToFileURL } from 'node:url'
import { parseArgs } from 'node:util'
import { androidTarget } from '../../../benchmarks/support/androidTarget.mjs'
import { AndroidApp } from './android.mjs'
import { measureBaseline } from './baselineMeasure.mjs'
import { installPageTools } from './page.mjs'
import { Session } from './session.mjs'

// The measuring of `baselineMeasure.mjs` with APKs on a disposable emulator whose shell is root.
// node baselineAndroid.mjs --serial=emulator-5554 --avd=<name> --lines=main:typescript:<apk>,rust:native:<apk> --chat=usual,start --runs=2 --output=<folder>
// `--trace` notes the commands, the frames and the CPU time of the threads, for a run whose figures do not count.
// `--screen=640x450:80` shows the same page with a quarter of the pixels, and `--still` stops the animations of the page. Both tell what the drawing costs.

/**
 * One shell on the emulator that reads the counters of two processes when it is asked, since each new shell costs the machine more than the reading.
 * It says the time of the emulator first, so that every answer also tells how far the two clocks are apart.
 */
class Meter {
    constructor(target) {
        this.child = spawn(target.adb, target.args(['shell', '-T', 'while read -r app page; do echo "@$EPOCHREALTIME"; cat /proc/$app/stat /proc/$app/io /proc/$app/smaps_rollup /proc/$app/status /proc/$page/stat /proc/$page/smaps_rollup /proc/$page/status; echo .; done']),
            { env: target.env, stdio: ['pipe', 'pipe', 'inherit'] })
        this.waiting = []
        this.lines = []
        this.clocks = []
        createInterface({ input: this.child.stdout }).on('line', line => {
            if (line.startsWith('@')) { this.waiting[0].clock(Number(line.slice(1)) * 1000); return }
            if (line !== '.') { this.lines.push(line); return }
            this.waiting.shift().accept(this.lines.splice(0).join('\n'))
        })
        this.child.once('exit', () => { for (const { reject } of this.waiting.splice(0)) reject(new Error('the shell of the meter ended')) })
    }

    ask(pids) {
        return new Promise((accept, reject) => {
            const from = performance.now(), before = performance.timeOrigin + from
            this.waiting.push({ accept, reject, clock: there => {
                const width = performance.now() - from
                this.clocks = [...this.clocks.slice(-9), { width, skew: before + width / 2 - there }]
            } })
            this.child.stdin.write(`${pids.join(' ')}\n`)
        })
    }

    /** How many ms this computer is ahead, by the quickest of the last answers. */
    get clock() { return this.clocks.reduce((best, one) => one.width < best.width ? one : best) }

    async end() {
        if (this.child.exitCode !== null) return
        const ended = once(this.child, 'exit')
        this.child.kill()
        await ended
    }
}

/**
 * Runs in the page. Commands leave it through the bridge of the WebView here, not as requests, so `traceCalls` of `baselineMeasure.mjs` sees none of them.
 * Adds to its list: each command with the time the bridge held the page and what the answer was, every frame as `#frame`, and as `#small` a command that does nothing, ten times a second, with the animations that run.
 */
function traceBridge() {
    if (globalThis.__traced) return
    const add = call => { globalThis.__calls?.push(call); return call }, round = ms => Math.round(ms * 10) / 10
    const about = (command, data) => {
        if (command.startsWith('render_display_')) return { row: Number(/"index":(\d+)/.exec(data)?.[1] ?? -1), ...(data.includes('"live":{') ? { live: 1 } : {}) }
        if (command === 'native_startup_status') return [...new Set(document.getAnimations().filter(({ playState }) => playState === 'running').map(({ animationName, transitionProperty }) => animationName ?? transitionProperty))].join(' ')
        return /^native_generation_(?:status|stream)/.test(command) ? { waits: 1 } : undefined
    }
    const answered = value => {
        if (!value || typeof value !== 'object') return typeof value
        if (value.step) return value.step.value?.kind ?? value.step.kind
        if (value.reason) return `${value.kind} ${value.reason}`
        return value.declined ?? value.failed ?? value.liveReply?.sequence ?? value.state?.kind ?? value.kind ?? value.phase ?? (value.append === undefined ? undefined : `text ${value.sequence} ${value.append.length}${value.closed ? ' closed' : ''}`)
            ?? Object.keys(value).slice(0, 4).join(',')
    }
    const install = () => {
        const bridge = globalThis.ipc, callbacks = globalThis.__TAURI_INTERNALS__?.callbacks
        if (!bridge?.postMessage || !callbacks) return false
        globalThis.__traced = true
        globalThis.ipc = { postMessage(data) {
            const [, command, ok, error] = /^\{"cmd":"([^"]+)","callback":(\d+),"error":(\d+)/.exec(data) ?? []
            if (!command || data.length < 4_096 && data.includes('"probe":"app-run"')) return bridge.postMessage(data)
            const from = performance.now(), call = add([command === 'native_startup_status' ? '#small' : command, Date.now(), undefined, data.length, undefined, undefined, about(command, data)])
            for (const key of [Number(ok), Number(error)]) {
                const settle = callbacks.get(key)
                if (settle) callbacks.set(key, value => {
                    call[2] = round(performance.now() - from)
                    call[4] = String(answered(value)).slice(0, 60)
                    settle(value)
                })
            }
            bridge.postMessage(data)
            call[5] = round(performance.now() - from)
        } }
        let last = performance.now()
        const frame = now => { add(['#frame', Date.now(), round(now - last)]); last = now; requestAnimationFrame(frame) }
        requestAnimationFrame(frame)
        const small = async () => { if (globalThis.__calls) await globalThis.__TAURI_INTERNALS__.invoke('native_startup_status').catch(() => {}); setTimeout(small, 100) }
        void small()
        return true
    }
    if (!install()) { const timer = setInterval(() => { if (install()) clearInterval(timer) }, 1) }
}

/** The agent app as a measurement needs it: its calls are not recorded, and the system says what both processes use. */
export class MeasuredAndroidApp extends AndroidApp {
    // Reading takes the emulator some milliseconds of one processor.
    sampleMs = 1_000

    // It would slow the page during the long reply, whose commands are what a trace is for.
    profiled = undefined

    constructor({ trace, screen, still, ...options }) {
        super({ ...options, quiet: true })
        this.trace = trace
        this.screen = screen
        this.still = still
        this.threads = []
    }

    shell(command, timeout) {
        const [size, density] = this.screen?.split(':') ?? []
        return super.shell(size && command.startsWith('wm size') ? `wm size ${size}; wm density ${density}` : command, timeout)
    }

    /** Every app is a new installation, since each APK has a key of its own. */
    async launch() {
        if (!this.launches) this.device = await this.prepare()
        await super.launch()
    }

    /** The page tools note when the list of the characters is drawn, so they come as soon as the debugger reaches the page. */
    async observe() {
        await super.observe()
        await this.evaluate(`(${installPageTools})()`)
        if (this.trace) await this.evaluate(`(${traceBridge})()`)
        if (this.still) await this.evaluate(() => {
            const sheet = new CSSStyleSheet()
            sheet.replaceSync('*, *::before, *::after { animation: none !important; transition: none !important }')
            document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet]
        })
    }

    async attach(port) {
        await super.attach(port)
        this.members = [this.child.pid, await this.renderer()]
        this.meter ??= new Meter(this.target)
        let text
        for (let index = 0; index < 5; index++) text = await this.meter.ask(this.members)
        this.skew = this.meter.clock.skew
        // When the system started, by its own clock, and with it when it started the process, by the clock of this computer.
        this.booted ??= await this.shell('echo $EPOCHREALTIME; cat /proc/uptime').then(value => { const [now, up] = value.split(/\s+/).map(Number); return (now - up) * 1000 })
        this.launchedAt = this.booted + Number(/^\d+ \(.*\) (.*)$/m.exec(text)[1].split(' ')[19]) * 10 + this.skew
    }

    /**
     * What the processes of the app use now: `mb` of memory that only the process holds and has written to, `pssMb`, `cpuMs` since each began, and `writtenMb` of the app
     * that is on its way to the storage. The app process holds the browser half of the WebView as well, so there are no others.
     */
    async usage() {
        const text = await this.meter.ask(this.members)
        if (this.trace && Date.now() - (this.threads.at(-1)?.at ?? 0) > 5_000) this.threads.push({ at: Date.now(), cpuMs: await this.threadTimes() })
        // Every reading corrects the clock, since the two drift apart within a run.
        this.skew = this.meter.clock.skew
        const parts = text.split(new RegExp(`^(?=${this.members[1]} \\()`, 'm'))
        return Object.fromEntries(['app', 'page'].map((name, index) => {
            const mb = field => Number(new RegExp(`^${field}:\\s+(\\d+) kB`, 'm').exec(parts[index])[1]) * 1024 / 1e6
            // The name of the process stands in brackets and can hold spaces. A tick is 10 ms.
            const [user, system] = /^\d+ \(.*\) (.*)$/m.exec(parts[index])[1].split(' ').slice(11, 13).map(Number)
            const written = /^write_bytes: (\d+)/m.exec(parts[index])
            return [name, { mb: mb('Private_Dirty') + mb('SwapPss'), pssMb: mb('Pss'), topMb: mb('VmHWM'), cpuMs: (user + system) * 10, ...(written ? { writtenMb: Number(written[1]) / 1e6 } : {}) }]
        }))
    }

    /** The CPU time of each thread of the app since it began, those of one name together. */
    async threadTimes() {
        const found = {}
        for (const [, name, rest] of (await this.shell(`cat /proc/${this.members[0]}/task/*/stat 2>/dev/null; true`)).matchAll(/^\d+ \((.*)\) (.*)$/gm)) {
            const [user, system] = rest.split(' ').slice(11, 13).map(Number)
            found[name] = (found[name] ?? 0) + (user + system) * 10
        }
        return found
    }

    done() {
        super.done()
        if (this.trace) writeFileSync(join(this.output, 'threads.json'), JSON.stringify(this.threads))
        const { width, skew } = this.meter?.clock ?? {}
        console.log(JSON.stringify({ device: this.device, clock: { aheadMs: Math.round(skew), withinMs: Math.round(width * 5) / 10 } }))
        this.meter?.end()
    }
}

/** The emulator reaches the provider through the port that the app passes on. */
export class AndroidSession extends Session {
    constructor(app, route) {
        super(app, route)
        app.origin = () => this.provider.origin
    }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
    const { values } = parseArgs({ options: {
        lines: { type: 'string' }, chat: { type: 'string' }, runs: { type: 'string', default: '2' }, sends: { type: 'string', default: '10' }, later: { type: 'string', default: '60' }, output: { type: 'string' },
        display: { type: 'string', default: 'balanced' }, trace: { type: 'boolean', default: false }, screen: { type: 'string' }, still: { type: 'boolean', default: false },
        serial: { type: 'string' }, avd: { type: 'string' }, 'adb-port': { type: 'string', default: '5037' },
    } })
    const target = androidTarget(values)
    const lines = values.lines.split(',').map(line => { const [name, route, ...binary] = line.split(':'); return { name, route, binary: resolve(binary.join(':')) } })
    let failed = false
    for (const chat of values.chat.split(',')) {
        const runs = await measureBaseline({ lines, chat, display: values.display, trace: values.trace, platform: 'android', runs: Number(values.runs), sends: Number(values.sends), laterMs: Number(values.later) * 1000, output: join(resolve(values.output), chat),
            SessionType: AndroidSession, makeApp: ({ binary, output }) => new MeasuredAndroidApp({ target, apk: binary, output, trace: values.trace, screen: values.screen, still: values.still }) })
        failed ||= runs.some(({ error }) => error)
    }
    process.exit(failed ? 1 : 0)
}
