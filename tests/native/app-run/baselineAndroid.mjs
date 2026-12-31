import { spawn } from 'node:child_process'
import { once } from 'node:events'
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

/**
 * One shell on the emulator that reads the counters of two processes when it is asked, since each new shell costs the machine more than the reading.
 * It says the time of the emulator first, so that every answer also tells how far the two clocks are apart.
 */
class Meter {
    constructor(target) {
        this.child = spawn(target.adb, target.args(['shell', '-T', 'while read -r app page; do echo "@$EPOCHREALTIME"; cat /proc/$app/stat /proc/$app/io /proc/$app/smaps_rollup /proc/$page/stat /proc/$page/smaps_rollup; echo .; done']),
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

/** The agent app as a measurement needs it: its calls are not recorded, and the system says what both processes use. */
export class MeasuredAndroidApp extends AndroidApp {
    // Reading takes the emulator some milliseconds of one processor.
    sampleMs = 1_000

    constructor(options) { super({ ...options, quiet: true }) }

    /** Every app is a new installation, since each APK has a key of its own. */
    async launch() {
        if (!this.launches) this.device = await this.prepare()
        await super.launch()
    }

    /** The page tools note when the list of the characters is drawn, so they come as soon as the debugger reaches the page. */
    async observe() {
        await super.observe()
        await this.evaluate(`(${installPageTools})()`)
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
        // Every reading corrects the clock, since the two drift apart within a run.
        this.skew = this.meter.clock.skew
        const parts = text.split(new RegExp(`^(?=${this.members[1]} \\()`, 'm'))
        return Object.fromEntries(['app', 'page'].map((name, index) => {
            const mb = field => Number(new RegExp(`^${field}:\\s+(\\d+) kB`, 'm').exec(parts[index])[1]) * 1024 / 1e6
            // The name of the process stands in brackets and can hold spaces. A tick is 10 ms.
            const [user, system] = /^\d+ \(.*\) (.*)$/m.exec(parts[index])[1].split(' ').slice(11, 13).map(Number)
            const written = /^write_bytes: (\d+)/m.exec(parts[index])
            return [name, { mb: mb('Private_Dirty') + mb('SwapPss'), pssMb: mb('Pss'), cpuMs: (user + system) * 10, ...(written ? { writtenMb: Number(written[1]) / 1e6 } : {}) }]
        }))
    }

    done() {
        super.done()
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
        display: { type: 'string', default: 'balanced' }, serial: { type: 'string' }, avd: { type: 'string' }, 'adb-port': { type: 'string', default: '5037' },
    } })
    const target = androidTarget(values)
    const lines = values.lines.split(',').map(line => { const [name, route, ...binary] = line.split(':'); return { name, route, binary: resolve(binary.join(':')) } })
    let failed = false
    for (const chat of values.chat.split(',')) {
        const runs = await measureBaseline({ lines, chat, display: values.display, platform: 'android', runs: Number(values.runs), sends: Number(values.sends), laterMs: Number(values.later) * 1000, output: join(resolve(values.output), chat),
            SessionType: AndroidSession, makeApp: ({ binary, output }) => new MeasuredAndroidApp({ target, apk: binary, output }) })
        failed ||= runs.some(({ error }) => error)
    }
    process.exit(failed ? 1 : 0)
}
