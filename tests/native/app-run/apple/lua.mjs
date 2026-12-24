/** Runs in the page before its first script engine. Notes every call of a Lua handler, and for one that fails where in the Worker that was. */
export function watchLua() {
    if (globalThis.__appRunLua) return
    const watched = globalThis.__appRunLua = { calls: [] }
    const Original = globalThis.Worker
    // The text of an error is all that the Worker hands on, so its place goes into the text.
    const around = address => `
        const placed = error => {
            if (error instanceof RangeError && !error.message.includes(' @@ ')) error.message += ' @@ ' + error.stack
            throw error
        }
        const instantiate = WebAssembly.instantiate
        WebAssembly.instantiate = async (...input) => {
            const made = await instantiate.apply(WebAssembly, input)
            if (!(made instanceof WebAssembly.Instance)) return made
            const exports = {}
            for (const [name, value] of Object.entries(made.exports)) exports[name] = typeof value !== 'function' ? value
                : (...values) => { try { return value(...values) } catch (error) { placed(error) } }
            return { exports }
        }
        // Addresses of the app do not resolve against that of a blob.
        const load = self.fetch
        self.fetch = (input, init) => load.call(self, typeof input === 'string' ? new URL(input, ${JSON.stringify(address)}).href : input, init)
        const early = []
        self.onmessage = event => early.push(event)
        await import(${JSON.stringify(address)})
        for (const event of early) self.onmessage(event)`
    globalThis.Worker = function (address, options) {
        if (!String(address).includes('luaWorker')) return new Original(address, options)
        watched.address = String(address)
        return new Original(URL.createObjectURL(new Blob([around(watched.address)], { type: 'text/javascript' })), { type: 'module' })
    }
    globalThis.Worker.prototype = Original.prototype
    const known = new WeakSet()
    const running = new Map()
    const post = Original.prototype.postMessage
    const length = value => typeof value === 'string' ? value.length : JSON.stringify(value)?.length ?? 0
    Original.prototype.postMessage = function (message, ...rest) {
        const { engine, command } = message ?? {}
        if (command?.kind === 'prepare') watched.prepare = command
        if (['prepare', 'initialize', 'invoke'].includes(command?.kind)) {
            if (!known.has(this)) {
                known.add(this)
                this.addEventListener('message', ({ data }) => {
                    const call = running.get(data.engine)
                    if (!call) return
                    if (data.event.kind === 'call') call.host = data.event.name
                    if (data.event.kind !== 'result') return
                    running.delete(data.engine)
                    if (call.handler === 'editDisplay' && data.event.error === undefined) return
                    watched.calls.push({ ...call, ms: Date.now() - call.at, fatal: data.event.fatal, error: data.event.error?.slice(0, 7_000) })
                })
            }
            running.set(engine, { at: Date.now(), kind: command.kind, handler: command.name === 'callListenMain' ? command.args[0] : command.name,
                lengths: (command.args ?? []).map(length) })
        }
        return post.call(this, message, ...rest)
    }
}

/** How much room a script has: Lua calls that a library function of C makes, one inside the other, and long texts that hold the messages of a request. */
export async function probeLua() {
    const { address, prepare } = globalThis.__appRunLua
    const source = `json = require 'json'
function nested(count)
    if count == 0 then return 0 end
    local reached
    string.gsub('a', 'a', function() reached = nested(count - 1) end)
    return reached + 1
end
function warmed(times) for _ = 1, times do nested(3) end return times end
function read(text) local rows = json.decode(text) rows[#rows].content = rows[#rows].content .. '!' return #json.encode(rows) end`
    const engine = async () => {
        const worker = new Worker(address, { type: 'module' })
        let sequence = 0
        const run = command => new Promise(accept => {
            const number = ++sequence
            const ended = setTimeout(() => accept({ error: 'no answer in 60 s' }), 60_000)
            worker.addEventListener('message', ({ data: { event } }) => {
                if (event.kind === 'result' && event.sequence === number) { clearTimeout(ended); accept(event) }
            })
            worker.postMessage({ engine: 1, command: { ...command, sequence: number } })
        })
        const failed = (await run({ kind: 'prepare', json: prepare.json, names: [], timeout: 60_000 })).error ?? (await run({ kind: 'initialize', source })).error
        if (failed) throw new Error(failed)
        return { invoke: (name, ...args) => run({ kind: 'invoke', name, args }), end: () => worker.terminate() }
    }
    const results = []
    const note = (label, { value, error }) => { results.push([label, error?.slice(0, 1_500) ?? value]); return error === undefined }
    for (const warm of [0, 20_000]) {
        let lua = await engine()
        if (warm) { note(`warm ${warm}`, await lua.invoke('warmed', warm)); await new Promise(done => setTimeout(done, 5_000)) }
        for (const count of [2, 4, 6, 8, 10, 14, 18, 24, 32, 40, 50, 60, 70, 80, 90, 95]) {
            if (!note(`${warm ? 'warm' : 'cold'}, ${count} calls deep`, await lua.invoke('nested', count))) break
        }
        lua.end()
    }
    for (const [count, size] of [[2_000, 200], [4_000, 200], [20_000, 200], [200, 20_000], [4, 1_000_000]]) {
        const lua = await engine()
        const text = JSON.stringify(Array.from({ length: count }, (_, index) => ({ role: index % 2 ? 'assistant' : 'user', content: `${index} "said"\n`.repeat(Math.ceil(size / 10)).slice(0, size) })))
        const from = Date.now()
        note(`${count} rows of ${size}, ${text.length} characters`, await lua.invoke('read', text))
        results.at(-1).push(Date.now() - from)
        lua.end()
    }
    return results
}
