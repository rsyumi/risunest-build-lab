import { mkdirSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { pathToFileURL } from 'node:url'
import { parseArgs } from 'node:util'
import { gzipSync } from 'node:zlib'
import { App, until } from './app.mjs'
import { Run } from './baselineMeasure.mjs'
import { button, chats, exchange, streamed } from './baselineScenes.mjs'

// Which code of the page runs during a send, a streamed reply and the press of a button of a card, how often, for which message and called by what. For finding causes, on Windows; its times are not figures to compare.
// node callCounts.mjs --lines=main:typescript:<binary>,rust:native:<binary> --chat=short,usual --runs=2 --output=<folder>
// Each start leaves `<build>-<chat>-<run>.json.gz`. The sources of the page stand beside it, so that a place in a stack or in the counts can be looked up.

/** Notes each parse of a message's HTML, each new controller of a cancelable work and each call of a command, with the stack of the caller. */
function noteWork() {
    const items = [], stacks = [], known = new Map()
    globalThis.__noted = { items, stacks }
    Error.stackTraceLimit = 80
    const note = (kind, what, size) => {
        const stack = new Error().stack.split('\n').slice(3).map(line => line.trim().replace(/^at /, '')).join('\n')
        if (!known.has(stack)) { known.set(stack, stacks.length); stacks.push(stack) }
        const item = [kind, Math.round((performance.timeOrigin + performance.now()) * 10) / 10, what, size, known.get(stack)]
        items.push(item)
        return item
    }
    const parse = DOMParser.prototype.parseFromString
    DOMParser.prototype.parseFromString = function (value, type) {
        const text = String(value)
        note('parse', /(?:REPLY|ASK)[A-Z0-9]*X|\b[A-Z]\d{4}z/.exec(text)?.[0] ?? `no label: ${text.replace(/<[^>]*>/g, ' ').trim().slice(0, 60)}`, text.length)
        return parse.call(this, value, type)
    }
    globalThis.AbortController = class AbortController extends globalThis.AbortController { constructor() { super(); note('controller') } }
    const original = globalThis.fetch
    globalThis.fetch = async function (input, options) {
        const command = /^(?:https?:\/\/ipc\.localhost|ipc:\/\/localhost)\/(.+)$/.exec(typeof input === 'string' ? input : input?.url ?? '')?.[1], { body } = options ?? {}
        if (!command || (typeof body === 'string' && body.length < 4_096 && body.includes('"probe":"app-run"'))) return original.call(this, input, options)
        const item = note('command', decodeURIComponent(command), body?.length ?? body?.byteLength ?? 0), from = performance.now()
        try { return await original.call(this, input, options) } finally { item.push(Math.round((performance.now() - from) * 10) / 10) }
    }
}

/** Notes the long tasks of the page, which the browser tells by itself. */
function noteTasks() {
    const tasks = globalThis.__tasks = []
    new PerformanceObserver(list => { for (const { startTime, duration } of list.getEntries()) tasks.push([Math.round(performance.timeOrigin + startTime), Math.round(duration)]) }).observe({ type: 'longtask' })
}

class CountRun extends Run {
    steps = []
    /** The functions of the page that ran during something, with their number of calls. */
    async counted(run) {
        const { app } = this
        await app.send('Profiler.enable')
        await app.send('Profiler.startPreciseCoverage', { callCount: true, detailed: false, allowTriggeredUpdates: false })
        await app.send('Profiler.takePreciseCoverage')
        const value = await run(), { result } = await app.send('Profiler.takePreciseCoverage', {}, 120_000)
        await app.send('Profiler.stopPreciseCoverage')
        await app.send('Profiler.disable')
        return { value, counts: result.filter(({ url }) => url.includes('/assets/')).map(({ url, functions }) => ({ file: url.split('/').at(-1),
            functions: functions.map(({ functionName, ranges: [{ startOffset, endOffset, count }] }) => [functionName, startOffset, endOffset, count]).filter(([, , , count]) => count) })).filter(({ functions }) => functions.length) }
    }
    async sampled(run) {
        const { app } = this
        await app.send('Profiler.enable')
        await app.send('Profiler.setSamplingInterval', { interval: 500 })
        await app.send('Profiler.start')
        const value = await run(), { profile } = await app.send('Profiler.stop', {}, 120_000)
        await app.send('Profiler.disable')
        return { value, profile }
    }
    async logged(run) {
        await this.app.evaluate(() => { __noted.items.length = 0 })
        const value = await run()
        return { value, items: await this.app.evaluate(() => __noted.items) }
    }
    async send(asked) {
        const value = await super.send(asked), { at, sentAt } = this.s.main().findLast(({ text }) => text.includes(asked.token))
        return { ...value, pressed: at - value.request, first: sentAt[0], last: sentAt.at(-1) }
    }
    /** The messages that the page holds and those in sight. */
    mounted() {
        return this.app.evaluate(() => {
            const box = document.querySelector('.default-chat-screen').getBoundingClientRect()
            return __appRun.all('[data-chat-index]').filter(row => row.querySelector('.chattext') && !row.querySelector('[data-chat-index]')).map(row => ({ index: Number(row.dataset.chatIndex), rect: row.getBoundingClientRect() }))
                .sort((a, b) => a.index - b.index).map(({ index, rect }) => [index, rect.bottom > box.top && rect.top < box.bottom ? 1 : 0])
        })
    }
    async step(name, run) {
        await this.s.idle()
        await delay(2_000)
        const rows = await this.mounted(), before = await this.app.usage(), from = Date.now()
        await this.app.evaluate('__tasks.length = 0')
        const found = await run()
        const after = await this.app.usage()
        this.steps.push({ name, from, to: Date.now(), rows, cpuMs: Object.fromEntries(Object.keys(after).map(key => [key, Math.round(after[key].cpuMs - before[key].cpuMs)])), tasks: await this.app.evaluate('__tasks.slice()'), ...found })
        console.log(JSON.stringify({ chat: this.options.chat, line: this.result.line, run: this.result.run, step: name, rows: rows.length, sight: rows.filter(([, seen]) => seen).length, cpuMs: this.steps.at(-1).cpuMs,
            tasks: [this.steps.at(-1).tasks.length, this.steps.at(-1).tasks.reduce((sum, [, ms]) => sum + ms, 0)], states: found.value?.states, request: found.value?.request, blocked: found.value?.blocked?.answer, parses: found.items?.filter(([kind]) => kind === 'parse').length, wrong: found.value?.wrong }))
    }
    /** The long question without any look at the page. `detached` also closes the connection of the debugger until the answer has ended. */
    async unwatched({ question, token, parts, delayMs }, detached) {
        const { app, s } = this
        s.plans.push({ parts, delayMs })
        await app.evaluate(async value => { __appRun.fill('textarea.text-input-area', value); await new Promise(resolve => setTimeout(resolve, 500)); __appRun.lookForDialogs(false) }, question)
        await app.evaluate(() => __appRun.click('.button-icon-send'))
        const port = app.port
        if (detached) app.socket.close()
        const request = await until(() => s.main().find(({ text }) => text.includes(token)), 'the request', 180_000)
        await until(() => request.sentAt?.length, 'the first part')
        const first = await app.usage(), from = Date.now()
        await until(() => request.finished, 'the end of the answer', 120_000)
        const last = await app.usage(), to = Date.now()
        await delay(6_000)
        if (detached) await app.attach(port)
        await app.evaluate(() => __appRun.lookForDialogs(true))
        this.sent += 2
        const total = this.scene.count + this.sent, { totalMessages, messages } = await this.rows(total - 2, 2)
        const right = totalMessages === total && messages[1].data.trim() === parts.join('').trim()
        return { first: from, last: to, answerCpuMs: Object.fromEntries(Object.keys(last).map(key => [key, Math.round(last[key].cpuMs - first[key].cpuMs)])), ...(right ? {} : { wrong: ['stored answer'] }) }
    }

    async chat() {
        const { app, scene, result } = this
        await this.open()
        await app.evaluate(`(${noteTasks})()`)
        let sent = 0
        const send = () => this.send(exchange(scene, sent++))
        const some = async () => { for (let left = 4; left; left--) { await this.s.idle(); await send(); await delay(1_000) } }
        await some()
        const replies = [
            ['counts, not watched', reply => this.counted(() => this.unwatched(reply, false))],
            ['detached', async reply => ({ value: await this.unwatched(reply, true) })],
            ['watched', async reply => ({ value: await this.send(reply) })],
            ['profile, watched', reply => this.sampled(() => this.send(reply))],
            ['counts, watched', reply => this.counted(() => this.send(reply))],
        ]
        for (const [index, [name, run]] of replies.entries()) {
            await this.step(`reply: ${name}`, () => run(streamed(scene, index)))
            await some()
        }
        await this.step('send: profile', () => this.sampled(send))
        await this.step('send: counts', () => this.counted(send))
        await app.evaluate(`(${noteWork})()`)
        await this.step('send: notes', () => this.logged(send))
        await this.step('send: notes again', () => this.logged(send))
        await this.step('reply: notes', () => this.logged(() => this.send(streamed(scene, replies.length))))
        if (this.options.chat === 'usual') {
            await this.step('button: send', async () => ({ value: await this.send(button(scene)) }))
            const press = turn => this.take('press', { selector: '[risu-btn="ring"]', shown: `rung ${turn}` })
            for (const turn of [1, 2, 3]) await this.step('button: notes', () => this.logged(() => press(turn)))
            await this.step('button: profile', () => this.sampled(() => press(4)))
            await this.step('button: counts', () => this.counted(() => press(5)))
        }
        const files = [...new Set(this.steps.flatMap(({ counts = [], profile }) => [...counts.map(({ file }) => file), ...(profile?.nodes ?? []).map(({ callFrame: { url } }) => /\/assets\/([^/?]+\.js)/.exec(url)?.[1]).filter(Boolean)]))]
        const { output } = this.options, folder = join(output, `sources-${result.line}`)
        mkdirSync(folder, { recursive: true })
        for (const file of files) writeFileSync(join(folder, `${file}.gz`), gzipSync(await app.evaluate(name => fetch(`/assets/${name}`).then(answer => answer.text()), file)))
        writeFileSync(join(output, `${result.line}-${this.options.chat}-${result.run}.json.gz`), gzipSync(JSON.stringify({ steps: this.steps, stacks: await app.evaluate('__noted.stacks') })))
    }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
    const { values } = parseArgs({ options: { lines: { type: 'string' }, chat: { type: 'string', default: 'short,usual' }, runs: { type: 'string', default: '1' }, output: { type: 'string' }, display: { type: 'string', default: 'balanced' } } })
    const lines = values.lines.split(',').map(line => { const [name, route, ...binary] = line.split(':'); return { name, route, binary: resolve(binary.join(':')) } }), output = resolve(values.output)
    mkdirSync(output, { recursive: true })
    let failed = false
    for (let run = 0; run < Number(values.runs); run++) for (const chat of values.chat.split(',')) for (const line of run % 2 ? [...lines].reverse() : lines) {
        if (!chats[chat]) throw new Error(`no chat ${chat}`)
        const result = await new CountRun({ chat, output, display: values.display, makeApp: options => new App(options) }, line, run, '').whole()
        failed ||= !!result.error
        console.log(JSON.stringify({ chat, line: line.name, run, seconds: result.seconds, error: result.error, dialogs: result.dialogs, failures: result.failures, errors: result.errors }))
    }
    process.exit(failed ? 1 : 0)
}
