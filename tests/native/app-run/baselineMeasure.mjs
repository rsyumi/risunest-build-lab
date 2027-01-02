import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { mkdirSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { pathToFileURL } from 'node:url'
import { parseArgs } from 'node:util'
import { App, told, until } from './app.mjs'
import { MacApp } from './apple/app.mjs'
import { button, chats, exchange, library, streamed } from './baselineScenes.mjs'
import { LinuxApp } from './linux/app.mjs'
import { written } from './regexScenes.mjs'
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
    /** The messages in sight with a text, in their order. */
    const inSight = box => rows().map(row => ({ row, index: Number(row.dataset.chatIndex), rect: row.getBoundingClientRect(), value: row.querySelector('.chattext').textContent }))
        .filter(({ rect }) => rect.bottom > box.top && rect.top < box.bottom).sort((a, b) => a.index - b.index)
    const frames = watch => new Promise((accept, reject) => {
        const tick = () => { try { const found = watch(); if (found) accept(found); else requestAnimationFrame(tick) } catch (error) { reject(error) } }
        requestAnimationFrame(tick)
    })
    let reading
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
    Object.assign(scenes, {
        /** What `send` does on every frame, while nothing happens. The CPU time of it belongs to the driver. */
        async watch({ ms }) {
            const from = performance.now(), run = beats(from), holding = value => [...document.querySelectorAll('.chattext')].findLast(element => element.textContent.includes(value))
            await frames(() => { holding('no such text'); all('button[aria-labelledby="cancel"]'); all('.button-icon-send'); return performance.now() - from > ms })
            run.stop = true
            return { gaps: run.gaps }
        },
        /** Presses a button in the last message and waits until the message shows the text. */
        async press({ selector, shown, limitMs = 60_000 }) {
            const [found] = all(selector).slice(-1), pressed = Date.now(), from = performance.now(), run = beats(from), at = () => Math.round((performance.now() - from) * 10) / 10
            if (!found) throw new Error(`no ${selector}`)
            found.click()
            return frames(() => {
                if (at() > limitMs) throw new Error(`${shown} did not come: ${JSON.stringify(rows().at(-1)?.textContent.slice(-120))}`)
                if (!rows().some(row => row.querySelector('.chattext').textContent.includes(shown))) return undefined
                run.stop = true
                return { pressed, ms: at(), gaps: run.gaps }
            })
        },
        /** Opens the editor of a message, writes another text and saves it. `editor` is when the text field was there, `ms` when the message showed the text after the second press. */
        async edit({ index, value, limitMs = 60_000 }) {
            const row = () => rows().concat(all(`[data-chat-index="${index}"]`)).filter(element => Number(element.dataset.chatIndex) === index)
            const icon = () => row().flatMap(element => all('.button-icon-edit', element)).at(0)
            if (!icon()) throw new Error(`no message ${index}`)
            const from = performance.now(), field = `[data-chat-index="${index}"] textarea`
            icon().click()
            const editor = await frames(() => {
                if (performance.now() - from > limitMs) throw new Error('no editor')
                return all(field).length === 1 && Math.round((performance.now() - from) * 10) / 10
            })
            await wait(500)
            __appRun.fill(field, value)
            await wait(500)
            const saved = performance.now(), run = beats(saved)
            icon().click()
            return frames(() => {
                const ms = Math.round((performance.now() - saved) * 10) / 10
                if (ms > limitMs) throw new Error('the edit is not shown')
                if (all(field).length || !row().some(element => element.querySelector('.chattext')?.textContent.includes(value))) return undefined
                run.stop = true
                return { editor, ms, gaps: run.gaps }
            })
        },
        /** Types into the composer, a key every 80 ms. Each time is from the key to the end of the frame that shows it. */
        async type({ value }) {
            const [field] = all('textarea.text-input-area'), write = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set, keys = [], channel = new MessageChannel()
            field.focus()
            for (const key of value) {
                const from = performance.now()
                write.call(field, field.value + key)
                field.dispatchEvent(new InputEvent('input', { bubbles: true, data: key, inputType: 'insertText' }))
                await new Promise(resolve => requestAnimationFrame(() => { channel.port1.onmessage = resolve; channel.port2.postMessage(0) }))
                keys.push(Math.round((performance.now() - from) * 10) / 10)
                await wait(80)
            }
            const typed = field.value
            __appRun.fill('textarea.text-input-area', '')
            return { keys, typed: typed === value }
        },
    })
    globalThis.__scene = {
        errors,
        /** Notes on every frame whether messages with their final text fill the chat at a tenth, the half and nine tenths of its height. */
        read({ each = '', raw }) {
            const [every, unfinished] = [new RegExp(each), raw && new RegExp(raw)], from = performance.now()
            const run = reading = { gaps: beats(from), holes: [], first: Infinity }
            let since
            const tick = () => {
                if (run.stop) return
                const now = performance.now(), box = document.querySelector('.default-chat-screen').getBoundingClientRect()
                const end = Math.min(box.bottom, document.querySelector('.risu-chat-input-bar')?.getBoundingClientRect().top ?? box.bottom)
                const ready = inSight(box).filter(({ value }) => value.trim() && every.test(value) && !unfinished?.test(value))
                // Between two messages is a small space.
                const whole = [0.1, 0.5, 0.9].map(share => box.top + box.height * share).filter(y => y < end).every(y => ready.some(({ rect }) => rect.top - 30 < y && rect.bottom + 30 > y))
                run.first = Math.min(run.first, ...ready.map(({ index }) => index))
                run.whole = whole
                if (whole) { if (since !== undefined) run.holes.push([Math.round(since - from), Math.round(now - since)]); since = undefined } else since ??= now
                requestAnimationFrame(tick)
            }
            requestAnimationFrame(tick)
        },
        whole: () => reading.whole,
        haveRead() { reading.stop = reading.gaps.stop = true; return { gaps: reading.gaps.gaps, holes: reading.holes, first: reading.first } },
        /** Starts a scene and returns at once. `outcome` tells its end. */
        begin(name, options) {
            const own = outcome = {}
            void (async () => scenes[name](options))().then(value => { own.value = value }, error => { own.error = String(error?.message ?? error) })
        },
        outcome: () => outcome,
    }
}

/** Runs in the page and notes each call of a command: its name, when it was made, when it was answered and the bytes of both. Only for a run that is not measured. */
function traceCalls() {
    const calls = globalThis.__calls = [], original = globalThis.fetch
    globalThis.fetch = async function (input, options) {
        const command = /^(?:https?:\/\/ipc\.localhost|ipc:\/\/localhost)\/(.+)$/.exec(typeof input === 'string' ? input : input?.url ?? '')?.[1]
        if (!command || (typeof options?.body === 'string' && options.body.length < 4_096 && options.body.includes('"probe":"app-run"'))) return original.call(this, input, options)
        const call = [decodeURIComponent(command), Date.now(), undefined, options?.body?.length ?? options?.body?.byteLength ?? 0, undefined]
        calls.push(call)
        try {
            const answer = await original.call(this, input, options)
            call[4] = Number(answer.headers.get('content-length') ?? 0) || undefined
            return answer
        } finally { call[2] = Date.now() - call[1] }
    }
}

const hash = value => createHash('sha256').update(value).digest('hex').slice(0, 12)
const round = value => Math.round(value * 10) / 10
const blockedIn = (gaps, from = -Infinity, to = Infinity) => {
    const inside = gaps.filter(([at, ms]) => at + ms > from && at < to).map(([, ms]) => ms)
    return { times: inside.length, sum: inside.reduce((sum, ms) => sum + ms, 0), longest: Math.max(0, ...inside) }
}

/** One start of one build. */
export class Run {
    constructor(options, line, run, attempt) {
        const { chat, output, makeApp, SessionType = Session } = options
        this.options = options
        this.scene = chats[chat] ?? tasks[chat].scene
        this.task = tasks[chat]?.run ?? this.chat
        this.result = { line: line.name, run, sends: [], memory: {} }
        // The name of a profile is cut to 30 characters, so the run stands first.
        const id = `${run}${attempt}-${line.name}-${chat}`.toLowerCase()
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
        if (scene.message) this.inParts(scene)
        await s.start(origin => ({ more: scene.more?.() ?? [], stored: scene.stored?.() ?? [], root: { streamingDisplayOptimizationMode: this.options.display, ...(typeof scene.root === 'function' ? scene.root(origin) : scene.root) }, preset: scene.preset }))
        // Nothing before this line counts: the start before was that of the library.
        await app.evaluate(`(${installScene})()`)
        if (this.options.trace) await app.evaluate(`(${traceCalls})()`)
        // The first chat of a start loads code that every chat needs.
        await s.openCharacter('second', 'C0029z')
        await s.idle()
        await delay(3_000)
        await this.memory('start')
        result.window = await app.evaluate(() => [innerWidth, innerHeight, devicePixelRatio])
    }

    /** Stores the messages of a very long chat a few at a time, as the app does when it imports one. */
    inParts({ character, chat, count, message }) {
        const { app } = this, invoke = app.invoke.bind(app)
        app.invoke = async (command, args) => {
            if (command !== 'pds_replace_add_characters' || args.characters[0].chaId !== character) return invoke(command, args)
            const { stagingId, characters: [{ chats: [conversation], ...detail }] } = args
            await invoke('pds_replace_put_character_detail', { stagingId, detail, conversationCount: 1 })
            await invoke('pds_replace_put_conversation', { stagingId, characterId: character, conversation, configuredIndex: 0, messageCount: count, lastMessageTime: null })
            for (let start = 0; start < count; start += 256) await invoke('pds_replace_add_conversation_messages',
                { stagingId, characterId: character, conversationId: chat, start, messages: Array.from({ length: Math.min(256, count - start) }, (_, index) => message(start + index)) })
        }
    }

    /** The highest memory between two moments, asked from the system a few times a second. */
    async sample() {
        this.peak = {}
        while (!this.done) {
            this.noted(await this.app.usage())
            await delay(this.app.sampleMs ?? 300)
        }
    }
    noted(usage) { for (const [name, { mb, rssMb = 0 }] of Object.entries(usage)) { this.peak[name] = Math.max(this.peak[name] ?? 0, round(mb)); if (rssMb) this.peak[`${name}Rss`] = Math.max(this.peak[`${name}Rss`] ?? 0, round(rssMb)) } }
    async memory(name, waitMs = 0) {
        await delay(waitMs)
        const usage = await this.app.usage()
        if (this.peak) this.noted(usage)
        this.result.memory[name] = Object.fromEntries(Object.entries(usage).map(([process, { mb, ...others }]) => [process, { mb: round(mb), ...Object.fromEntries(['pssMb', 'rssMb', 'topMb'].filter(key => others[key] !== undefined).map(key => [key, round(others[key])])) }]))
        return { at: Date.now(), usage }
    }

    /** Opens the chat of the scene from another one. `final` differs once something was sent. */
    async open(final = this.scene.final, { character, each, raw, limitMs } = this.scene) {
        await this.s.openSidebar()
        const { gaps, shown, ...times } = await this.take('open', { character, final, each, raw, limitMs }, limitMs && limitMs + 10_000)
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
        if (this.options.trace) await app.evaluate('__calls.splice(0, __calls.length, ...__calls.filter(call => call[2] === undefined))')
        await app.evaluate((scene, value) => __scene.begin(scene, value), 'send', { question, token, label, shown })
        const request = await until(() => s.main().find(({ text }) => text.includes(token)), 'the request', 180_000)
        await until(() => request.finished, 'the end of the answer', 120_000)
        const seen = await this.outcome(200_000)
        this.sent += 2
        const clock = at => round(at - (app.skew ?? 0) - seen.pressed), first = clock(request.sentAt[0]), last = clock(request.sentAt.at(-1))
        // The answer can still be on its way to the store when the composer is free.
        const total = this.scene.count + this.sent, answer = parts.join('').trim(), ending = parts.at(-1).trim(), from = Date.now()
        const [asked, answered] = await until(async () => {
            const { totalMessages, messages } = await this.rows(total - 2, 2)
            return totalMessages === total && messages.length === 2 && messages[1].data.trim().endsWith(ending) && messages
        }, 'the stored answer', 20_000).catch(() => [])
        if (asked?.role !== 'user' || asked.data !== question) wrong.push('stored question')
        if (answered?.role !== 'char' || (this.scene.words ? !answered.data.startsWith(label) : answered.data.trim() !== answer)) wrong.push('stored answer')
        const count = s.provider.requests.length - before
        if (count !== 1) wrong.push(`${count} requests`)
        const calls = this.options.trace && (await app.evaluate('__calls')).map(([command, at, ...others]) => [command, at - seen.pressed, ...others])
        if (request.unplanned) wrong.push('unplanned request')
        if (!seen.own) wrong.push('question not shown')
        const messages = JSON.stringify(request.body.messages)
        const during = seen.states.filter(at => at <= last)
        return {
            own: seen.own, request: clock(request.at), text: round(seen.states[0] - first), free: round(seen.free - last), final: round(seen.states.at(-1) - last),
            states: during.length, provider: round(last - first), storedAfter: Date.now() - from,
            blocked: { request: blockedIn(seen.gaps, 0, clock(request.at)), answer: blockedIn(seen.gaps, first, last), after: blockedIn(seen.gaps, last), all: blockedIn(seen.gaps) },
            asked: { messages: request.body.messages.length, bytes: messages.length, hash: hash(messages), ...(this.scene.marks ? { marks: new Set(messages.match(this.scene.marks)).size } : {}) }, shown: hash(seen.shown), stored: asked && hash(JSON.stringify([asked.data, answered.data])), ...(calls ? { calls, gaps: seen.gaps } : {}), ...(wrong.length ? { wrong } : {}),
        }
    }
    sent = 0

    async chat() {
        const { app, result, scene } = this, sends = scene.sends ?? this.options.sends
        result.open = await this.open()
        const quiet = await this.memory('open', 5_000)
        await this.take('watch', { ms: 5_000 })
        const watched = await app.usage()
        this.sampling = this.sample()
        const before = await this.memory('before', 0)
        for (let index = 0; index < sends; index++) {
            await this.s.idle()
            result.sends.push(await this.send(exchange(scene, index)))
            await delay(1_500)
            if (!index) await this.memory('send1', 2_500)
        }
        const after = await this.memory('sent', 2_500)
        result.peak = { ...this.peak }
        result.work = Object.fromEntries(Object.keys(after.usage).map(name => [name, Object.fromEntries(['cpuMs', 'writtenMb'].filter(key => after.usage[name][key] !== undefined)
            .map(key => [key, round(after.usage[name][key] - before.usage[name][key])]))]))
        result.work.seconds = round((after.at - before.at) / 1000)
        const later = await this.memory('later', this.options.laterMs)
        // The time of the page for a second that is watched, and for a second in which nobody does anything.
        result.work.watching = round((watched.page.cpuMs - quiet.usage.page.cpuMs) / 5)
        result.work.resting = Object.fromEntries(Object.keys(later.usage).map(name => [name, round((later.usage[name].cpuMs - after.usage[name].cpuMs) / (later.at - after.at) * 1000)]))
        if (scene.reply === false || !sends) return
        const reply = streamed(scene)
        if (this.options.trace && app.profiled) {
            const { value, functions } = await app.profiled(() => this.send(reply))
            result.reply = value
            result.functions = functions
        } else result.reply = await this.send(reply)
        await this.memory('reply', 4_000)
        result.again = []
        for (let turn = 0; turn < 2; turn++) {
            await this.away()
            result.again.push(await this.open(`${reply.label}[^]*${reply.shown}`))
            await delay(1_500)
        }
        if (scene.rings) {
            await this.press(button(scene))
            await this.memory('pressed')
            await this.memory('rested', 30_000)
        }
        // Only where the driver can ask the page for it.
        if (this.app.collectGarbage) { await this.app.collectGarbage(); await this.memory('collected', 2_000) }
    }

    /** An answer with a button of the card, and five presses of it. */
    async press(asked) {
        const { result } = this
        result.ringing = await this.send(asked)
        result.buttons = []
        await delay(3_000)
        for (let turn = 1; turn <= 5; turn++) {
            const { gaps, ms } = await this.take('press', { selector: '[risu-btn="ring"]', shown: `rung ${turn}` })
            result.buttons.push({ ms, blocked: blockedIn(gaps) })
            await delay(1_500)
        }
    }

    async whole() {
        const { app, s, result } = this, from = Date.now()
        try {
            await this.start()
            await this.task()
            result.told = await app.tellPages?.()
        } catch (error) {
            result.error = told(error).split('\n').slice(0, 4).join(' | ').slice(0, 1_200)
            await app.screenshot('error').catch(() => {})
            if (this.options.trace) result.calls = await app.evaluate('__calls').catch(() => undefined)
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

/** The start of the app with an ordinary library: once after it was stored, then after ordinary closes. */
async function starts() {
    const { app, s, result } = this
    result.starts = []
    for (let turn = 0; turn < 5; turn++) {
        if (turn) {
            await app.close()
            await delay(3_000)
            await app.launch()
            await s.ready()
            await delay(6_000)
        }
        const born = await app.evaluate(() => __appRun.born), usage = await app.usage(), since = at => at && at - app.launchedAt + (app.skew ?? 0)
        result.starts.push({ list: since(born.list), looked: since(born.seen), late: !born.looks, drawn: since(born.drawn), pictures: born.pictures,
            ...Object.fromEntries(Object.entries(usage).map(([name, { mb, cpuMs }]) => [name, { mb: round(mb), cpuMs: round(cpuMs) }])) })
    }
}

/** Twenty screens upwards at a steady pace in two chats. */
async function readings(names = ['long', 'rules']) {
    const { app, result } = this
    result.readings = {}
    for (const name of names) {
        const scene = chats[name]
        await this.open(scene.final, scene)
        await delay(3_000)
        await app.evaluate(value => __scene.read(value), { each: scene.each, raw: scene.raw })
        const middle = await app.evaluate(() => { const { left, top, width, height } = document.querySelector('.default-chat-screen').getBoundingClientRect(); return { x: Math.round(left + width / 2), y: Math.round(top + height / 2) } })
        const from = Date.now()
        for (let turn = 0; turn < 20; turn++) {
            const next = Date.now() + 700
            await app.send('Input.dispatchMouseEvent', { type: 'mouseWheel', ...middle, deltaX: 0, deltaY: -900 })
            await delay(Math.max(0, next - Date.now()))
        }
        await until(() => app.evaluate(() => __scene.whole()), 'the messages after the last turn', 30_000)
        const { gaps, holes, first } = await app.evaluate(() => __scene.haveRead())
        result.readings[name] = { ms: Date.now() - from, messages: scene.count - 1 - first, blocked: blockedIn(gaps), holes: blockedIn(holes) }
        await this.memory(`read ${name}`)
        await this.away()
    }
}

/** A button of a card, a change between two chats, an edit and typing. */
async function acts() {
    const { app, result } = this, { usual, long } = chats, took = ({ gaps, pressed, ...found }) => ({ ...found, blocked: blockedIn(gaps) })
    Object.assign(result, { buttons: [], changes: { usual: [], long: [] }, edits: [] })
    await this.open()
    const asked = button(usual)
    result.sends.push(await this.send(asked))
    await delay(3_000)
    for (let turn = 1; turn <= 5; turn++) {
        result.buttons.push(took(await this.take('press', { selector: '[risu-btn="ring"]', shown: `rung ${turn}` })))
        await delay(1_500)
    }
    for (let turn = 0; turn < 4; turn++) {
        result.changes.long.push(await this.open(long.final, long))
        await delay(2_000)
        result.changes.usual.push(await this.open(`${asked.label}[^]*rung 5`, usual))
        await delay(2_000)
    }
    await this.open(long.final, long)
    await delay(2_000)
    for (const index of [1999, 1998, 1997]) {
        const value = `EDITED${index}X text of an older message.`
        const edit = took(await this.take('edit', { index, value }))
        const stored = await until(async () => {
            const read = await app.invoke('pds_read_conversation_window', { query: { characterId: long.character, conversationId: long.chat, startIndex: index, limit: 1 }, lease: null })
            return read.value.messages[0].data === value
        }, 'the stored edit', 20_000).catch(() => false)
        result.edits.push({ ...edit, ...(stored ? {} : { wrong: ['stored edit'] }) })
        await delay(1_500)
    }
    result.typing = await this.take('type', { value: 'Thirty letters typed in a row.' })
}

/** Opens each card with a badly written rule and each with a message of 40,000 characters twice. An app that shows one not within a minute is ended, and the next card gets a new start. */
async function opensWritten() {
    const { app, s, result } = this
    result.rules = {}
    for (const [name, { final, each, card: { chaId } }] of Object.entries(written)) for (const turn of [1, 2]) {
        const found = result.rules[name] ??= []
        try {
            found.push(await this.open(final, { character: chaId, each, limitMs: 60_000 }))
            await this.away()
        } catch (error) {
            found.push({ error: `${turn}: ${error.message}`.slice(0, 300) })
            await app.collect().catch(() => {})
            app.kill()
            await app.exited
            await app.launch()
            await s.ready()
            await app.evaluate(`(${installScene})()`)
            await this.away()
            break
        }
    }
    await this.memory('open')
}

const tasks = {
    written: { scene: { more: () => Object.values(written).map(({ card }) => card), preset: chats.rules.preset }, run: opensWritten },
    start: { scene: library, run: starts },
    reading: { scene: { more: () => chats.rules.more(), preset: chats.rules.preset }, run: readings },
    luareading: { scene: { more: () => [...chats.usual.more(), ...chats.luacard.more()], preset: chats.usual.preset }, run() { return readings.call(this, ['usual', 'luacard']) } },
    acts: { scene: chats.usual, run: acts },
}

const median = list => { const sorted = [...list].sort((a, b) => a - b); return sorted.length % 2 ? sorted[(sorted.length - 1) / 2] : (sorted[sorted.length / 2 - 1] + sorted[sorted.length / 2]) / 2 }
/** The figures whose spread decides about more runs, and below which size a difference is none. */
const judged = [[({ open }) => open?.ms, 150], [({ sends }) => sends[0]?.request, 150], [({ starts }) => starts && median(starts.slice(1).map(({ list }) => list)), 200], [({ sends }) => sends.length > 1 ? median(sends.slice(1).map(({ request }) => request)) : undefined, 100], [({ memory }) => memory.later?.page.mb, 40]]
const uneven = (runs, name) => judged.some(([read, least]) => {
    const found = runs.filter(({ line }) => line === name).map(read).filter(Number.isFinite), spread = Math.max(...found) - Math.min(...found)
    return found.length > 1 && spread > least && spread > 0.25 * median(found)
})

/**
 * `lines` are `{ name, route, binary }` with the route `typescript` or `native`, `chat` a chat of `baselineScenes.mjs` or one of `start`, `reading`, `acts` and `written`. `makeApp({ binary, profile, output, quiet })` gives an app
 * with `usage()`. `display` is the display optimization while a reply comes: `balanced` is what a new installation gets, `off` what older or imported data without the setting has. Two more runs follow if the first ones differ by more than a quarter. Returns the runs and writes them to `results.json` after each.
 */
export async function measureBaseline(options) {
    options = { runs: 3, sends: 10, laterMs: 60_000, more: true, display: 'balanced', ...options }
    const { lines, chat, output } = options, runs = [], retried = []
    assert.ok(chats[chat] ?? tasks[chat], `one of ${Object.keys({ ...chats, ...tasks }).join(', ')}`)
    mkdirSync(output, { recursive: true })
    const save = () => writeFileSync(join(output, 'results.json'), JSON.stringify({ chat, platform: options.platform ?? process.platform, display: options.display, lines: lines.map(({ name, route }) => ({ name, route })), retried, runs }, null, 1))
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
            const { open, sends, reply, memory, error, seconds, starts, readings, buttons, changes, edits, typing, rules } = result
            console.log(JSON.stringify({ chat, line: line.name, run: number, seconds, open: open?.ms, requests: sends.map(({ request }) => request), free: sends.map(({ free }) => free), reply: reply && [reply.text, reply.states, reply.final, reply.blocked.answer],
                page: Object.values(memory).map(({ page }) => page.mb), starts: starts?.map(({ list, looked, drawn }) => [list, looked, drawn]), readings, buttons: buttons?.map(({ ms }) => ms),
                changes: changes && Object.values(changes).map(list => list.map(({ ms }) => ms)), edits: edits?.map(({ editor, ms }) => [editor, ms]), rules: rules && Object.fromEntries(Object.entries(rules).map(([name, list]) => [name, list.map(({ ms, error }) => ms ?? error)])), keys: typing?.keys, wrong: [...sends, reply].flatMap(send => send?.wrong ?? []), error }))
        }
    }
    for (let number = 0; number < options.runs; number++) await each(number)
    if (options.more && lines.some(({ name }) => uneven(runs, name))) for (let number = options.runs; number < options.runs + 2; number++) await each(number)
    return runs
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
    const { values } = parseArgs({ options: {
        lines: { type: 'string' }, chat: { type: 'string' }, runs: { type: 'string', default: '3' }, sends: { type: 'string', default: '10' }, later: { type: 'string', default: '60' }, output: { type: 'string' }, bridge: { type: 'string' }, trace: { type: 'boolean', default: false }, display: { type: 'string', default: 'balanced' },
    } })
    const DesktopApp = { win32: App, darwin: MacApp, linux: LinuxApp }[process.platform]
    const lines = values.lines.split(',').map(line => { const [name, route, ...binary] = line.split(':'); return { name, route, binary: resolve(binary.join(':')) } })
    let failed = false
    for (const chat of values.chat.split(',')) {
        const runs = await measureBaseline({ lines, chat, display: values.display, trace: values.trace, runs: Number(values.runs), sends: Number(values.sends), laterMs: Number(values.later) * 1000, output: join(resolve(values.output), chat),
            makeApp: options => new DesktopApp({ ...options, bridge: values.bridge && resolve(values.bridge) }) })
        failed ||= runs.some(({ error }) => error)
    }
    process.exit(failed ? 1 : 0)
}
