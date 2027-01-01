import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { createWriteStream, existsSync, mkdirSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:net'
import { dirname, join, resolve } from 'node:path'
import { createInterface } from 'node:readline'
import { setTimeout as delay } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'
import { REALM_BLOCKED_URL_PATTERNS } from '../../../scripts/realmBlocklist.mjs'
import { installPageTools } from './page.mjs'

const normal = path => resolve(path).toLowerCase()
const pageUrl = /^https?:\/\/tauri\.localhost(?:\/|$)/
const ipcUrl = /^https?:\/\/ipc\.localhost\/(.+)$/
// The answers that say which route ran, why another one did not and what an earlier process left open.
export const readAnswers = /^(?:native_generation_(?!stream|host_exchange|status)|render_display_|pds_commit$|pds_native_receive_recover$|server_sync_lww_(?:push|pull|pending_count)$)/

export async function until(read, label, timeoutMs = 30_000) {
    const end = Date.now() + timeoutMs
    let last
    for (;;) {
        try {
            const value = await read()
            if (value) return value
            last = undefined
        } catch (error) { last = error }
        if (Date.now() >= end) throw new Error(`timeout: ${label}${last ? ` (${last.message})` : ''}`)
        await delay(50)
    }
}

/** An error with its stack, which begins with the message in some engines and leaves it out in others. */
export const told = error => { const stack = String(error?.stack ?? ''); return stack.includes(error?.message) ? stack : `${error}\n${stack}` }

/** For a page that holds calls back itself: runs in the first document of a start, before the app's own code. One that loads again has no holds. */
export const startHolds = commands => commands ? `if (performance.getEntriesByType('navigation')[0]?.type !== 'reload') globalThis.__appRunHolds = ${JSON.stringify(Object.fromEntries(commands.map(command => [command, []])))};` : ''

/** What `holdAt` does in such a page. With `reload` the page holds the calls once it is loaded again, which only the pages of WebKit can do. */
export async function holdInPage(app, commands, { next = false, reload = false } = {}) {
    if (next) app.atStart = commands
    else if (reload) await app.evaluate(names => sessionStorage.setItem('__appRunHolds', JSON.stringify(names)), commands)
    else await app.evaluate(names => { for (const name of names) (globalThis.__appRunHolds ??= {})[name] = [] }, commands)
    return {
        held: (command, timeoutMs = 60_000) => until(() => app.evaluate(name => globalThis.__appRunHolds?.[name]?.length, command), `the call of ${command}`, timeoutMs),
        pass: command => app.evaluate(name => { for (const release of globalThis.__appRunHolds[name].splice(0)) release() }, command),
        release: command => app.evaluate(name => {
            const held = globalThis.__appRunHolds?.[name]
            if (!held) return
            delete globalThis.__appRunHolds[name]
            for (const release of held) release()
        }, command),
    }
}

/** The shortest strong paths from the roots of a heap snapshot to the strings that contain a token. */
function retainers({ snapshot: { meta }, nodes, edges, strings }, token, limit = 3) {
    const node = Object.fromEntries(meta.node_fields.map((name, index) => [name, index])), nodeSize = meta.node_fields.length
    const edge = Object.fromEntries(meta.edge_fields.map((name, index) => [name, index])), edgeSize = meta.edge_fields.length
    const edgeTypes = meta.edge_types[edge.type]
    const count = nodes.length / nodeSize
    const firstEdge = new Uint32Array(count + 1)
    for (let index = 0; index < count; index++) firstEdge[index + 1] = firstEdge[index] + nodes[index * nodeSize + node.edge_count]
    const via = new Int32Array(count).fill(-1), from = new Int32Array(count).fill(-1)
    const queue = [0]
    from[0] = 0
    for (let head = 0; head < queue.length; head++) {
        const parent = queue[head]
        for (let index = firstEdge[parent]; index < firstEdge[parent + 1]; index++) {
            const type = edgeTypes[edges[index * edgeSize + edge.type]]
            if (type === 'weak') continue
            if (type === 'internal') {
                // The key of a weak map entry holds its value, the table does not.
                const key = / part of key \(.*? @(\d+)\) ->/.exec(strings[edges[index * edgeSize + edge.name_or_index]])
                if (key && Number(key[1]) !== nodes[parent * nodeSize + node.id]) continue
            }
            const child = edges[index * edgeSize + edge.to_node] / nodeSize
            if (from[child] >= 0) continue
            from[child] = parent
            via[child] = index
            queue.push(child)
        }
    }
    const nameOf = index => strings[nodes[index * nodeSize + node.name]].slice(0, 60)
    const paths = []
    for (const target of queue) {
        if (paths.length === limit) break
        if (!nameOf(target).includes(token)) continue
        const path = []
        for (let index = target; index !== 0; index = from[index]) {
            const at = via[index] * edgeSize
            const type = edgeTypes[edges[at + edge.type]], name = edges[at + edge.name_or_index]
            path.unshift(`${type === 'element' || type === 'hidden' ? `[${name}]` : `.${strings[name]}`} ${nameOf(index)}`)
        }
        paths.push(path.join(' > '))
    }
    return paths
}

/** One process that reads the counters of others when it is asked, since each start of a shell costs the machine more than the reading. */
class WindowsMeter {
    constructor() {
        const child = this.child = spawn('powershell', ['-NoProfile', '-File', fileURLToPath(new URL('./windowsUsage.ps1', import.meta.url))], { stdio: ['pipe', 'pipe', 'inherit'], windowsHide: true })
        this.answers = []
        createInterface({ input: child.stdout }).on('line', line => this.answers.shift()?.accept(JSON.parse(line)))
        child.once('exit', code => { for (const { reject } of this.answers.splice(0)) reject(new Error(`the reader of the counters ended with ${code}`)) })
    }
    ask(line) {
        if (this.child.exitCode !== null) throw new Error(`the reader of the counters ended with ${this.child.exitCode}`)
        return new Promise((accept, reject) => { this.answers.push({ accept, reject }); this.child.stdin.write(`${line}\n`) })
    }
}

export async function freePort() {
    const server = createServer()
    await new Promise((accept, reject) => { server.once('error', reject); server.listen(0, '127.0.0.1', accept) })
    const { port } = server.address()
    await new Promise(accept => server.close(accept))
    return port
}

/** The agent app on its own synthetic profile, driven over the WebView2 debugging port. */
export class App {
    /** `quiet` leaves the calls of commands out, so that a measured page does nothing for the driver. */
    constructor({ binary, profile, output, quiet = false, data = resolve(process.env.LOCALAPPDATA ?? '', 'RisuNestProfiles-agent', profile, 'data') }) {
        assert.match(profile, /^agent-[a-z0-9-]{1,24}$/)
        this.binary = binary
        this.profile = profile
        this.output = output
        this.data = data
        this.quiet = quiet
        this.ipc = []
        this.console = []
        this.dialogs = []
        this.failures = []
        this.exits = []
        this.launches = 0
    }

    async launch() {
        assert.ok(!this.child, 'The app runs once')
        this.launches += 1
        mkdirSync(this.output, { recursive: true })
        const port = await freePort()
        const child = spawn(this.binary, [`--profile=${this.profile}`], {
            cwd: dirname(this.binary), stdio: ['ignore', 'pipe', 'pipe'],
            env: { ...process.env, RUST_BACKTRACE: '1', WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${port}` },
        })
        this.child = child
        this.launchedAt = Date.now()
        this.port = port
        for (const name of ['stdout', 'stderr']) child[name].pipe(createWriteStream(join(this.output, `${name}-${this.launches}.log`)))
        this.exited = new Promise(accept => {
            child.once('error', error => accept({ error: String(error) }))
            child.once('exit', (code, signal) => accept({ code, signal }))
        }).then(result => {
            this.exits.push(result)
            this.child = undefined
            return result
        })
        await this.attach(port)
    }

    async attach(port) {
        const target = await until(async () => {
            if (!this.child) throw new Error('the app ended while it started')
            const targets = await (await fetch(`http://127.0.0.1:${port}/json`, { signal: AbortSignal.timeout(1_000) })).json()
            return targets.find(value => value.type === 'page' && pageUrl.test(value.url))
        }, 'the page of the app', 60_000)
        const socket = new WebSocket(`ws://127.0.0.1:${port}/devtools/page/${target.id}`)
        await new Promise((accept, reject) => { socket.onopen = accept; socket.onerror = () => reject(new Error('CDP refused')) })
        this.socket = socket
        this.sequence = 0
        this.pending = new Map()
        this.running = new Map()
        socket.onmessage = event => this.received(JSON.parse(String(event.data)))
        socket.onclose = () => {
            for (const { reject, method } of this.pending.values()) reject(new Error(`CDP closed during ${method}`))
            this.pending.clear()
        }
        await this.observe()
        await this.startHold?.()
        this.startHold = undefined
        await until(() => this.evaluate('!!globalThis.__TAURI_INTERNALS__?.invoke && !!document.body'), 'the bridge of the app')
        // On Android the app refuses every call until it has noticed the start of its page.
        this.own(await until(() => this.evaluate("globalThis.__TAURI_INTERNALS__.invoke('app_paths_roots')"), 'the data directory of the app'))
        await this.send('Page.enable')
        // With it the page writes a preview of every logged object for the driver.
        if (!this.quiet) await this.send('Runtime.enable')
        const source = `(${installPageTools})()`
        await this.send('Page.addScriptToEvaluateOnNewDocument', { source })
        await this.evaluate(source)
    }

    /** Records the calls of commands and keeps the page off RisuRealm. */
    async observe() {
        // An agent build has no RisuRealm in it either way. Without the domain of the network the page reports no request.
        if (!this.quiet) await this.send('Network.enable', { maxPostDataSize: 256 * 1024, maxTotalBufferSize: 64 * 1024 * 1024, maxResourceBufferSize: 16 * 1024 * 1024 })
        await this.send('Network.setBlockedURLs', { urls: REALM_BLOCKED_URL_PATTERNS })
    }

    own(roots) { assert.equal(normal(roots.data), normal(this.data), 'The app opened its own synthetic profile') }

    send(method, params = {}, timeoutMs = 60_000) {
        return new Promise((accept, reject) => {
            const id = ++this.sequence
            const timer = setTimeout(() => { this.pending.delete(id); reject(new Error(`CDP timeout: ${method}`)) }, timeoutMs)
            this.pending.set(id, { method, accept: value => { clearTimeout(timer); accept(value) }, reject: error => { clearTimeout(timer); reject(error) } })
            this.socket.send(JSON.stringify({ id, method, params }))
        })
    }

    received(message) {
        if (message.id) {
            const waiter = this.pending.get(message.id)
            this.pending.delete(message.id)
            if (message.error) waiter?.reject(new Error(`CDP ${waiter.method}: ${message.error.message}`))
            else waiter?.accept(message.result)
            return
        }
        const { method, params } = message
        if (method === 'Fetch.requestPaused') {
            if (params.request.method === 'OPTIONS') this.send('Fetch.continueRequest', { requestId: params.requestId }).catch(() => {})
            else this.paused?.(params.requestId, ipcUrl.exec(params.request.url)?.[1])
        } else if (method === 'Network.requestWillBeSent') {
            const command = ipcUrl.exec(params.request.url)?.[1]
            if (!command || params.request.method === 'OPTIONS') return
            const call = { at: Date.now(), command: decodeURIComponent(command), bytes: 0 }
            const data = params.request.postData
            if (data) {
                try { call.args = JSON.parse(data) } catch { call.raw = data.length }
                if (call.args?.probe === 'app-run') return
            }
            this.ipc.push(call)
            this.running.set(params.requestId, call)
        } else if (method === 'Network.responseReceived') {
            const call = this.running.get(params.requestId)
            if (call) call.answer = params.response.headers['tauri-response'] ?? params.response.headers['Tauri-Response']
        } else if (method === 'Network.loadingFinished' || method === 'Network.loadingFailed') {
            const call = this.running.get(params.requestId)
            if (!call) return
            this.running.delete(params.requestId)
            call.ms = Date.now() - call.at
            call.bytes = params.encodedDataLength ?? 0
            if (params.errorText) call.failed = params.errorText
            if (call.answer === 'error' || readAnswers.test(call.command)) {
                this.send('Network.getResponseBody', { requestId: params.requestId }).then(({ body }) => {
                    try { call.result = JSON.parse(body) } catch { call.result = body.slice(0, 500) }
                }).catch(() => {})
            }
        } else if (method === 'Runtime.consoleAPICalled') {
            const fields = ({ preview }) => preview?.properties?.map(({ name, value }) => `${name}: ${value}`).join(', ')
            const text = params.args.map(value => value.value ?? (value.description === 'Object' && fields(value) ? `{ ${fields(value)} }` : value.description) ?? value.type).join(' ')
            this.console.push({ at: Date.now(), type: params.type, text: String(text).slice(0, 2_000) })
        } else if (method === 'Runtime.exceptionThrown') {
            const { text, exception } = params.exceptionDetails
            this.console.push({ at: Date.now(), type: 'exception', text: `${text} ${exception?.description ?? exception?.value ?? ''}`.slice(0, 2_000) })
        }
    }

    /** Evaluates an expression, or a function with JSON arguments, in the page. */
    async evaluate(source, ...values) {
        const expression = typeof source === 'function' ? `(${source})(...${JSON.stringify(values)})` : source
        const { result, exceptionDetails } = await this.send('Runtime.evaluate',
            { expression, awaitPromise: true, returnByValue: true, userGesture: true }, 120_000)
        if (exceptionDetails) {
            const { exception, text } = exceptionDetails
            // Tauri refuses with a plain text.
            throw new Error(exception?.description?.split('\n')[0] ?? (typeof exception?.value === 'string' ? exception.value : text))
        }
        return result.value
    }

    /** Calls a command as the page would, left out of the recorded calls. */
    invoke(command, args = {}) {
        return this.evaluate(async (name, input) => {
            try { return await globalThis.__TAURI_INTERNALS__.invoke(name, input) }
            catch (error) { throw new Error(`${name}: ${typeof error === 'string' ? error : JSON.stringify(error)}`) }
        }, command, { ...args, probe: 'app-run' })
    }

    /** Moves what the page tools noted into the run's own record. Called before the document goes away. */
    async collect() {
        const noted = await this.evaluate(() => ({
            dialogs: globalThis.__appRun?.dialogs.splice(0) ?? [], failures: globalThis.__appRun?.failures.splice(0) ?? [],
        }))
        this.dialogs.push(...noted.dialogs)
        this.failures.push(...noted.failures)
        return noted
    }

    async reload() {
        await this.collect()
        const marker = await this.evaluate('globalThis.__appRunDocument = Math.random()')
        await this.send('Page.reload')
        await until(() => this.evaluate(old => globalThis.__appRunDocument !== old && !!globalThis.__appRun, marker), 'the reloaded page')
    }

    async screenshot(name) {
        const { data } = await this.send('Page.captureScreenshot', { format: 'png' })
        const file = join(this.output, `${name}.png`)
        writeFileSync(file, Buffer.from(data, 'base64'))
        return file
    }

    /** Closes the window as its close button does and waits for the process. */
    async close(timeoutMs = 60_000) {
        if (!this.child) return undefined
        await this.collect().catch(() => {})
        this.askToClose()
        const ended = await Promise.race([this.exited, delay(timeoutMs)])
        if (!ended) {
            const evidence = await this.evaluate(() => globalThis.__appRun.modals().map(globalThis.__appRun.text)).catch(String)
            await this.screenshot(`close-${this.launches}`).catch(() => {})
            this.kill()
            await this.exited
            throw new Error(`the app did not close within ${timeoutMs / 1000} s; dialogs: ${JSON.stringify(evidence)}`)
        }
        this.socket.close?.()
        return ended
    }

    askToClose() { spawnSync('taskkill', ['/PID', String(this.child.pid)], { windowsHide: true }) }

    /** Presses Save in the dialog that asks for a file, or cancels it. */
    async saveDialog({ cancel = false } = {}) {
        const pressed = spawn('pwsh', ['-NoProfile', '-File', fileURLToPath(new URL('./saveDialog.ps1', import.meta.url)),
            '-ProcessId', String(this.child.pid), ...(cancel ? ['-Cancel'] : [])], { stdio: 'ignore', windowsHide: true })
        const [code] = await once(pressed, 'exit')
        assert.equal(code, 0, 'no save dialog opened')
    }

    /**
     * Ends the process at the next call of a command: as the core gets it, or once the core has answered and before
     * the page knows. `reached` settles when the process is gone.
     */
    async endAt(command, answered) {
        const call = new Promise(accept => { this.paused = accept })
        await this.send('Fetch.enable', { patterns: [{ urlPattern: `*://ipc.localhost/${command}*`, requestStage: answered ? 'Response' : 'Request' }] })
        const reached = (async () => {
            const requestId = await Promise.race([call, delay(60_000).then(() => { throw new Error(`timeout: ${command}`) })])
            this.paused = undefined
            const { exited } = this
            if (!answered) this.send('Fetch.continueRequest', { requestId }).catch(() => {})
            this.kill()
            await exited
            // This end was wanted, so its exit code says nothing.
            this.exits.pop()
        })()
        return { reached }
    }

    /** Holds the calls of these commands back from the core until each command is released, with `next` from the next start of the app on. */
    async holdAt(commands, { next = false } = {}) {
        const calls = new Map(commands.map(command => [command, []]))
        const start = async () => {
            this.paused = (requestId, command) => calls.get(command)?.push(requestId) ?? this.send('Fetch.continueRequest', { requestId }).catch(() => {})
            await this.send('Fetch.enable', { patterns: commands.map(command => ({ urlPattern: `*://ipc.localhost/${command}*`, requestStage: 'Request' })) })
        }
        if (next) this.startHold = start
        else await start()
        return {
            held: (command, timeoutMs = 60_000) => until(() => calls.get(command)?.length, `the call of ${command}`, timeoutMs),
            // Lets the held calls go on and holds the next ones.
            pass: async command => { for (const requestId of calls.get(command).splice(0)) await this.send('Fetch.continueRequest', { requestId }) },
            release: async command => {
                const held = calls.get(command) ?? []
                if (!calls.delete(command)) return
                for (const requestId of held) await this.send('Fetch.continueRequest', { requestId })
                if (calls.size) return
                this.paused = undefined
                await this.send('Fetch.disable')
            },
        }
    }

    kill() { if (this.child) spawnSync('taskkill', ['/PID', String(this.child.pid), '/T', '/F'], { windowsHide: true }) }

    async restart() {
        const ended = await this.close()
        await this.launch()
        return ended
    }

    /** The distinct texts in the page's heap that the pattern's first group names, after a collection. */
    async heap(pattern) {
        await this.send('HeapProfiler.enable')
        await this.send('HeapProfiler.collectGarbage')
        const { usedSize } = await this.send('Runtime.getHeapUsage')
        const found = new Set()
        const chunks = []
        let carry = ''
        const listen = this.socket.onmessage
        this.socket.onmessage = event => {
            const message = JSON.parse(String(event.data))
            if (message.method !== 'HeapProfiler.addHeapSnapshotChunk') { this.received(message); return }
            chunks.push(message.params.chunk)
            const text = carry + message.params.chunk
            for (const match of text.matchAll(pattern)) found.add(match[1])
            carry = text.slice(-64)
        }
        try { await this.send('HeapProfiler.takeHeapSnapshot', { reportProgress: false }, 180_000) }
        finally { this.socket.onmessage = listen }
        await this.send('HeapProfiler.disable')
        return { usedSize, found, retainers: (token, limit) => retainers(JSON.parse(chunks.join('')), token, limit) }
    }

    /**
     * What the processes of the app use now: `mb` of private memory, `cpuMs` since each began and `writtenMb`, which on Windows counts what the process gave to any handle.
     * `rest` are the other processes of WebView2. The first call after a start looks for the processes, which takes a second.
     */
    async usage() {
        this.meter ??= new WindowsMeter()
        if (this.metered !== this.launches) {
            this.members = await this.meter.ask(`family ${this.child.pid}`)
            this.metered = this.launches
        }
        const { app, page, rest } = this.members
        const found = await this.meter.ask(`usage ${[app, ...page, ...rest].join(' ')}`)
        const sum = pids => pids.reduce((sum, pid) => { const { privateBytes = 0, workingSet = 0, top = 0, cpuMs = 0 } = found[pid] ?? {}; return { mb: sum.mb + privateBytes / 1e6, rssMb: sum.rssMb + workingSet / 1e6, topMb: sum.topMb + top / 1e6, cpuMs: sum.cpuMs + cpuMs } }, { mb: 0, rssMb: 0, topMb: 0, cpuMs: 0 })
        return { app: { ...sum([app]), writtenMb: (found[app]?.written ?? 0) / 1e6 }, page: sum(page), rest: sum(rest) }
    }

    /** Runs something and says in which functions the page spent its own time meanwhile, the longest first. It slows the page, so it is not for a run that is measured. */
    async profiled(run) {
        await this.send('Profiler.enable')
        await this.send('Profiler.setSamplingInterval', { interval: 500 })
        await this.send('Profiler.start')
        const value = await run(), { profile: { nodes, samples, timeDeltas } } = await this.send('Profiler.stop'), own = new Map(), places = new Map()
        samples.forEach((id, index) => own.set(id, (own.get(id) ?? 0) + timeDeltas[index] / 1000))
        for (const { id, callFrame } of nodes) {
            const { functionName, url, lineNumber, columnNumber, scriptId } = callFrame, key = `${scriptId}:${lineNumber}:${columnNumber}:${functionName}`
            const place = places.get(key) ?? { name: functionName, file: url.split('/').at(-1).split('?')[0], lineNumber, columnNumber, scriptId, ms: 0 }
            place.ms += own.get(id) ?? 0
            places.set(key, place)
        }
        const longest = [...places.values()].sort((a, b) => b.ms - a.ms).slice(0, 30)
        await this.send('Debugger.enable')
        for (const place of longest.filter(({ file }) => file)) {
            const { scriptSource } = await this.send('Debugger.getScriptSource', { scriptId: place.scriptId }).catch(() => ({ scriptSource: '' }))
            place.code = scriptSource.split('\n')[place.lineNumber]?.slice(place.columnNumber, place.columnNumber + 200)
        }
        await this.send('Debugger.disable')
        await this.send('Profiler.disable')
        return { value, functions: longest.map(({ name, file, ms, code }) => ({ name, file, ms: Math.round(ms), code })) }
    }

    /** Ends what this run started for the app. */
    done() { this.meter?.child.kill() }

    async collectGarbage() { for (const step of ['enable', 'collectGarbage', 'disable']) await this.send(`HeapProfiler.${step}`) }

    profileExists() { return existsSync(dirname(this.data)) }
}
