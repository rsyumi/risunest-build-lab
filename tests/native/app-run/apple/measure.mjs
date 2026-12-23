import { execFileSync } from 'node:child_process'
import { mkdirSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { parseArgs } from 'node:util'
import { until } from '../app.mjs'
import { last, words } from '../checks.mjs'
import { token } from '../fixture.mjs'
import { Session } from '../session.mjs'
import { MacApp, memoryOf, SimulatorApp } from './app.mjs'
import { PhoneSession } from './phone.mjs'

// Memory of the app's processes after the start, with a chat of 2,000 messages open, after every send of all of them,
// after a minute of rest and after the page was told that the memory of the machine is low.
const { values } = parseArgs({ options: {
    binary: { type: 'string' }, bridge: { type: 'string' }, output: { type: 'string' }, device: { type: 'string' },
    profile: { type: 'string', default: 'agent-measure' }, route: { type: 'string', default: 'native' }, sends: { type: 'string', default: '10' },
    chat: { type: 'string', default: 'long' }, pause: { type: 'string', default: '500' },
} })
const output = resolve(values.output)
mkdirSync(output, { recursive: true })
const options = { binary: values.binary, bridge: resolve(values.bridge), profile: values.profile, output }
const app = values.device ? new SimulatorApp({ ...options, device: values.device }) : new MacApp({ ...options, binary: resolve(values.binary) })
const s = new (values.device ? PhoneSession : Session)(app, values.route)
const [character, chat] = { long: ['long', 'long-a'], scripted: ['scripted', 'scripted-long'] }[values.chat]
const result = { route: values.route, chat, sendMs: [], settledMs: [], each: [], pages: [], samples: [] }
/** A page that was ended has another process afterwards, and its last sample says how large it was. */
const sample = async () => {
    try {
        const { page } = await app.act('info')
        if (page !== result.pages.at(-1)?.page) result.pages.push({ page, at: Date.now(), sends: result.sendMs.length })
        if (page) result.samples.push([Date.now(), page, Math.round(memoryOf([page])[page].now / 1e6)])
    } catch {}
}
const lowMemory = () => {
    const notify = ['notifyutil', '-p', 'org.WebKit.lowMemory']
    const [command, ...rest] = values.device ? ['xcrun', 'simctl', 'spawn', values.device, ...notify] : notify
    execFileSync(command, rest)
}
const memory = async () => { await delay(10_000); return app.memory() }
try {
    await s.start(() => ({ preset: { maxContext: 128_000 } }))
    app.kill()
    await app.exited
    const from = Date.now()
    await app.launch()
    await s.ready()
    result.startMs = Date.now() - from
    result.start = await memory()
    void (async () => { while (!result.done) { await sample(); await delay(1_000) } })()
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
        await s.submit(`Synthetic question ${index}?`)
        const request = await s.request(count)
        result.sendMs.push(request.at - at)
        result.requestMessages = request.body.messages.length
        await until(() => request.finished, 'the end of the reply', 120_000)
        const ended = Date.now()
        await s.stored(character, chat, value => last(value).data.startsWith(label) && last(value).data.trim().endsWith('end.'), 'the stored reply')
        await s.shown(label)
        await s.idle()
        result.settledMs.push(Date.now() - ended)
        await delay(Number(values.pause))
        result.each.push(await app.memory())
    }
    result.sent = await memory()
    await delay(50_000)
    result.idle = await memory()
    lowMemory()
    result.lowMemory = await memory()
    result.stored = (await s.conversation(character, chat)).message.length
    result.tickets = app.ipc.filter(({ command, result: answer }) => command === 'native_generation_reserve_ollama' && answer?.ticket).length
    result.errors = app.console.filter(({ type }) => type === 'error').map(({ text }) => text.slice(0, 300))
} catch (error) {
    result.error = String(error?.stack ?? error).split('\n').slice(0, 4).join(' | ')
    process.exitCode = 1
    await delay(15_000)
}
result.done = true
app.kill()
await s.provider?.close()
writeFileSync(join(output, 'measure.json'), JSON.stringify(result, null, 1))
console.log(JSON.stringify({ ...result, samples: result.samples.length }))
process.exit()
