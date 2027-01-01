import assert from 'node:assert/strict'
import { execFileSync, spawn, spawnSync } from 'node:child_process'
import { createWriteStream, mkdirSync, realpathSync } from 'node:fs'
import { createServer } from 'node:net'
import { homedir } from 'node:os'
import { dirname, join } from 'node:path'
import { createInterface } from 'node:readline'
import { setTimeout as delay } from 'node:timers/promises'
import { App, holdInPage, startHolds, until } from '../app.mjs'
import { installPageTools } from '../page.mjs'
import { observePage } from './observe.mjs'

const alive = pid => { try { process.kill(pid, 0); return true } catch { return false } }

/** The physical footprint of processes, which is what Apple's systems hold against a limit, and its highest value, in bytes. */
export function memoryOf(pids) {
    const read = `import ctypes, json, sys
found = {}
for pid in sys.argv[1:]:
    usage = (ctypes.c_uint64 * 64)()
    if ctypes.CDLL(None, use_errno=True).proc_pid_rusage(int(pid), 4, ctypes.byref(usage)): sys.exit('no usage of %s: %d' % (pid, ctypes.get_errno()))
    found[pid] = {'now': usage[9], 'peak': usage[30]}
print(json.dumps(found))`
    return JSON.parse(execFileSync('python3', ['-c', read, ...pids.map(String)], { encoding: 'utf8' }))
}

/** Runs beside the driver, so that a reading does not hold up the provider that answers in the same process. */
const usageReader = `import ctypes, json, sys, time
system = ctypes.CDLL(None, use_errno=True)
system.mach_absolute_time.restype = ctypes.c_uint64
base = (ctypes.c_uint32 * 2)()
system.mach_timebase_info(ctypes.byref(base))
seconds = base[0] / base[1] / 1e9
for line in sys.stdin:
    found = {}
    for pid in line.split():
        usage = (ctypes.c_uint64 * 64)()
        if system.proc_pid_rusage(int(pid), 4, ctypes.byref(usage)): continue
        found[pid] = {'now': usage[9], 'peak': usage[30], 'cpuMs': (usage[2] + usage[3]) * seconds * 1000, 'written': usage[29], 'toDisk': usage[19],
            'startedAt': (time.time() - (system.mach_absolute_time() - usage[10]) * seconds) * 1000}
    print(json.dumps(found), flush=True)`

let reader
async function readUsage(pids) {
    if (!reader) {
        const child = spawn('python3', ['-c', usageReader], { stdio: ['pipe', 'pipe', 'inherit'] }), waiting = []
        for (const part of [child, child.stdin, child.stdout]) part.unref()
        createInterface({ input: child.stdout }).on('line', line => waiting.shift()(JSON.parse(line)))
        reader = { child, waiting }
    }
    return new Promise(accept => { reader.waiting.push(accept); reader.child.stdin.write(`${pids.join(' ')}\n`) })
}

/** An agent app whose page is a WKWebView, driven through the library that `bridge.m` makes. */
export class AppleApp extends App {
    constructor({ bridge, data, ...options }) {
        super({ ...options, data })
        this.bridge = bridge
        /** Leaves the calls of commands out, so that a measured page does nothing for the driver. */
        this.quiet = !!options.quiet
    }

    /** Starts the process with the variables of the bridge and returns its id. */
    async launch() {
        assert.ok(!this.child, 'The app runs once')
        this.launches += 1
        mkdirSync(this.output, { recursive: true })
        const server = createServer()
        await new Promise((accept, reject) => { server.once('error', reject); server.listen(0, '127.0.0.1', accept) })
        const connected = new Promise(accept => server.once('connection', accept))
        this.launchedAt = Date.now()
        this.child = this.spawn({ RUST_BACKTRACE: '1', RISUNEST_APP_RUN_PORT: String(server.address().port), DYLD_INSERT_LIBRARIES: this.bridge })
        const { child } = this
        this.exited = this.ended(child).then(result => { this.exits.push(result); this.child = undefined; return result })
        const socket = await Promise.race([connected, this.exited.then(result => { throw new Error(`the app ended while it started: ${JSON.stringify(result)}`) }),
            delay(60_000).then(() => { throw new Error('timeout: the bridge of the driver') })])
        server.close()
        await this.attach(socket)
    }

    async attach(socket) {
        this.socket = socket
        this.sequence = 0
        this.pending = new Map()
        this.running = new Map()
        socket.on('error', () => {})
        socket.on('close', () => {
            for (const { reject, action } of this.pending.values()) reject(new Error(`the app is gone during ${action}`))
            this.pending.clear()
        })
        let rest = Buffer.alloc(0)
        socket.on('data', chunk => {
            const lines = chunk.includes(10) ? Buffer.concat([rest, chunk]).toString('utf8').split('\n') : undefined
            if (!lines) { rest = Buffer.concat([rest, chunk]); return }
            rest = Buffer.from(lines.pop())
            for (const line of lines) this.received(JSON.parse(line))
        })
        await until(() => this.act('info'), 'the page of the app', 60_000)
        const source = `${this.quiet ? '' : `(${observePage})();`}(${installPageTools})()`
        await this.act('observe', { source })
        await until(() => this.evaluate('!!globalThis.__TAURI_INTERNALS__?.invoke && !!document.body'), 'the bridge of the app')
        await this.evaluate(`(() => { ${startHolds(this.atStart)}${source} })()`)
        this.atStart = undefined
        const roots = await this.evaluate("globalThis.__TAURI_INTERNALS__.invoke('app_paths_roots')")
        this.checkRoots(roots)
        await this.placed()
    }

    act(action, input = {}, timeoutMs = 60_000) {
        return new Promise((accept, reject) => {
            if (this.socket.closed) { reject(new Error(`the app is gone before ${action}`)); return }
            const id = ++this.sequence
            const timer = setTimeout(() => { this.pending.delete(id); reject(new Error(`timeout of the app: ${action}`)) }, timeoutMs)
            this.pending.set(id, { action, accept: value => { clearTimeout(timer); accept(value) }, reject: error => { clearTimeout(timer); reject(error) } })
            this.socket.write(`${JSON.stringify({ id, action, ...input })}\n`)
        })
    }

    received(message) {
        if (message.id) {
            const waiter = this.pending.get(message.id)
            this.pending.delete(message.id)
            if (message.error !== undefined) waiter?.reject(new Error(message.error.split('\n')[0]))
            else waiter?.accept(message.value)
            return
        }
        const { kind, id, at, ...rest } = JSON.parse(message.event)
        if (kind === 'console') { this.console.push({ at, ...rest }); return }
        if (kind === 'file') { (this.files ??= []).push(rest); return }
        if (kind === 'end') { this.reachedEnd?.(); return }
        if (kind === 'call') {
            const call = { at, bytes: 0, ...rest }
            this.ipc.push(call)
            this.running.set(id, call)
            return
        }
        const call = this.running.get(id)
        if (!call) return
        this.running.delete(id)
        const { answer, bytes = 0, failed, text } = rest
        Object.assign(call, { ms: at - call.at, bytes, ...(answer ? { answer } : {}), ...(failed ? { failed } : {}) })
        if (text !== undefined) { try { call.result = JSON.parse(text) } catch { call.result = text.slice(0, 500) } }
    }

    async evaluate(source, ...values) {
        const expression = typeof source === 'function' ? `(${source})(...${JSON.stringify(values)})` : source
        const text = await this.act('evaluate', { source: `return JSON.stringify(await (${expression}))` }, 120_000)
        return text == null ? undefined : JSON.parse(text)
    }

    /** The few requests of the debugging port that the checks make themselves. */
    async send(method, params) {
        if (method === 'Page.reload') return this.act('reload')
        if (method === 'Page.captureScreenshot') return { data: await this.act('screenshot') }
        if (method === 'Input.dispatchMouseEvent') return this.act('wheel', params)
        if (method === 'Input.imeSetComposition') return this.act('compose', { text: params.text })
        if (method === 'Input.insertText') return this.act('compose', { text: params.text, accepted: true })
        throw new Error(`${method} has no counterpart in a WKWebView`)
    }

    /** WebKit does not collect when it is asked from outside, and it gives no profile of the page's functions. */
    collectGarbage = undefined
    profiled = undefined

    /** WebKit offers no heap snapshot from outside. The memory of the page process says how much, not what. */
    async heap() {
        const { page } = await this.act('info')
        return { usedSize: memoryOf([page])[page].now }
    }

    async memory() {
        const { app, page, gpu, network } = await this.act('info')
        return Object.fromEntries(Object.entries({ app, page, gpu, network }).filter(([, pid]) => pid > 0)
            .map(([name, pid]) => { const { now, peak } = memoryOf([pid])[pid]; return [name, { mb: Math.round(now / 1e6), peakMb: Math.round(peak / 1e6) }] }))
    }

    /**
     * What the processes of the app use now: `mb` of physical footprint and the most it ever was, `cpuMs` since each began, and `writtenMb`, which the
     * app gave to files. `rest` are the processes of WebKit that draw and load for the page.
     */
    async usage() {
        const { app, page, gpu, network } = await this.act('info')
        const found = await readUsage([app, page, gpu, network].filter(pid => pid > 0))
        const sum = pids => pids.reduce((sum, pid) => { const { now = 0, peak = 0, cpuMs = 0 } = found[pid] ?? {}; return { mb: sum.mb + now / 1e6, peakMb: sum.peakMb + peak / 1e6, cpuMs: sum.cpuMs + cpuMs } }, { mb: 0, peakMb: 0, cpuMs: 0 })
        return { app: { ...sum([app]), writtenMb: found[app].written / 1e6, toDiskMb: found[app].toDisk / 1e6 }, page: { ...sum([page]), pid: page }, rest: sum([gpu, network]) }
    }

    /** The wrapper of the page's calls holds the answer back, which on Windows the debugging port does. */
    async endAt(command, answered) {
        const call = new Promise(accept => { this.reachedEnd = accept })
        await this.evaluate((name, late) => { globalThis.__appRunEnd = { command: name, answered: late } }, command, answered)
        const reached = (async () => {
            await Promise.race([call, delay(60_000).then(() => { throw new Error(`timeout: ${command}`) })])
            this.reachedEnd = undefined
            const { exited } = this
            this.kill()
            await exited
            this.exits.pop()
        })()
        return { reached }
    }

    holdAt(commands, options) { return holdInPage(this, commands, options) }

    async placed() {}
}

/** Tells the pages of WebKit that memory is low, after which they collect and drop what they keep for later. This is more than a collection. */
async function lowMemory(command, ...before) {
    execFileSync(command, [...before, ...before.length ? ['notifyutil'] : [], '-p', 'org.WebKit.lowMemory'])
    await delay(8_000)
}

export class MacApp extends AppleApp {
    collectGarbage = () => lowMemory('notifyutil')

    constructor(options) {
        super({ ...options, data: join(homedir(), 'Library/Application Support/RisuNestProfiles-agent', options.profile, 'data') })
    }

    spawn(variables) {
        const child = spawn(this.binary, [`--profile=${this.profile}`], {
            cwd: dirname(this.binary), stdio: ['ignore', 'pipe', 'pipe'], env: { ...process.env, ...variables },
        })
        for (const name of ['stdout', 'stderr']) child[name].pipe(createWriteStream(join(this.output, `${name}-${this.launches}.log`)))
        return child
    }

    ended(child) {
        return new Promise(accept => {
            child.once('error', error => accept({ error: String(error) }))
            child.once('exit', (code, signal) => accept({ code, signal }))
        })
    }

    checkRoots(roots) { assert.equal(roots.data, this.data, 'The app opened its own synthetic profile') }
    async placed() { this.display = await this.act('frame', { left: this.left ?? 0, width: 1400, height: 1000 }) }
    askToClose() { this.act('quit').catch(() => {}) }
    /** Accepts the panel that asks for a file, or cancels it. Another process draws it and takes only real keys, once its content is there. */
    async saveDialog({ cancel = false } = {}) {
        await until(() => this.act('panel'), 'the save panel')
        await until(async () => {
            await delay(1_000)
            if (!await this.act('panel')) return true
            const pressed = spawnSync('osascript', ['-e', `tell application "System Events" to key code ${cancel ? 53 : 36}`], { encoding: 'utf8' })
            assert.equal(pressed.status, 0, pressed.stderr)
            await delay(1_000)
            return !await this.act('panel')
        }, 'the end of the save panel')
    }
    kill() { this.child?.kill('SIGKILL') }
}

/** A call of the simulator that hangs ends here, so that the check names it instead of waiting without an end. */
const callLimitMs = 300_000

export class SimulatorApp extends AppleApp {
    collectGarbage = () => lowMemory('xcrun', 'simctl', 'spawn', this.device)

    constructor(options) {
        super({ ...options, data: '' })
        this.device = options.device
        /** The folder of the app, which is then installed anew without the data of the one before. Without it the app is there already. */
        this.bundle = options.bundle
        // The simulator ends the app, so the time until then says nothing about the app.
        this.endedFromOutside = true
    }

    simctl(...args) { return this.timed(args[0], () => execFileSync('xcrun', ['simctl', ...args], { encoding: 'utf8', timeout: callLimitMs }).trim()) }

    /** A busy machine can take minutes for a call of the simulator, which is no time of the app. */
    timed(name, run) {
        const from = Date.now()
        try { return run() } finally { if (Date.now() - from > 5_000) console.log(`     simctl ${name} took ${Date.now() - from} ms`) }
    }

    spawn(variables) {
        const env = { ...process.env }
        for (const [name, value] of Object.entries(variables)) env[`SIMCTL_CHILD_${name}`] = value
        const output = execFileSync('xcrun', ['simctl', 'launch', ...['stdout', 'stderr'].map(name => `--${name}=${join(this.output, `${name}-${this.launches}.log`)}`),
            this.device, this.binary], { encoding: 'utf8', env, timeout: callLimitMs })
        return { pid: Number(output.trim().split(':').at(-1)) }
    }

    /** The simulator takes its time before it starts the process, which is no time of the app. */
    async launch() {
        if (this.bundle && !this.launches) {
            spawnSync('xcrun', ['simctl', 'uninstall', this.device, this.binary], { timeout: callLimitMs })
            this.simctl('install', this.device, this.bundle)
        }
        await super.launch()
        const { pid } = this.child
        this.launchedAt = (await readUsage([pid]))[pid].startedAt
    }

    /** The simulator takes no finger and no key from outside, so the page is told of one and the list moves, or gets the text as an edit. */
    send(method, params) {
        if (method === 'Input.insertText') return this.evaluate(text => document.execCommand('insertText', false, text), params.text)
        if (method !== 'Input.dispatchMouseEvent') return super.send(method, params)
        return this.evaluate(top => {
            const list = document.querySelector('.default-chat-screen')
            list.dispatchEvent(new Event('touchmove', { bubbles: true }))
            list.scrollBy({ top, behavior: 'instant' })
        }, params.deltaY)
    }

    /** Moves the scroll view of the chat step by step, as the system does for a finger, and tells the page of one. */
    async drag(deltaY) {
        const point = await this.evaluate(() => {
            const list = document.querySelector('.default-chat-screen'), { left, top, width, height } = list.getBoundingClientRect()
            list.dispatchEvent(new Event('touchmove', { bubbles: true }))
            return { x: left + width / 2, y: top + height / 2 }
        })
        await this.act('drag', { ...point, deltaY })
        await delay(200)
    }

    /** The app is no child of the driver, so only its end is seen and no exit code. */
    async ended({ pid }) {
        while (alive(pid)) await delay(100)
        return { code: 0 }
    }

    checkRoots(roots) {
        const container = realpathSync(this.simctl('get_app_container', this.device, this.binary, 'data'))
        assert.ok(realpathSync(roots.data).startsWith(container), 'The app opened the data of its own simulator')
        this.data = roots.data
    }

    /** The app has no close button: it goes to the background and the system ends it later. */
    askToClose() {
        this.background()
        setTimeout(() => this.kill(), 3_000)
    }
    background() { this.simctl('launch', this.device, 'com.apple.Preferences') }
    foreground() { this.simctl('launch', this.device, this.binary) }
    kill() { if (this.child) this.timed('terminate', () => spawnSync('xcrun', ['simctl', 'terminate', this.device, this.binary], { timeout: callLimitMs })) }
}
