import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { mkdirSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { pathToFileURL } from 'node:url'
import { parseArgs } from 'node:util'
import { App, until } from './app.mjs'
import { MacApp } from './apple/app.mjs'
import { chats, exchange, streamed } from './baselineScenes.mjs'
import { LinuxApp } from './linux/app.mjs'
import { Session } from './session.mjs'

// What a person waits for and what the app costs, for several builds in turn on one machine. Each run of a build has a new profile, and its library is stored before the start that is measured.
// node baselineMeasure.mjs --lines=main:typescript:<binary>,rust:native:<binary> --chat=usual --runs=3 --output=<folder> [--bridge=<library>]
// Another platform calls `measureBaseline` with its own app and session.

/** Runs in the page. Times are taken there on every frame, so the driver asks nothing while something is measured. */
function installScene() {
    const { all, loading, text } = __appRun
    const wait = ms => new Promise(resolve => setTimeout(resolve, ms))
    const rows = () => all('[data-chat-index]').filter(row => row.querySelector('.chattext') && !row.querySelector('[data-chat-index]'))
    /** Notes from `from` on when the thread of the page was held up for more than 50 ms, and for how long. */
    const beats = from => {
        const run = { gaps: [] }
        let last = performance.now()
        const tick = () => {
            const now = performance.now()
            if (now - last > 50) run.gaps.push([Math.round(last - from), Math.round(now - last)])
            last = now
            if (!run.stop) setTimeout(tick, 4)
        }
        setTimeout(tick, 4)
        return run
    }
    const errors = [], write = console.error
    console.error = (...values) => { if (errors.length < 20) errors.push(values.map(String).join(' ').slice(0, 300)); write.apply(console, values) }
    let outcome
    const scenes = {
        /** Presses a card and waits until its last message and all others in sight are as they stay. `text` is when they had any text. */
        open({ character, final, each = '', raw, limitMs = 120_000 }) {
            const found = all(`[data-char-id="${character}"]`), [last, every, unfinished] = [new RegExp(final), new RegExp(each), raw && new RegExp(raw)]
            if (found.length !== 1) throw new Error(`${found.length} of ${character}`)
            const from = performance.now(), run = beats(from)
            found[0].click()
            return new Promise((accept, reject) => {
                let first, done, stable = 0
                const tick = () => {
                    const at = Math.round(performance.now() - from), box = document.querySelector('.default-chat-screen')?.getBoundingClientRect()
                    const sight = box && !loading() ? rows().filter(row => { const { top, bottom } = row.getBoundingClientRect(); return bottom > box.top && top < box.bottom }) : []
                    const texts = sight.sort((a, b) => a.dataset.chatIndex - b.dataset.chatIndex).map(row => row.querySelector('.chattext').textContent)
                    const there = texts.length > 0 && texts.every(value => value.trim()) && last.test(texts.at(-1))
                    if (there) first ??= at
                    if (there && texts.every(value => every.test(value) && !unfinished?.test(value))) { done ??= at; stable++ } else { done = undefined; stable = 0 }
                    if (stable === 3) { run.stop = true; accept({ ms: done, text: first, rows: sight.length, gaps: run.gaps, shown: texts.at(-1).replace(/\s+/g, ' ').trim() }) }
                    else if (at > limitMs) reject(new Error(`${character} after ${at} ms: ${JSON.stringify(texts.map(value => value.slice(-60)))}, loading ${loading()}`))
                    else requestAnimationFrame(tick)
                }
                requestAnimationFrame(tick)
            })
        },
        /** Writes a question, presses the button and follows the question and the reply until the composer is free and nothing changes any more. Times count from the press. */
        async send({ question, token, label, shown, limitMs = 180_000 }) {
            const ending = new RegExp(shown)
            __appRun.fill('textarea.text-input-area', question)
            await wait(500)
            const pressed = Date.now(), from = performance.now(), run = beats(from), at = () => Math.round((performance.now() - from) * 10) / 10
            __appRun.click('.button-icon-send')
            const seen = { pressed, click: at(), states: [] }
            const holding = value => [...document.querySelectorAll('.chattext')].findLast(element => element.textContent.includes(value))
            return new Promise((accept, reject) => {
                let row, value = ''
                const tick = () => {
                    if (!seen.own && holding(token)?.getClientRects().length) seen.own = at()
                    if (!row?.isConnected || !row.textContent.includes(label)) row = holding(label)
                    const now = row?.textContent ?? ''
                    if (now && now !== value) { value = now; seen.states.push(at()) }
                    if (value) {
                        const free = !all('button[aria-labelledby="cancel"]').length && all('.button-icon-send').length === 1
                        if (free) seen.free ??= at(); else seen.free = undefined
                    }
                    if (seen.free && ending.test(value) && at() - Math.max(seen.free, seen.states.at(-1)) > 700) { run.stop = true; accept({ ...seen, gaps: run.gaps, shown: value.replace(/\s+/g, ' ').trim() }) }
                    else if (at() > limitMs) reject(new Error(`after ${at()} ms: question at ${seen.own}, ${seen.states.length} states, free at ${seen.free}, ${JSON.stringify(value.slice(-80))}, dialogs ${JSON.stringify(__appRun.modals().map(text)).slice(0, 300)}`))
                    else requestAnimationFrame(tick)
                }
                requestAnimationFrame(tick)
            })
        },
    }
    globalThis.__scene = {
        errors,
        /** Starts a scene and returns at once. `outcome` tells its end. */
        begin(name, options) {
            const own = outcome = {}
            void (async () => scenes[name](options))().then(value => { own.value = value }, error => { own.error = String(error?.message ?? error) })
        },
        outcome: () => outcome,
    }
}

const hash = value => createHash('sha256').update(value).digest('hex').slice(0, 12)
const round = value => Math.round(value * 10) / 10
const blockedIn = (gaps, from = -Infinity, to = Infinity) => {
    const inside = gaps.filter(([at, ms]) => at + ms > from && at < to).map(([, ms]) => ms)
    return { times: inside.length, sum: inside.reduce((sum, ms) => sum + ms, 0), longest: Math.max(0, ...inside) }
}

/** One start of one build. */
class Run {
    constructor(options, line, run, attempt) {
        const { chat, output, makeApp, SessionType = Session } = options
        this.options = options
        this.scene = chats[chat]
        this.result = { line: line.name, run, sends: [], memory: {} }
        const id = `${line.name}-${chat}-${run}${attempt}`.toLowerCase()
        this.app = makeApp({ binary: line.binary, profile: `agent-bl-${id}`.slice(0, 30), output: join(output, id), quiet: true })
        this.s = new SessionType(this.app, line.route)
    }

    async take(name, options, limitMs = 200_000) {
        await this.app.evaluate((scene, value) => __scene.begin(scene, value), name, options)
        return this.outcome(limitMs)
    }
    async outcome(limitMs) {
        const found = await until(async () => {
            await delay(200)
            const { value, error } = await this.app.evaluate(() => __scene.outcome())
            return (value || error) && { value, error }
        }, 'the end of the scene', limitMs)
        if (found.error) throw new Error(found.error)
        return found.value
    }

    async start() {
        const { s, app, scene, result } = this
        if (app.data) assert.ok(!app.profileExists(), 'a fresh profile')
        await s.start(() => ({ more: scene.more?.() ?? [], root: scene.root, preset: scene.preset }))
        // Nothing before this line counts: the start before was that of the library.
        await app.evaluate(`(${installScene})()`)
        // The first chat of a start loads code that every chat needs.
        await s.openCharacter('second', 'C0029z')
        await s.idle()
        await delay(3_000)
        await this.memory('start')
        this.sampling = this.sample()
        result.window = await app.evaluate(() => [innerWidth, innerHeight, devicePixelRatio])
    }

    /** The highest memory between two moments, asked from the system a few times a second. */
    async sample() {
        this.peak = {}
        while (!this.done) {
            this.noted(await this.app.usage())
            await delay(this.app.sampleMs ?? 300)
        }
    }
    noted(usage) { for (const [name, { mb }] of Object.entries(usage)) this.peak[name] = Math.max(this.peak[name] ?? 0, round(mb)) }
    async memory(name, waitMs = 0) {
        await delay(waitMs)
        const usage = await this.app.usage()
        if (this.peak) this.noted(usage)
        this.result.memory[name] = Object.fromEntries(Object.entries(usage).map(([process, { mb, pssMb }]) => [process, { mb: round(mb), ...(pssMb === undefined ? {} : { pssMb: round(pssMb) }) }]))
        return { at: Date.now(), usage }
    }

    /** Opens the chat of the scene from another one. `final` differs once something was sent. */
    async open(final = this.scene.final) {
        const { character, each, raw } = this.scene
        await this.s.openSidebar()
        const { gaps, shown, ...times } = await this.take('open', { character, final, each, raw })
        await this.s.closeSidebar()
        return { ...times, blocked: blockedIn(gaps), shown: hash(shown) }
    }
    async away() { await this.s.openCharacter('second', 'C0029z'); await this.s.idle(); await delay(1_500) }

    async rows(startIndex, limit) {
        const { character, chat } = this.scene
        return (await this.app.invoke('pds_read_conversation_window', { query: { characterId: character, conversationId: chat, startIndex, limit }, lease: null })).value
    }

    /** One question and its answer, on the screen, at the provider and in the store. A send that is wrong anywhere says so in `wrong` and keeps its times. */
    async send({ question, token, label, parts, delayMs, shown }) {
        const { s, app } = this, before = s.provider.requests.length, wrong = []
        s.plans.push({ parts, delayMs })
        await app.evaluate((scene, value) => __scene.begin(scene, value), 'send', { question, token, label, shown })
        const request = await until(() => s.main().find(({ text }) => text.includes(token)), 'the request', 180_000)
        await until(() => request.finished, 'the end of the answer', 120_000)
        const seen = await this.outcome(200_000)
        this.sent += 2
        const clock = at => round(at - (app.skew ?? 0) - seen.pressed), first = clock(request.sentAt[0]), last = clock(request.sentAt.at(-1))
        // The answer can still be on its way to the store when the composer is free.
        const total = this.scene.count + this.sent, answer = parts.join('').trim(), from = Date.now()
        const [asked, answered] = await until(async () => {
            const { totalMessages, messages } = await this.rows(total - 2, 2)
            return totalMessages === total && messages.length === 2 && messages[1].data.trim().length >= answer.length && messages
        }, 'the stored answer', 20_000).catch(() => [])
        if (asked?.role !== 'user' || asked.data !== question) wrong.push('stored question')
        if (answered?.role !== 'char' || answered.data.trim() !== answer) wrong.push('stored answer')
        const calls = s.provider.requests.length - before
        if (calls !== 1) wrong.push(`${calls} requests`)
        if (request.unplanned) wrong.push('unplanned request')
        if (!seen.own) wrong.push('question not shown')
        const messages = JSON.stringify(request.body.messages)
        const during = seen.states.filter(at => at <= last)
        return {
            own: seen.own, request: clock(request.at), text: round(seen.states[0] - first), free: round(seen.free - last), final: round(seen.states.at(-1) - last),
            states: during.length, provider: round(last - first), storedAfter: Date.now() - from,
            blocked: { request: blockedIn(seen.gaps, 0, clock(request.at)), answer: blockedIn(seen.gaps, first, last), after: blockedIn(seen.gaps, last), all: blockedIn(seen.gaps) },
            asked: { messages: request.body.messages.length, bytes: messages.length, hash: hash(messages) }, shown: hash(seen.shown), ...(wrong.length ? { wrong } : {}),
        }
    }
    sent = 0

    async measure() {
        const { result, scene } = this
        result.open = await this.open()
        await this.memory('open', 5_000)
        this.peak = {}
        const before = await this.memory('before', 0)
        for (let index = 0; index < this.options.sends; index++) {
            await this.s.idle()
            result.sends.push(await this.send(exchange(scene, index)))
            await delay(1_500)
            if (!index) await this.memory('send1', 2_500)
        }
        const after = await this.memory(`send${this.options.sends}`, 2_500)
        result.peak = { ...this.peak }
        result.work = Object.fromEntries(Object.keys(after.usage).map(name => [name, Object.fromEntries(['cpuMs', 'writtenMb'].filter(key => after.usage[name][key] !== undefined)
            .map(key => [key, round(after.usage[name][key] - before.usage[name][key])]))]))
        result.work.seconds = round((after.at - before.at) / 1000)
        await this.memory('later', this.options.laterMs)
        const reply = streamed(scene)
        result.reply = await this.send(reply)
        await this.memory('reply', 4_000)
        result.again = []
        for (let turn = 0; turn < 2; turn++) {
            await this.away()
            result.again.push(await this.open(`${reply.label}[^]*${reply.shown}`))
            await delay(1_500)
        }
        // Only where the driver can ask the page for it.
        if (this.app.collectGarbage) { await this.app.collectGarbage(); await this.memory('collected', 2_000) }
    }

    async whole() {
        const { app, s, result } = this, from = Date.now()
        try {
            await this.start()
            await this.measure()
        } catch (error) {
            result.error = String(error?.stack ?? error).split('\n').slice(0, 4).join(' | ').slice(0, 1_200)
            await app.screenshot('error').catch(() => {})
        }
        this.done = true
        await this.sampling?.catch(error => { result.error ??= `memory: ${error.message}` })
        const { dialogs = [], failures = [] } = await app.collect().catch(() => ({}))
        result.dialogs = [...new Set(dialogs.map(({ text }) => text.slice(0, 200)).filter(text => !text.includes('To use RisuNest, accept')))]
        result.failures = [...new Set(failures.filter(({ kind }) => kind !== 'resize notice').map(({ text }) => text.slice(0, 300)))]
        result.errors = await app.evaluate(() => __scene.errors).catch(() => [])
        app.kill()
        await app.exited
        app.done?.()
        await s.provider?.close()
        result.seconds = Math.round((Date.now() - from) / 1000)
        return result
    }
}

const median = list => { const sorted = [...list].sort((a, b) => a - b); return sorted.length % 2 ? sorted[(sorted.length - 1) / 2] : (sorted[sorted.length / 2 - 1] + sorted[sorted.length / 2]) / 2 }
/** The figures whose spread decides about more runs, and below which size a difference is none. */
const judged = [[({ open }) => open?.ms, 150], [({ sends }) => sends[0]?.request, 150], [({ sends }) => sends.length > 1 ? median(sends.slice(1).map(({ request }) => request)) : undefined, 100], [({ memory }) => memory.later?.page.mb, 40]]
const uneven = (runs, name) => judged.some(([read, least]) => {
    const found = runs.filter(({ line }) => line === name).map(read).filter(Number.isFinite), spread = Math.max(...found) - Math.min(...found)
    return found.length > 1 && spread > least && spread > 0.25 * median(found)
})

/**
 * `lines` are `{ name, route, binary }` with the route `typescript` or `native`, `chat` a name of `baselineScenes.mjs`. `makeApp({ binary, profile, output, quiet })` gives an app
 * with `usage()`. Two more runs follow if the first ones differ by more than a quarter. Returns the runs and writes them to `results.json` after each.
 */
export async function measureBaseline(options) {
    options = { runs: 3, sends: 10, laterMs: 60_000, more: true, ...options }
    const { lines, chat, output } = options, runs = [], retried = []
    assert.ok(chats[chat], `a chat of ${Object.keys(chats).join(', ')}`)
    mkdirSync(output, { recursive: true })
    const save = () => writeFileSync(join(output, 'results.json'), JSON.stringify({ chat, platform: options.platform ?? process.platform, lines: lines.map(({ name, route }) => ({ name, route })), retried, runs }, null, 1))
    const each = async number => {
        for (let turn = 0; turn < lines.length; turn++) {
            const line = lines[number % 2 ? lines.length - 1 - turn : turn]
            let result
            // The library is put under a running app, which can refuse it. Nothing is measured until then, so such a start is taken again.
            for (const attempt of ['', 'b', 'c']) {
                result = await new Run(options, line, number, attempt).whole()
                if (!result.error || result.memory.start) break
                retried.push({ line: line.name, run: number, error: result.error.slice(0, 300) })
            }
            runs.push(result)
            save()
            const { open, sends, reply, memory, error, seconds } = result
            console.log(JSON.stringify({ chat, line: line.name, run: number, seconds, open: open?.ms, requests: sends.map(({ request }) => request), free: sends.map(({ free }) => free), reply: reply && [reply.text, reply.states, reply.final, reply.blocked.answer],
                page: Object.values(memory).map(({ page }) => page.mb), wrong: [...sends, reply].flatMap(send => send?.wrong ?? []), error }))
        }
    }
    for (let number = 0; number < options.runs; number++) await each(number)
    if (options.more && lines.some(({ name }) => uneven(runs, name))) for (let number = options.runs; number < options.runs + 2; number++) await each(number)
    return runs
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
    const { values } = parseArgs({ options: {
        lines: { type: 'string' }, chat: { type: 'string' }, runs: { type: 'string', default: '3' }, sends: { type: 'string', default: '10' }, later: { type: 'string', default: '60' }, output: { type: 'string' }, bridge: { type: 'string' },
    } })
    const DesktopApp = { win32: App, darwin: MacApp, linux: LinuxApp }[process.platform]
    const lines = values.lines.split(',').map(line => { const [name, route, ...binary] = line.split(':'); return { name, route, binary: resolve(binary.join(':')) } })
    let failed = false
    for (const chat of values.chat.split(',')) {
        const runs = await measureBaseline({ lines, chat, runs: Number(values.runs), sends: Number(values.sends), laterMs: Number(values.later) * 1000, output: join(resolve(values.output), chat),
            makeApp: options => new DesktopApp({ ...options, bridge: values.bridge && resolve(values.bridge) }) })
        failed ||= runs.some(({ error }) => error)
    }
    process.exit(failed ? 1 : 0)
}
