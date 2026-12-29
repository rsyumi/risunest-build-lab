/** Runs in the page before the app's own code and tells the driver what the debugging port tells it on Windows. */
export function observePage() {
    if (globalThis.__appRunObserved) return
    globalThis.__appRunObserved = true
    // The holds that the page before this one asked for.
    try {
        const names = JSON.parse(sessionStorage.getItem('__appRunHolds') ?? '[]')
        sessionStorage.removeItem('__appRunHolds')
        for (const name of names) (globalThis.__appRunHolds ??= {})[name] = []
    } catch { /* a document without storage has none */ }
    // WebKitGTK has no handler for the driver, which fetches the events instead. In a page that went away
    // globalThis is the next page, so each page keeps the list that it made.
    const events = globalThis.__appRunEvents = []
    const post = value => {
        const event = JSON.stringify(value), handler = webkit.messageHandlers.appRun
        if (handler) handler.postMessage(event)
        else events.push(event)
    }
    const prefix = Math.random().toString(36).slice(2)
    let sequence = 0
    const original = globalThis.fetch
    // The app hands out answers that it has read already, and those can be read again.
    const textOf = async answer => answer.clone ? answer.clone().text() : answer.json ? JSON.stringify(await answer.json()) : answer.text?.()
    globalThis.fetch = async (input, init) => {
        const url = typeof input === 'string' ? input : input?.url ?? String(input)
        const command = /^ipc:\/\/localhost\/(.+)$/.exec(url)?.[1]
        if (!command) return original.call(globalThis, input, init)
        const call = { command: decodeURIComponent(command) }
        if (typeof init?.body === 'string') {
            try { call.args = JSON.parse(init.body) } catch { call.raw = init.body.length }
            if (call.args?.probe === 'app-run') return original.call(globalThis, input, init)
            if (init.body.length > 256 * 1024) call.args = undefined
        } else if (init?.body) call.raw = init.body.byteLength
        const id = `${prefix}-${++sequence}`
        post({ kind: 'call', id, at: Date.now(), ...call })
        const held = globalThis.__appRunHolds?.[call.command]
        if (held) await new Promise(accept => held.push(accept))
        const end = globalThis.__appRunEnd
        if (end?.command === call.command) {
            globalThis.__appRunEnd = undefined
            const answer = original.call(globalThis, input, init)
            if (end.answered) await answer
            post({ kind: 'end' })
            return new Promise(() => {})
        }
        try {
            const response = await original.call(globalThis, input, init)
            const answer = response.headers.get('Tauri-Response') ?? undefined
            const wanted = answer === 'error' || /^(?:native_generation_(?!stream|host_exchange|status)|render_display_|pds_commit$|pds_native_receive_recover$|server_sync_lww_(?:push|pull|pending_count)$)/.test(call.command)
            const text = wanted ? await textOf(response) : undefined
            // A display with pictures answers with megabytes, and sending those out holds the app up.
            post({ kind: 'answer', id, at: Date.now(), answer, bytes: Number(response.headers.get('Content-Length') ?? text?.length ?? 0), text: text?.length > 256 * 1024 ? undefined : text })
            return response
        } catch (error) {
            post({ kind: 'answer', id, at: Date.now(), failed: String(error) })
            throw error
        }
    }
    const shown = value => value instanceof Error ? value.stack?.includes(value.message) ? value.stack : `${value}\n${value.stack}` : typeof value === 'object' && value ? (() => { try { return JSON.stringify(value) } catch { return String(value) } })() : String(value)
    for (const [name, type] of [['error', 'error'], ['warn', 'warning'], ['info', 'info'], ['log', 'log']]) {
        const write = console[name]
        console[name] = (...values) => {
            post({ kind: 'console', at: Date.now(), type, text: values.map(shown).join(' ').slice(0, 2_000) })
            write.apply(console, values)
        }
    }
}
