import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { mkdirSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { parseArgs } from 'node:util'
import { App, until } from './app.mjs'
import { MacApp } from './apple/app.mjs'
import { DeviceSession, MeasuredPhoneApp } from './device/app.mjs'
import { LinuxApp } from './linux/app.mjs'
import { bad, cards, large, reply, sizes, variants } from './regexScenes.mjs'
import { Session } from './session.mjs'

// What a person waits for when a card has many display rules, in one part per run: `open` (a message, a chat), `first` (the first card with rules after the start), `chat` (sending, a streamed
// reply, memory), `exact` (a streamed reply that shows every update of the provider), `bad` (badly written rules, `--only` names some of them) and `large` (one message of 40,000 characters).
// The lines take turns on one machine, each run in a new profile. --lines=main:typescript:<binary>,before:native:<binary>
// In the host of `device`, `--relay=<apk>` measures on the phone that it runs on. The parts `bad`, `first` and `large` press cards only, so they run there.
const { values } = parseArgs({ options: {
    lines: { type: 'string' }, part: { type: 'string' }, runs: { type: 'string', default: '6' }, output: { type: 'string' }, bridge: { type: 'string' },
    relay: { type: 'string' }, only: { type: 'string', default: Object.keys(bad).join(',') },
} })
const output = resolve(values.output)
mkdirSync(output, { recursive: true })
const DesktopApp = { win32: App, darwin: MacApp, linux: LinuxApp }[process.platform]
const lines = values.lines.split(',').map(line => {
    const [name, route, ...binary] = line.split(':')
    return { name, route, binary: resolve(binary.join(':')) }
})
assert.ok(cards[values.part], `--part=${Object.keys(cards).join('|')}`)

/** Runs in the page. Times are taken there on every frame, so the driver asks nothing while something is measured. */
function installScene() {
    const { all, loading, text } = __appRun
    const rows = () => all('[data-chat-index]').filter(row => row.querySelector('.chattext') && !row.querySelector('[data-chat-index]'))
    /** How long the thread of the page was held up at a time, from 50 ms on. */
    const beats = () => {
        const run = { gaps: [], ticks: 0 }
        let last = performance.now()
        const tick = () => {
            const now = performance.now()
            if (now - last > 50) run.gaps.push(Math.round(now - last))
            last = now
            run.ticks++
            if (!run.stop) setTimeout(tick, 4)
        }
        setTimeout(tick, 4)
        return run
    }
    const blocked = run => { run.stop = true; return { longest: Math.max(0, ...run.gaps), over50: run.gaps.reduce((sum, gap) => sum + gap - 50, 0), times: run.gaps.length, ticks: run.ticks } }
    const formatted = value => /«\d+»/.test(value)
    let watched
    globalThis.__scene = {
        /**
         * Presses a card or a chat and waits until every message in sight has gone through its rules, or shows a text if there are none.
         * `text` is when every message in sight had any text, `ms` when all were final. A `capped` wait ends with its limit as the time.
         */
        async open({ card, chat, last, ruled, limitMs, capped }) {
            const found = card ? all(`[data-char-id="${card}"]`) : all('button[data-risu-chat-idx]').filter(element => text(element).includes(chat))
            if (found.length !== 1) throw new Error(`${found.length} of ${card ?? chat}`)
            const run = beats(), from = performance.now()
            found[0].click()
            return new Promise((accept, reject) => {
                let first, done, stable = 0
                const tick = () => {
                    const at = Math.round((performance.now() - from) * 10) / 10
                    const box = document.querySelector('.default-chat-screen')?.getBoundingClientRect()
                    const sight = box ? rows().filter(row => { const { top, bottom } = row.getBoundingClientRect(); return bottom > box.top && top < box.bottom }) : []
                    const texts = sight.map(row => row.querySelector('.chattext').textContent)
                    const there = !loading() && texts.every(value => value.trim()) && sight.some(({ dataset }) => dataset.chatId === last)
                    if (there) first ??= at
                    if (there && (!ruled || texts.every(formatted))) { done ??= at; stable++ } else { done = undefined; stable = 0 }
                    const over = capped && at > limitMs
                    if (stable === 3 || over) {
                        const row = sight.find(({ dataset }) => dataset.chatId === last)
                        accept({ ms: over ? limitMs : done, text: first, rows: sight.length, blocked: blocked(run), shown: row?.querySelector('.chattext').textContent.replace(/\s+/g, ' ').trim() ?? '' })
                    } else if (at > limitMs) reject(new Error(`${card ?? chat} after ${at} ms: ${JSON.stringify(texts.map(value => value.slice(-60)))}, loading ${loading()}`))
                    else requestAnimationFrame(tick)
                }
                requestAnimationFrame(tick)
            })
        },
        /** Notes every change of the reply that holds the label, and when each of its marks was shown first. */
        watchReply(label, ruled) {
            const run = watched = { updates: [], marks: [], beats: beats() }
            const end = ruled ? '«9999»' : '[[end:9999]]'
            let row, last = ''
            const tick = () => {
                if (run.stop) return
                if (!row?.isConnected || !row.textContent.includes(label)) row = all('.chattext').findLast(element => element.textContent.includes(label))
                const value = row?.textContent ?? ''
                if (value !== last) {
                    const at = Date.now()
                    last = value
                    run.updates.push(at)
                    for (const [, mark] of value.matchAll(/w(\d{4})/g)) run.marks[Number(mark)] ??= at
                    if (value.includes(end)) run.done ??= at
                }
                if (run.done && !run.idle && !all('button[aria-labelledby="cancel"]').length && all('.button-icon-send').length === 1) run.idle = Date.now()
                requestAnimationFrame(tick)
            }
            requestAnimationFrame(tick)
        },
        async watchedReply(limitMs) {
            const end = Date.now() + limitMs
            while (!watched.idle) {
                if (Date.now() > end) throw new Error(`the reply is not whole after ${watched.updates.length} updates, done ${watched.done}`)
                await new Promise(resolve => setTimeout(resolve, 200))
            }
            watched.stop = true
            const { updates, marks, done, idle } = watched
            return { updates, marks: Array.from(marks, value => value ?? null), done, idle, blocked: blocked(watched.beats) }
        },
        /** Writes a question and presses the button. Returns the time of the press. */
        async send(question) {
            __appRun.fill('textarea.text-input-area', question)
            await new Promise(resolve => setTimeout(resolve, 500))
            const at = Date.now()
            __appRun.click('.button-icon-send')
            return at
        },
    }
}

const hash = value => createHash('sha256').update(value).digest('hex').slice(0, 12)
const sorted = list => [...list].sort((a, b) => a - b)
const at = (list, share) => sorted(list)[Math.min(list.length - 1, Math.floor(list.length * share))]
const rest = () => delay(1_000)

/** One start of one app with one part. */
class Run {
    constructor(line, run, attempt) {
        this.values = {}
        this.shown = {}
        this.line = line
        this.run = run
        const directory = join(output, `${line.name}-${run}${attempt || ''}`)
        this.app = values.relay ? new MeasuredPhoneApp({ apk: line.binary, relay: values.relay, output: directory }) : new DesktopApp({ binary: line.binary, profile: `agent-rx-${line.name}-${values.part}-${run}${attempt || ''}`.slice(0, 30), output: directory, bridge: values.bridge && resolve(values.bridge), quiet: true })
        this.s = new (values.relay ? DeviceSession : Session)(this.app, line.route)
    }

    note(name, value) {
        assert.ok(Number.isFinite(value), `${name} is ${value}`)
        ;(this.values[name] ??= []).push(value)
    }

    async start() {
        const { s, app } = this
        await s.start(() => ({ more: cards[values.part](), preset: { maxContext: 128_000 }, root: { streamingDisplayOptimizationMode: values.part === 'exact' ? 'off' : 'balanced' } }))
        await app.evaluate(`(${installScene})()`)
        // The first chat of a start loads code that every chat needs.
        await s.openCharacter('second', 'C0029z')
        await s.idle()
        // So does the first request.
        if (values.part === 'chat' || values.part === 'exact') await this.question(undefined, { parts: ['A short answer.'] })
        await s.idle()
        await delay(3_000)
    }

    /** Each start begins with another card, so that no card always has the freshest page. */
    turns(counts) { return counts.map((_, index) => counts[(index + this.run) % counts.length]) }

    async open(name, target) {
        await this.s.openSidebar()
        const { blocked, shown, ...found } = await this.app.evaluate(options => __scene.open(options), { limitMs: 100_000, ...target })
        await this.s.closeSidebar()
        this.note(name, found.ms)
        this.note(`${name}, text`, found.text)
        this.note(`${name}, longest block`, blocked.longest)
        this.shown[name.replace(/ (first|again)$/, '')] ??= hash(shown)
        await rest()
        return found
    }

    async away() { await this.s.openCharacter('second', 'C0029z'); await rest() }
    long(count) { return { card: `rx-long-${count}`, last: `rx-long-${count}-1999`, ruled: count > 0 } }

    async openPart() {
        for (const count of this.turns([240, 20, 0])) for (const turn of ['first', 'again', 'again', 'again']) {
            await this.open(`open chat, ${count} rules ${turn}`, this.long(count))
            await this.away()
        }
        for (const count of this.turns([240, 0])) {
            await this.app.evaluate(options => __scene.open(options), { card: `rx-single-${count}`, last: `rx-single-${count}-start-1`, ruled: count > 0, limitMs: 60_000 })
            await rest()
            for (const size of sizes) for (const turn of ['first', 'again']) for (const variant of variants)
                await this.open(`message of ${size}, ${count} rules ${turn}`, { chat: `rx-single-${count} s${size}v${variant}`, last: `rx-single-${count}-s${size}v${variant}-1`, ruled: count > 0 })
        }
    }

    /** The card without rules comes first, so that what is new for the other one are its rules. */
    async firstPart() {
        const shown = (count, name) => ({ last: `rx-fresh-${count}-${name}-1`, ruled: count > 0 })
        await this.open('fresh app, message without rules', { card: 'rx-fresh-0', ...shown(0, 'a') })
        await this.away()
        await this.memory('memory before the first rules')
        await this.open('fresh app, 240 rules, first message', { card: 'rx-fresh-240', ...shown(240, 'a') })
        await this.open('fresh app, 240 rules, another message', { chat: 'rx-fresh-240 b', ...shown(240, 'b') })
        for (let turn = 0; turn < 3; turn++) {
            await this.away()
            await this.open('fresh app, 240 rules, a message again', { card: 'rx-fresh-240', ...shown(240, 'b') })
        }
        await this.memory('memory after the first rules')
    }

    async memory(name) {
        await delay(5_000)
        const { app, page } = await this.app.memory()
        this.note(`${name}, app MB`, app.mb)
        this.note(`${name}, page MB`, page.mb)
        if (app.peakMb) this.note(`${name}, app peak MB`, app.peakMb)
    }

    async question(name, plan) {
        const { s, app } = this, count = s.main().length
        s.plans.push(plan)
        const pressed = await app.evaluate(question => __scene.send(question), '어제 항구에서 무슨 일이 있었어?')
        const request = await s.request(count)
        if (name) this.note(name, request.at - pressed)
        this.messages = request.body.messages.length
        await until(() => request.finished, 'the end of the reply', 120_000)
        return request
    }

    async stream(count) {
        const { s, app } = this, label = `REPLY${count}`, { parts, marks } = reply(label)
        await app.evaluate((value, ruled) => __scene.watchReply(value, ruled), label, count > 0)
        const request = await this.question(values.part === 'chat' && `send, ${count} rules again`, { parts, delayMs: 20 })
        const seen = await app.evaluate(limit => __scene.watchedReply(limit), 90_000)
        const name = `reply, ${count} rules`, ended = request.sentAt.at(-1)
        const lag = marks.flatMap((part, index) => seen.marks[index] ? [seen.marks[index] - request.sentAt[part]] : [])
        assert.equal(lag.length, marks.length, 'every mark of the reply was shown')
        // The wait before the first update and after the last one counts, so a reply that shows nothing until its end is one long pause.
        const during = seen.updates.filter(time => time > request.sentAt[0] && time <= ended), stops = [request.sentAt[0], ...during, ended]
        const gaps = stops.slice(1).map((time, index) => time - stops[index])
        this.note(`${name}, behind the provider`, at(lag, 0.5))
        this.note(`${name}, behind at most`, Math.max(...lag))
        this.note(`${name}, first text after the first part`, seen.updates.find(time => time > request.sentAt[0]) - request.sentAt[0])
        this.note(`${name}, between updates`, at(gaps, 0.5))
        this.note(`${name}, longest pause`, Math.max(...gaps))
        this.note(`${name}, updates`, during.length)
        this.note(`${name}, final after the end`, seen.done - ended)
        this.note(`${name}, idle after the end`, seen.idle - ended)
        this.note(`${name}, longest block`, seen.blocked.longest)
        this.note(`${name}, blocked over 50 ms`, seen.blocked.over50)
        this.note(`${name}, seconds of the provider`, (ended - request.sentAt[0]) / 1000)
        await s.idle()
        await rest()
    }

    async chatPart() {
        const turns = this.turns([240, 20, 0])
        for (const count of turns) {
            const { rows } = await this.app.evaluate(options => __scene.open(options), { ...this.long(count), limitMs: 60_000 })
            assert.ok(rows)
            if (count === turns[0]) await this.memory('memory with the first chat open')
            await this.question(`send, ${count} rules first`, { parts: ['A short answer. [[end:9998]]'] })
            await this.s.shown(count ? '«9998»' : '[[end:9998]]')
            await this.s.idle()
            await rest()
            await this.stream(count)
        }
        await this.memory('memory after the replies')
    }

    async exactPart() {
        for (const count of this.turns([240, 20, 0])) {
            await this.app.evaluate(options => __scene.open(options), { ...this.long(count), limitMs: 60_000 })
            await rest()
            await this.stream(count)
        }
    }

    async badPart() {
        for (const [name, { rows }] of Object.entries(bad).filter(([name]) => values.only.split(',').includes(name))) for (const turn of ['first', 'again']) {
            await this.open(`${name} rule ${turn}`, { card: `rx-bad-${name}`, last: `rx-bad-${name}-${rows - 1}`, ruled: true, capped: true })
            await this.away()
        }
    }

    async largePart() {
        for (const name of this.turns(Object.keys(large))) for (const turn of ['first', 'again']) {
            await this.open(`message of 40000, ${name} ${turn}`, { card: `rx-large-${name}`, last: `rx-large-${name}-1`, ruled: large[name].count > 0 })
            await this.away()
        }
        await this.memory('memory after the large messages')
    }

    async whole() {
        try {
            await this.start()
            await this[`${values.part}Part`]()
        } catch (error) {
            this.error = `${error}\n${error?.stack ?? ''}`.split('\n').slice(0, 5).join(' | ').slice(0, 1_500)
            await this.app.screenshot('error').catch(() => {})
        }
        const { dialogs, failures } = await this.app.collect().catch(() => ({ dialogs: [], failures: [] }))
        const own = ({ text }) => !text.includes('To use RisuNest, accept')
        this.app.kill()
        await this.app.exited
        this.app.done?.()
        await this.s.provider?.close()
        const errors = this.app.console.filter(({ type }) => type === 'error' || type === 'exception').map(({ text }) => text.slice(0, 300))
        return { part: values.part, line: this.line.name, error: this.error, messages: this.messages, values: this.values, shown: this.shown, notices: [...new Set(dialogs.filter(own).map(({ text }) => text.slice(0, 200)))],
            failures: failures.filter(({ kind }) => kind !== 'resize notice').map(({ text }) => text.slice(0, 300)), errors: [...new Set(errors)].slice(0, 10) }
    }
}

const results = []
for (let run = 0; run < Number(values.runs); run++) for (let turn = 0; turn < lines.length; turn++) {
    const line = lines[(turn + run) % lines.length], from = Date.now()
    let result
    const repeated = []
    // The library is put under a running app, which can refuse it. Nothing is measured until then, so such a start is taken again.
    for (const attempt of ['', 'b', 'c']) {
        result = await new Run(line, run, attempt).whole()
        if (!result.error || Object.keys(result.values).length) break
        repeated.push(result.error.slice(0, 200))
    }
    result = { run, ...result, repeated, seconds: Math.round((Date.now() - from) / 1_000) }
    results.push(result)
    writeFileSync(join(output, 'results.json'), JSON.stringify(results, null, 1))
    const { values: _, ...rest } = result
    console.log(JSON.stringify(rest))
}
process.exit(results.some(({ error }) => error) ? 1 : 0)
