import assert from 'node:assert/strict'
import { execFile, spawn, spawnSync } from 'node:child_process'
import { createWriteStream, mkdirSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { promisify } from 'node:util'
import { REALM_BLOCKED_URL_PATTERNS } from '../../../scripts/realmBlocklist.mjs'
import { App, holdInPage, readAnswers, startHolds, until } from './app.mjs'

const run = promisify(execFile)
const packageName = 'io.github.rsyumi.risunest'
/** Sizes in pixels at one pixel per CSS pixel, and a phone. */
export const displays = { tablet: ['1280x900', '160'], phone: ['1080x2340', '420'] }

/**
 * Runs in the page before the app's own code. Commands reach the core through a bridge that the debugger does not
 * show, so the page itself reports each call and its answer.
 */
function recordBridge(answers, long) {
    if (globalThis.__appRunBridge) return
    const read = new RegExp(answers)
    const from = Math.random().toString(36).slice(2)
    let count = 0
    const note = value => globalThis.__appRunNote?.(JSON.stringify(value))
    const install = () => {
        const bridge = globalThis.ipc, callbacks = globalThis.__TAURI_INTERNALS__?.callbacks
        if (!bridge?.postMessage || !callbacks) return false
        globalThis.__appRunBridge = true
        globalThis.ipc = { postMessage(data) {
            const head = /^\{"cmd":"([^"]+)","callback":(\d+),"error":(\d+)/.exec(data)
            if (head) {
                const command = head[1], id = `${from}-${++count}`, at = Date.now()
                const args = data.length < long ? JSON.parse(data).payload : undefined
                if (args?.probe !== 'app-run') {
                    note({ id, at, command, args, raw: args ? undefined : data.length })
                    for (const [answer, key] of [['ok', Number(head[2])], ['error', Number(head[3])]]) {
                        const settle = callbacks.get(key)
                        if (settle) callbacks.set(key, value => {
                            const ms = Date.now() - at
                            const wanted = answer === 'error' || read.test(command)
                            const text = wanted || command.startsWith('pds_read_') ? JSON.stringify(value) ?? '' : ''
                            note({ id, answer, ms, bytes: text.length, result: !wanted ? undefined : text.length < long ? value : text.slice(0, 500) })
                            settle(value)
                        })
                    }
                }
            }
            const held = head && globalThis.__appRunHolds?.[head[1]]
            if (held) held.push(() => bridge.postMessage(data))
            else bridge.postMessage(data)
        } }
        return true
    }
    if (!install()) { const timer = setInterval(() => { if (install()) clearInterval(timer) }, 1) }
}

/** The agent app on an emulator that this run owns, driven over the debugging socket of its WebView. */
export class AndroidApp extends App {
    /** `quiet` leaves the calls of commands out, so that the page's memory is its own. */
    constructor({ target, apk, output, display = 'tablet', origin, quiet = false }) {
        super({ binary: apk, profile: 'agent-android', output })
        this.target = target
        this.display = display
        this.origin = origin
        this.quiet = quiet
    }

    async adb(args, timeout = 60_000) {
        const { stdout } = await run(this.target.adb, this.target.args(args), { env: this.target.env, timeout, maxBuffer: 256e6 })
        return stdout.trim()
    }
    shell(command, timeout) { return this.adb(['shell', command], timeout) }

    /** Installs the app on the disposable emulator and cuts the guest's own network. */
    async prepare() {
        this.target.assertAvd(await this.adb(['emu', 'avd', 'name']))
        await this.adb(['root']).catch(() => {})
        await this.adb(['wait-for-device'])
        await until(async () => await this.shell('getprop sys.boot_completed') === '1', 'the booted emulator', 300_000)
        assert.equal(await this.shell('id -u'), '0', 'The emulator lets the run read the memory of a sandboxed process')
        // Two builds have debug keys of their own.
        await this.adb(['uninstall', packageName]).catch(() => {})
        await this.adb(['install', '-t', resolve(this.binary)], 300_000)
        await this.shell('cmd connectivity airplane-mode enable')
        for (const scale of ['window_animation_scale', 'transition_animation_scale', 'animator_duration_scale']) await this.shell(`settings put global ${scale} 0`)
        await this.shell('svc power stayon true; wm dismiss-keyguard')
        // A keyboard would cover the page and mark words in the text fields that the run types into. The system turns one
        // on again after `ime disable` as soon as any package changes, so its service is taken away.
        for (const method of (await this.shell('ime list -a -s')).split(/\s+/).filter(Boolean)) await this.shell(`pm disable ${method}`)
        return { webview: /Current WebView package[^\n]*/.exec(await this.shell('dumpsys webviewupdate'))?.[0], release: await this.shell('getprop ro.build.version.release'),
            sdk: await this.shell('getprop ro.build.version.sdk') }
    }

    async pid() { return Number(await this.shell(`pidof -s ${packageName} || true`)) || undefined }

    async launch() {
        assert.ok(!this.child, 'The app runs once')
        mkdirSync(this.output, { recursive: true })
        if (!this.launches) {
            await this.shell(`pm clear ${packageName}`)
            const [size, density] = displays[this.display]
            await this.shell(`wm size ${size}; wm density ${density}`)
            await this.adb(['logcat', '-c'])
            this.log = spawn(this.target.adb, this.target.args(['logcat', '-v', 'epoch']), { env: this.target.env, stdio: ['ignore', 'pipe', 'ignore'] })
            this.log.stdout.pipe(createWriteStream(join(this.output, 'logcat.log')))
        }
        this.launches += 1
        await this.shell(`pm grant ${packageName} android.permission.POST_NOTIFICATIONS`)
        const port = new URL(this.origin()).port
        await this.adb(['reverse', `tcp:${port}`, `tcp:${port}`])
        await this.shell(`am start -W -n ${packageName}/.MainActivity`, 120_000)
        await this.adopt()
    }

    /** Follows the process that runs now, which is another one than `former` after the app started itself again. */
    async adopt(former) {
        const pid = await until(async () => { const value = await this.pid(); return value !== former && value }, 'the process of the app', 120_000)
        this.child = { pid }
        this.wanted = false
        const exited = this.exited = this.shell(`while [ -d /proc/${pid} ]; do sleep 0.2; done`, 0).then(async () => {
            // The list also holds the sandboxed processes that ran the page.
            const info = (await this.shell(`dumpsys activity exit-info ${packageName}`)).split('ApplicationExitInfo #').find(entry => new RegExp(`\\bpid=${pid}\\b`).test(entry)) ?? ''
            // The emulator's own graphics library aborts each time the process exits, so the reason is kept but not judged.
            const result = { code: this.wanted ? 0 : 1, reason: /reason=\d+ \(([^)]+)\)[^\n]*/.exec(info)?.[0].slice(0, 160) }
            this.exits.push(result)
            if (this.exited === exited) this.child = undefined
            return result
        })
        const port = Number(await this.adb(['forward', 'tcp:0', `localabstract:webview_devtools_remote_${pid}`]))
        await this.attach(port)
    }

    async observe() {
        this.paused = requestId => { this.blocked = (this.blocked ?? 0) + 1; this.send('Fetch.failRequest', { requestId, errorReason: 'BlockedByClient' }).catch(() => {}) }
        await this.send('Fetch.enable', { patterns: REALM_BLOCKED_URL_PATTERNS.map(urlPattern => ({ urlPattern })) })
    }

    own(roots) { assert.match(roots.data, new RegExp(`^/data/(?:user/0|data)/${packageName.replaceAll('.', '\\.')}/`), 'The app opened its own data') }

    async attach(port) {
        this.port = port
        await super.attach(port)
        this.calls = new Map()
        const from = Date.now(), there = await this.evaluate('Date.now()')
        // The emulator has a clock of its own.
        this.skew = Math.round((from + Date.now()) / 2) - there
        // It drifts from the one of this process within a run.
        this.slack = 250
        if (this.quiet) return
        await this.send('Runtime.addBinding', { name: '__appRunNote' })
        const source = `(${recordBridge})(${JSON.stringify(readAnswers.source)}, 262144)`
        await this.send('Page.addScriptToEvaluateOnNewDocument', { source })
        await this.evaluate(startHolds(this.atStart) + source)
        this.atStart = undefined
    }

    received(message) {
        if (message.method !== 'Runtime.bindingCalled' || message.params.name !== '__appRunNote') return super.received(message)
        const { id, ...value } = JSON.parse(message.params.payload)
        if (value.command) {
            const call = { ...value, at: value.at + this.skew, bytes: 0 }
            this.calls.set(id, call)
            this.ipc.push(call)
        } else {
            Object.assign(this.calls.get(id) ?? {}, value)
            this.calls.delete(id)
        }
    }

    async collect() {
        const at = [this.dialogs.length, this.failures.length]
        const noted = await super.collect()
        for (const entry of [...this.dialogs.slice(at[0]), ...this.failures.slice(at[1])]) entry.at += this.skew
        return noted
    }

    /** Leaves the app as a user does, with Back pressed twice, and waits for the process. */
    async close(timeoutMs = 60_000) {
        if (!this.child) return undefined
        await this.collect().catch(() => {})
        const { exited } = this, end = Date.now() + timeoutMs
        this.wanted = true
        let ended
        while (!ended && Date.now() < end) {
            for (let press = 0; press < 2; press++) { await this.shell('input keyevent KEYCODE_BACK'); await delay(400) }
            ended = await Promise.race([exited, delay(15_000)])
        }
        if (!ended) {
            const evidence = await this.evaluate(() => globalThis.__appRun.modals().map(globalThis.__appRun.text)).catch(String)
            await this.screenshot(`close-${this.launches}`).catch(() => {})
            this.kill()
            await exited
            throw new Error(`the app did not close within ${timeoutMs / 1000} s; dialogs: ${JSON.stringify(evidence)}`)
        }
        this.socket.close()
        return ended
    }

    kill() {
        this.wanted = true
        if (this.child) spawnSync(this.target.adb, this.target.args(['shell', 'am', 'force-stop', packageName]), { env: this.target.env, timeout: 30_000 })
    }

    endAt() { throw new Error('not available on Android') }
    holdAt(commands, options) { return holdInPage(this, commands, options) }
    profileExists() { return false }
    /** Ends what this run started for the app. */
    done() { this.log?.kill() }

    /** The sandboxed process that runs the page. */
    async renderer() {
        const found = (await this.shell('ps -A -o PID,NAME')).split('\n').map(line => line.trim().split(/\s+/)).filter(([, name]) => /webview.*:sandboxed_process/.test(name))
        assert.equal(found.length, 1, `renderers: ${JSON.stringify(found)}`)
        return Number(found[0][0])
    }

    /** Memory in MB of the app process and of the page's process, without asking the page. */
    async memory() {
        const of = async pid => {
            const text = await this.shell(`cat /proc/${pid}/smaps_rollup /proc/${pid}/status`)
            const mb = name => { const value = new RegExp(`^${name}:\\s+(\\d+) kB`, 'm').exec(text); return value ? Math.round(Number(value[1]) / 102.4) / 10 : undefined }
            return { pss: mb('Pss'), private: Math.round((mb('Private_Dirty') + mb('Private_Clean') + mb('SwapPss')) * 10) / 10, dirty: mb('Private_Dirty'), rss: mb('VmRSS') }
        }
        return { app: await of(this.child.pid), renderer: await of(await this.renderer()) }
    }

    /** Presses the button of the system's file dialog that keeps the suggested name. */
    async saveFile() {
        const button = await until(async () => {
            // The file of an earlier dialog would stay when this one cannot be read yet.
            await this.shell('rm -f /sdcard/app-run.xml; uiautomator dump /sdcard/app-run.xml')
            const xml = await this.shell('cat /sdcard/app-run.xml')
            return /<node\b[^>]*resource-id="android:id\/button1"[^>]*>/.exec(xml)?.[0]
        }, 'the file dialog', 60_000)
        const [left, top, right, bottom] = /bounds="\[(\d+),(\d+)\]\[(\d+),(\d+)\]"/.exec(button).slice(1).map(Number)
        await this.shell(`input tap ${Math.round((left + right) / 2)} ${Math.round((top + bottom) / 2)}`)
    }

    /** How the system treats the app now. */
    async standing() {
        const text = await this.shell(`dumpsys activity processes ${packageName}`)
        const services = await this.shell(`dumpsys activity services ${packageName}`)
        const pick = pattern => pattern.exec(text)?.[1]
        return { state: pick(/curProcState=(\d+)/), adj: pick(/\bcur=(-?\d+)/), frozen: pick(/isFrozen=(\w+)/), service: /isForeground=true/.test(services) }
    }
}
