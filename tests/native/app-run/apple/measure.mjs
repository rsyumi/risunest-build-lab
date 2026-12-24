import { execFileSync } from 'node:child_process'
import { mkdirSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { parseArgs } from 'node:util'
import { until } from '../app.mjs'
import { last, words } from '../checks.mjs'
import { longChat, token } from '../fixture.mjs'
import { moderate } from '../moderate.mjs'
import { Session } from '../session.mjs'
import { MacApp, memoryOf, SimulatorApp } from './app.mjs'
import { probeLua, watchLua } from './lua.mjs'
import { PhoneSession } from './phone.mjs'

// Memory of the app's processes after the start, with a chat of 2,000 messages open, after every send of all of them,
// after a rest and after the page was told that the memory of the machine is low.
const { values } = parseArgs({ options: {
    binary: { type: 'string' }, bridge: { type: 'string' }, output: { type: 'string' }, device: { type: 'string' },
    profile: { type: 'string', default: 'agent-measure' }, route: { type: 'string', default: 'native' }, sends: { type: 'string', default: '10' },
    chat: { type: 'string', default: 'long' }, pause: { type: 'string', default: '500' }, rest: { type: 'string', default: '50' },
    limit: { type: 'string', default: '3000' }, room: { type: 'boolean', default: false },
} })
const output = resolve(values.output)
mkdirSync(output, { recursive: true })
const options = { binary: values.binary, bridge: resolve(values.bridge), profile: values.profile, output }
const app = values.device ? new SimulatorApp({ ...options, device: values.device }) : new MacApp({ ...options, binary: resolve(values.binary) })
const s = new (values.device ? PhoneSession : Session)(app, values.route)
const [character, chat] = values.chat === 'long' ? ['long', 'long-a'] : ['scripted', 'scripted-long']
/** The scripted chat with a listener that marks the last message of every request: as long as it is, twice as long, or with few but large messages. */
const marked = { marked: () => {}, double: chat => { chat.message = longChat('D', 4000) },
    heavy: chat => { chat.message = longChat('D', 200, index => ` ${`Row ${index} says "one more line" of the ledger.\n`.repeat(500)}`.slice(0, 20_000)) } }[values.chat]
const result = { route: values.route, chat: values.chat, sendAt: [], sendMs: [], requested: [], settledMs: [], each: [], pages: [], samples: [] }
/** A page that was ended has another process afterwards, and its last sample says how large it was. The app itself may be too busy to name the process. */
let asked = false
let highest = 0
const sample = () => {
    if (!asked) {
        asked = true
        app.act('info').then(({ page }) => {
            if (page !== result.pages.at(-1)?.page) result.pages.push({ page, at: Date.now(), sends: result.sendMs.length })
        }).catch(() => {}).finally(() => { asked = false })
    }
    const page = result.pages.at(-1)?.page
    if (!page || result.tooLarge) return
    let size = 0
    try { size = Math.round(memoryOf([page])[page].now / 1e6) } catch {}
    result.samples.push([Date.now(), page, size])
    if (size < highest + 200) return
    highest = size
    console.log(`page ${size} MB after ${result.sendAt.length} sends, ${Math.round((Date.now() - (result.sendAt.at(-1) ?? result.samples[0][0])) / 1_000)} s`)
    // A page of this size makes the machine too slow to say more.
    if (size > Number(values.limit) && !result.tooLarge) {
        result.tooLarge = size
        process.kill(page, 'SIGKILL')
        app.kill()
    }
}
/** A page that fills the memory of the machine answers late. This measures it all the same. */
const patient = async attempt => {
    const limit = Date.now() + 300_000
    for (;;) try { return await attempt() } catch (error) {
        if (result.tooLarge || Date.now() > limit || !String(error).includes('timeout') || result.pages.at(-1)?.page !== result.pages[0].page) throw error
        result.waits = (result.waits ?? 0) + 1
    }
}
/** What the page said was wrong and what it asked, and how many of the rows on the screen carry the text that the Lua listener of the chat adds. */
const observed = async () => {
    result.errors = app.console.filter(({ type }) => type === 'error' || type === 'exception').map(({ at, text }) => [at, text.slice(0, 400)])
    const [rows, listened, dialogs] = await app.evaluate(() => [__appRun.all('.chattext').length,
        __appRun.all('.chattext i').filter(element => /^lua \d+$/.test(element.textContent)).length,
        __appRun.modals().map(modal => __appRun.text(modal).slice(0, 200))])
    Object.assign(result, { rows, listened, dialogs })
    if (marked) result.lua = await app.evaluate(() => globalThis.__appRunLua.calls)
}
const lowMemory = () => {
    const notify = ['notifyutil', '-p', 'org.WebKit.lowMemory']
    const [command, ...rest] = values.device ? ['xcrun', 'simctl', 'spawn', values.device, ...notify] : notify
    execFileSync(command, rest)
}
if (values.chat === 'moderate' || marked) {
    const invoke = app.invoke.bind(app)
    app.invoke = (command, args) => {
        if (command === 'pds_replace_add_characters') for (const value of args.characters) if (value.chaId === character) {
            if (!marked) { moderate(value); continue }
            marked(value.chats.find(({ id }) => id === chat))
            value.triggerscript[0].effect[0].code += `
listenEdit("editRequest", function(id, value)
    value[#value].content = value[#value].content .. " [marked " .. #value .. "]"
    return value
end)`
        }
        return invoke(command, args)
    }
}
const memory = async () => { await delay(10_000); return app.memory() }
try {
    await s.start(() => ({ preset: { maxContext: marked ? 8_000_000 : 128_000 } }))
    app.kill()
    await app.exited
    const from = Date.now()
    await app.launch()
    await s.ready()
    result.startMs = Date.now() - from
    result.start = await memory()
    const { page: first } = await app.act('info')
    result.engine = execFileSync('ps', ['eww', '-o', 'command=', '-p', String(first)], { encoding: 'utf8' }).match(/JSC_\w+=\S*/g) ?? []
    void (async () => { while (!result.done) { sample(); await delay(1_000) } })()
    if (marked) await app.evaluate(watchLua)
    const opened = Date.now()
    if (values.chat === 'long') await s.openCharacter(character, token('A', 1999))
    else await s.at(character, chat)
    result.openMs = Date.now() - opened
    await s.idle()
    result.open = await memory()
    for (let index = 0; index < Number(values.sends); index++) {
        const label = `REPLY${index}END`
        const count = s.main().length
        s.plans.push({ parts: words(label, 40), delayMs: 20 })
        const at = Date.now()
        result.sendAt.push(at)
        await s.submit(`Synthetic question ${index}?`)
        const request = await patient(() => s.request(count))
        result.sendMs.push(request.at - at)
        result.requested.push(result.samples.at(-1)?.[2])
        result.requestMessages = request.body.messages.length
        // Without its Worker the app runs the script in the page, with another file.
        const lost = marked && await app.evaluate(() => globalThis.__appRunLua.calls.find(({ kind, error }) => kind === 'prepare' && error)?.error)
        if (lost) throw new Error(`the script runs without its Worker: ${lost}`)
        if (marked) (result.marks ??= []).push(request.body.messages.at(-1).content.slice(-60))
        await until(() => request.finished, 'the end of the reply', 300_000)
        const ended = Date.now()
        await patient(() => s.stored(character, chat, value => last(value).data.startsWith(label) && last(value).data.trim().endsWith('end.'), 'the stored reply'))
        await patient(() => s.shown(label))
        await patient(() => s.idle())
        result.settledMs.push(Date.now() - ended)
        await delay(Number(values.pause))
        result.each.push(await app.memory())
        console.log(`send ${index + 1}: page ${result.each.at(-1).page?.mb} MB, request at ${result.requested.at(-1)} MB after ${result.sendMs.at(-1)} ms`)
    }
    result.sent = await memory()
    await delay(Number(values.rest) * 1_000)
    result.idle = await memory()
    lowMemory()
    result.lowMemory = await memory()
    result.stored = (await s.conversation(character, chat)).message.length
    result.tickets = app.ipc.filter(({ command, result: answer }) => command === 'native_generation_reserve_ollama' && answer?.ticket).length
    await observed()
    if (values.room) result.room = await app.act('evaluate', { source: `return JSON.stringify(await (${probeLua})())` }, 900_000).then(JSON.parse)
} catch (error) {
    result.error = String(error?.stack ?? error).split('\n').slice(0, 4).join(' | ')
    process.exitCode = 1
    if (!result.tooLarge) await observed().catch(() => {})
    await delay(15_000)
}
result.done = true
result.files = app.files
app.kill()
await s.provider?.close()
writeFileSync(join(output, 'measure.json'), JSON.stringify(result, null, 1))
console.log(JSON.stringify({ ...result, samples: result.samples.length, highest: Math.max(0, ...result.samples.map(([, , size]) => size)) }))
process.exit()
