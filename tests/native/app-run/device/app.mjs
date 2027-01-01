import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { connect } from 'node:net'
import { setTimeout as delay } from 'node:timers/promises'
import { AndroidApp } from '../android.mjs'
import { until } from '../app.mjs'
import { PhoneSession } from '../apple/phone.mjs'

const packageName = 'io.github.rsyumi.risunest', port = 18_431
/** The driver runs on the phone itself, as the user of its shell. */
const shellHere = { adb: '/system/bin/sh', env: {}, args: ([kind, ...rest]) => ['-c', `${kind === 'shell' ? '' : `exec ${kind} `}${rest.join(' ')}`] }

/** One question to `relay/Relay.java`. */
const ask = (text, timeoutMs = 5_000) => new Promise((resolve, reject) => {
    const parts = [], socket = connect(port, {
        open: () => socket.write(`${text}\n`), data: part => parts.push(Buffer.from(part)),
        end: () => { clearTimeout(timer); resolve(Buffer.concat(parts).toString()) }, fail: error => { clearTimeout(timer); reject(new Error(error)) },
    })
    const timer = setTimeout(() => { socket.destroy(); reject(new Error(`no answer of the relay to ${text}`)) }, timeoutMs)
})

/** The release build on a phone without root. What the emulator gives to adb, the shell of the phone and the relay do here. */
export class AndroidPhoneApp extends AndroidApp {
    /** `relay` is the APK of the relay, which has the key of the app. */
    constructor({ relay, ...options }) {
        super({ ...options, target: shellHere, display: 'phone' })
        this.relay = relay
    }

    async adb([kind, ...rest], timeout) {
        // Comes right before every start of the activity, and the start of the relay ends the app that runs.
        if (kind === 'reverse') return this.startRelay()
        if (kind === 'forward') return ask(`forward ${/\d+$/.exec(rest[1])[0]}`)
        return super.adb([kind, ...rest], timeout)
    }

    /** The phone keeps its size, and the end of a process is seen without a program that starts five times a second. */
    async shell(command, timeout) {
        if (command.startsWith('wm size')) return ''
        const [, watched] = /^while \[ -d \/proc\/(\d+) \]/.exec(command) ?? []
        if (!watched) return super.shell(command, timeout)
        while (this.runs(watched)) await delay(200)
        return ''
    }
    async attach(port) {
        await super.attach(port)
        // One clock for the driver and the page.
        this.skew = 0
    }
    runs(pid) { try { return !/^State:\s+Z/m.test(readFileSync(`/proc/${pid}/status`, 'utf8')) } catch { return false } }

    async startRelay() {
        await super.shell(`am instrument -e port ${port} ${packageName}.relay/.Relay`, 60_000)
        await until(async () => await ask('hello') === 'ready', 'the relay', 30_000)
        return ''
    }

    /** Installs the app and the relay. Another build of the app is taken away first. */
    async prepare() {
        if (AndroidPhoneApp.installed !== this.binary) {
            for (const name of [packageName, `${packageName}.relay`]) await super.shell(`pm uninstall ${name} || true`)
            for (const apk of [this.binary, this.relay]) await super.shell(`pm install -t -g ${apk}`, 300_000)
            AndroidPhoneApp.installed = this.binary
        }
        if (AndroidPhoneApp.device) return AndroidPhoneApp.device
        await super.shell('input keyevent KEYCODE_WAKEUP; svc power stayon true; wm dismiss-keyguard || true')
        for (const scale of ['window_animation_scale', 'transition_animation_scale', 'animator_duration_scale']) await super.shell(`settings put global ${scale} 0`).catch(() => {})
        // A keyboard would cover the page and mark words in the text fields that the run types into.
        for (const method of (await super.shell('ime list -s')).split(/\s+/).filter(Boolean)) await super.shell(`ime disable ${method}`).catch(() => {})
        // Without it the system can turn to another one that opens a screen of its own a moment later, in front of the app.
        await delay(3_000)
        await super.shell('input keyevent KEYCODE_HOME')
        const text = await super.shell('for name in ro.product.manufacturer ro.product.model ro.build.version.release ro.build.version.sdk ro.soc.model; do getprop $name; done; nproc; grep MemTotal /proc/meminfo; dumpsys webviewupdate | grep "Current WebView package"')
        const [manufacturer, model, release, sdk, soc, cores, memory, webview] = text.split('\n')
        return AndroidPhoneApp.device = { manufacturer, model, release, sdk, soc, cores, memory: memory?.replace(/\s+/g, ' '), webview: webview?.trim() }
    }

    background() { return this.shell('input keyevent KEYCODE_HOME').catch(() => {}) }
    foreground() { return this.shell(`am start -n ${packageName}/.MainActivity`).catch(() => {}) }
    async act(name) {
        assert.equal(name, 'info')
        return this.evaluate(() => ({ width: innerWidth, height: innerHeight }))
    }

    /** Other apps of a phone have pages as well. The one of this app began after it. */
    async renderer() {
        const began = pid => { try { return Number(/^\d+ \(.*\) (.*)$/m.exec(readFileSync(`/proc/${pid}/stat`, 'utf8'))[1].split(' ')[19]) } catch { return 0 } }
        const from = began(this.child.pid)
        const found = (await this.shell('ps -A -o PID,NAME')).split('\n').map(line => line.trim().split(/\s+/)).filter(([pid, name]) => /webview.*:sandboxed_process/.test(name) && began(pid) >= from)
        assert.ok(found.length, 'no page')
        return Number(found.sort(([a], [b]) => began(b) - began(a))[0][0])
    }

    /** What a shell may read of both processes, in MB: memory that only the process holds and has written to, also where the phone has packed it away. */
    async memory() {
        const of = pid => { const text = readFileSync(`/proc/${pid}/status`, 'utf8'), mb = name => Number(new RegExp(`^${name}:\\s+(\\d+) kB`, 'm').exec(text)?.[1] ?? 0) * 1024 / 1e6; return { mb: mb('RssAnon') + mb('VmSwap'), swapMb: mb('VmSwap'), rssMb: mb('VmRSS') } }
        return { app: of(this.child.pid), page: of(await this.renderer()) }
    }
}

/** A phone that measures: its calls are not recorded. */
export class MeasuredAndroidPhoneApp extends AndroidPhoneApp {
    sampleMs = 1_000
    constructor(options) { super({ ...options, quiet: true }) }

    async launch() {
        if (!this.launches) this.device = await this.prepare()
        await super.launch()
    }
    async attach(port) {
        await super.attach(port)
        this.page = await this.renderer()
    }

    async usage() {
        if (!this.runs(this.page)) this.page = await this.renderer()
        const of = pid => {
            const text = readFileSync(`/proc/${pid}/status`, 'utf8'), mb = name => Number(new RegExp(`^${name}:\\s+(\\d+) kB`, 'm').exec(text)?.[1] ?? 0) * 1024 / 1e6
            const [user, system] = /^\d+ \(.*\) (.*)$/m.exec(readFileSync(`/proc/${pid}/stat`, 'utf8'))[1].split(' ').slice(11, 13).map(Number)
            // A tick is 10 ms.
            return { mb: mb('RssAnon') + mb('VmSwap'), cpuMs: (user + system) * 10 }
        }
        const found = { app: of(this.child.pid), page: of(this.page) }
        // Only the app's own user may read this one.
        const written = /^write_bytes: (\d+)/m.exec(await ask(`read /proc/${this.child.pid}/io`).catch(() => ''))
        if (written) found.app.writtenMb = Number(written[1]) / 1e6
        return found
    }

    done() {
        super.done()
        console.log(JSON.stringify({ device: this.device, exits: this.exits }))
    }
}

/** A phone reaches the provider of the driver without help, and its page lies under the sidebar. */
export class AndroidPhoneSession extends PhoneSession {
    constructor(app, route) {
        super(app, route)
        app.origin = () => this.provider.origin
    }
}
