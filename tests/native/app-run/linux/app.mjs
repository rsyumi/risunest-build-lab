import assert from 'node:assert/strict'
import { execFileSync, spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { closeSync, createWriteStream, mkdirSync, openSync, readdirSync, readFileSync, rmSync, writeFileSync, writeSync } from 'node:fs'
import { homedir } from 'node:os'
import { basename, dirname, join } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { freePort, startHolds, until } from '../app.mjs'
import { AppleApp } from '../apple/app.mjs'
import { observePage } from '../apple/observe.mjs'
import { installPageTools } from '../page.mjs'

const read = (pid, name) => { try { return readFileSync(`/proc/${pid}/${name}`, 'utf8') } catch { return '' } }
const nameOf = pid => read(pid, 'comm').trim()

/** A process and all that it started, parents first. */
function family(root) {
    const parents = readdirSync('/proc').filter(entry => /^\d+$/.test(entry)).map(pid => {
        const stat = read(pid, 'stat')
        return [Number(pid), Number(stat.slice(stat.lastIndexOf(')') + 2).split(' ')[1])]
    })
    const found = [root]
    for (const member of found) found.push(...parents.filter(([, parent]) => parent === member).map(([pid]) => pid))
    return found
}

/** The memory that only this process holds and that the system cannot drop, in bytes. */
const memoryOf = pid => Number(/^Private_Dirty:\s+(\d+)/m.exec(readFileSync(`/proc/${pid}/smaps_rollup`, 'utf8'))[1]) * 1024

/** An agent app whose page is a WebKitWebView, driven over WebKitWebDriver on an X display. The library that `bridge.c` makes adds the page tools. */
export class LinuxApp extends AppleApp {
    constructor(options) {
        super({ ...options, data: join(process.env.XDG_DATA_HOME ?? join(homedir(), '.local/share'), 'risunest-profiles-agent', options.profile, 'data') })
    }

    async launch() {
        assert.ok(!this.child, 'The app runs once')
        this.launches += 1
        mkdirSync(this.output, { recursive: true })
        const script = join(this.output, 'page.js'), end = join(this.output, `exit-${this.launches}`), input = join(this.output, `input-${this.launches}`)
        writeFileSync(script, `${startHolds(this.atStart)}${this.quiet ? '' : `(${observePage})();`}(${installPageTools})()`)
        this.atStart = undefined
        execFileSync('mkfifo', [input])
        this.port = await freePort()
        const driver = spawn('WebKitWebDriver', ['--host=127.0.0.1', `--port=${this.port}`], { cwd: dirname(this.binary), stdio: ['ignore', 'pipe', 'pipe'], env: { ...process.env,
            GDK_BACKEND: 'x11', LD_PRELOAD: this.bridge, RISUNEST_APP_RUN_END: end, RISUNEST_APP_RUN_INPUT: input, RISUNEST_APP_RUN_SCRIPT: script, RUST_BACKTRACE: '1', TAURI_WEBVIEW_AUTOMATION: 'true' } })
        this.driver = driver
        for (const name of ['stdout', 'stderr']) driver[name].pipe(createWriteStream(join(this.output, `${name}-${this.launches}.log`)))
        await once(driver, 'spawn')
        await until(() => this.call('GET', '/status'), 'WebKitWebDriver')
        // WebKitWebDriver starts the app, so a shell between them notes how the app ended.
        const browser = { binary: '/bin/sh', args: ['-c', '"$0" "$@"; echo $? > "$RISUNEST_APP_RUN_END"', this.binary, `--profile=${this.profile}`] }
        this.launchedAt = Date.now()
        const { sessionId } = await this.call('POST', '/session', { capabilities: { alwaysMatch: { 'webkitgtk:browserOptions': browser } } })
        this.session = `/session/${sessionId}`
        const pid = family(driver.pid).find(member => nameOf(member) === basename(this.binary).slice(0, 15))
        assert.ok(pid, 'the process of the app')
        this.child = { pid }
        this.exited = until(() => readFileSync(end, 'utf8').trim(), 'the end of the app', Infinity).then(code => {
            const result = { code: Number(code) }
            this.exits.push(result)
            this.child = undefined
            driver.kill('SIGKILL')
            if (this.input !== undefined) closeSync(this.input)
            this.input = undefined
            return result
        })
        this.socket = {}
        this.sequence = 0
        this.running = new Map()
        await this.call('POST', `${this.session}/timeouts`, { script: 20_000, pageLoad: 60_000 })
        await until(() => this.evaluate('!!globalThis.__TAURI_INTERNALS__?.invoke && !!document.body && !!globalThis.__appRun'), 'the bridge of the app')
        // The app has opened its end by now. The pipe needs no name any more.
        this.input = openSync(input, 'a')
        rmSync(input)
        const roots = await this.evaluate("globalThis.__TAURI_INTERNALS__.invoke('app_paths_roots')")
        assert.equal(roots.data, this.data, 'The app opened its own synthetic profile')
        // A window that is not up yet keeps its first size.
        await until(async () => {
            await this.call('POST', `${this.session}/window/rect`, { width: 1600, height: 1000 })
            return await this.evaluate('innerWidth') > 1024
        }, 'a window that is wide enough')
        this.listen(driver)
    }

    async call(method, path, body) {
        const response = await fetch(`http://127.0.0.1:${this.port}${path}`, { method, body: body && JSON.stringify(body), signal: AbortSignal.timeout(65_000) })
        const { value } = await response.json()
        if (!response.ok) throw new Error(`${value?.error}: ${value?.message}`.split('\n')[0])
        return value
    }

    /** One short script. It also brings what the page noted since the last one. */
    async step(script) {
        const { events, ...answer } = await this.call('POST', `${this.session}/execute/async`, { args: [], script: `
            const done = arguments[arguments.length - 1], answers = globalThis.__appRunAnswers ??= {}
            const send = answer => done({ ...answer, events: globalThis.__appRunEvents?.splice(0) ?? [] })
            ${script}` })
        for (const event of events) this.received({ event })
        return answer
    }

    async listen(driver) {
        while (this.driver === driver && this.child) {
            if (!this.reloading && !this.quiet) await this.step('send({})').catch(() => {})
            await delay(100)
        }
    }

    /** The driver runs one script at a time, so a long wait is asked for again and again and leaves room for others. */
    async evaluate(source, ...values) {
        const expression = typeof source === 'function' ? `(${source})(...${JSON.stringify(values)})` : source
        const id = `a${++this.sequence}`
        const wait = `Promise.race([answers.${id}.work, new Promise(accept => setTimeout(accept, 40))]).then(() => {
            const { answer } = answers.${id}
            if (answer) delete answers.${id}
            send(answer ?? { waiting: true })
        })`
        const end = Date.now() + 120_000
        let answer = await this.step(`const own = answers.${id} = {}
            own.work = (async () => JSON.stringify(await (${expression})))().then(value => { own.answer = { value } }, error => { own.answer = { error: String(error?.message ?? error) } })
            ${wait}`)
        while (answer.waiting) {
            if (Date.now() > end) throw new Error('timeout of the page')
            await delay(20)
            answer = await this.step(`if (!answers.${id}) { send({ error: 'the page went away' }); return }
                ${wait}`)
        }
        if (answer.error !== undefined) throw new Error(answer.error.split('\n')[0])
        return answer.value == null ? undefined : JSON.parse(answer.value)
    }

    /** The few requests of the debugging port that the checks make themselves. */
    async send(method, params) {
        if (method === 'Page.reload') {
            // A script that is open while the page goes away gets no answer.
            this.reloading = true
            try {
                await this.step('send({})')
                await this.call('POST', `${this.session}/refresh`, {})
            } finally { this.reloading = false }
            return undefined
        }
        if (method === 'Page.captureScreenshot') return { data: await this.call('GET', `${this.session}/screenshot`) }
        if (method === 'Input.dispatchMouseEvent') {
            const turns = Math.max(1, Math.round(Math.abs(params.deltaY) / 100))
            this.xdotool('mousemove', '--window', this.windows()[0], Math.round(params.x), Math.round(params.y),
                'click', '--repeat', turns, '--delay', 15, params.deltaY < 0 ? 4 : 5)
            return undefined
        }
        if (method === 'Input.imeSetComposition') { writeSync(this.input, `+${params.text}\n`); return undefined }
        if (method === 'Input.insertText') { writeSync(this.input, `=${params.text}\n`); return undefined }
        throw new Error(`${method} has no counterpart in a WebKitWebView`)
    }

    xdotool(...args) { execFileSync('xdotool', args.map(String)) }

    page() { return family(this.child.pid).find(pid => nameOf(pid).startsWith('WebKitWebProc')) }

    /** WebKitGTK offers no heap snapshot from outside. The memory of the page process says how much, not what. */
    async heap() { return { usedSize: memoryOf(this.page()) } }

    async memory() {
        return Object.fromEntries(Object.entries({ app: this.child.pid, page: this.page() }).map(([name, pid]) => [name, { mb: Math.round(memoryOf(pid) / 1e6) }]))
    }

    /** What the processes of the app use now: `mb` of memory that only the process holds and has written to, `pssMb`, `cpuMs` since each began, and `writtenMb` of the app that is on its way to a disk. */
    async usage() {
        if (this.metered !== this.launches) {
            this.members = family(this.child.pid).filter(pid => pid !== this.child.pid)
            this.metered = this.launches
        }
        const page = this.members.find(pid => nameOf(pid).startsWith('WebKitWebProc')), sum = pids => pids.reduce((sum, pid) => {
            const memory = read(pid, 'smaps_rollup'), stat = read(pid, 'stat'), [user = 0, system = 0] = stat.slice(stat.lastIndexOf(')') + 2).split(' ').slice(11, 13).map(Number)
            const mb = name => Number(new RegExp(`^${name}:\\s+(\\d+)`, 'm').exec(memory)?.[1] ?? 0) * 1024 / 1e6
            const top = Number(/^VmHWM:\s+(\d+)/m.exec(read(pid, 'status'))?.[1] ?? 0) * 1024 / 1e6
            return { mb: sum.mb + mb('Private_Dirty'), pssMb: sum.pssMb + mb('Pss'), topMb: sum.topMb + top, cpuMs: sum.cpuMs + (user + system) * 10 }
        }, { mb: 0, pssMb: 0, topMb: 0, cpuMs: 0 })
        const written = Number(/^write_bytes: (\d+)/m.exec(read(this.child.pid, 'io'))?.[1] ?? 0) / 1e6
        return { app: { ...sum([this.child.pid]), writtenMb: written }, page: sum([page]), rest: sum(this.members.filter(pid => pid !== page)) }
    }

    windows() {
        return execFileSync('wmctrl', ['-l', '-p'], { encoding: 'utf8' }).split('\n').map(line => line.split(/\s+/))
            .filter(([, , pid]) => Number(pid) === this.child?.pid).map(([id]) => id)
    }

    askToClose() { for (const id of this.windows()) spawnSync('wmctrl', ['-i', '-c', id]) }

    /** Presses Return in the dialog that asks for a file, once it takes keys, or Escape to cancel it. */
    async saveDialog({ cancel = false } = {}) {
        const dialog = await until(() => { const [, ...others] = this.windows(); return others.at(-1) }, 'the save dialog')
        await delay(1_000)
        execFileSync('wmctrl', ['-i', '-a', dialog])
        await delay(500)
        this.xdotool('key', '--clearmodifiers', cancel ? 'Escape' : 'Return')
        await until(() => !this.windows().includes(dialog), 'the end of the save dialog')
    }

    /** The end of the app ends the driver. A driver whose app never came up goes with all that it started. */
    kill() {
        if (this.child) process.kill(this.child.pid, 'SIGKILL')
        else if (this.driver?.exitCode === null && this.driver.signalCode === null) for (const pid of family(this.driver.pid)) process.kill(pid, 'SIGKILL')
    }
}
