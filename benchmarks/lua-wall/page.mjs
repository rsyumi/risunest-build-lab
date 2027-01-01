// The same scripts on the Lua of the page (Wasmoon), for comparison. usage: node page.mjs <output file>
import { readFileSync, writeFileSync } from 'node:fs'
import { performance } from 'node:perf_hooks'
import { LuaFactory } from 'wasmoon'

const read = path => readFileSync(new URL(path, import.meta.url), 'utf8')
const factory = new LuaFactory()
await factory.mountFile('json.lua', read('../../public/lua/json.lua'))
const script = read('host/scripts/work.lua') + `
function getFullChat(id) return json.decode(getFullChatMain(id)) end
function getChat(id, index) return json.decode(getChatMain(id, index)) end
function echoState(id, name, value) return json.decode(echoText(id, name, json.encode(value))) end
`
const rows = Array.from({ length: 249 }, (_, index) => {
    let text = `row ${index} `
    while (Buffer.byteLength(text) < 2100) text += '<b>some "quoted" text</b>\n가나다 '
    return { role: index % 2 === 0 ? 'user' : 'char', data: text }
})
const variables = new Map()
async function open() {
    const engine = await factory.createEngine({ injectObjects: true, enableProxy: false, functionTimeout: 60000 })
    engine.global.set('getChatVar', (_, key) => variables.get(key) ?? 'null')
    engine.global.set('setChatVar', (_, key, value) => { variables.set(key, value) })
    engine.global.set('echoText', (_, __, text) => text)
    engine.global.set('getFullChatMain', () => JSON.stringify(rows))
    engine.global.set('getChatMain', (_, index) => JSON.stringify(rows[index] ?? null))
    for (let index = 0; index < 44; index++) engine.global.set(`filler${index}`, () => undefined)
    await engine.doString(script)
    return engine
}
const middle = values => values.sort((a, b) => a - b)[values.length >> 1]
const lines = []
const engine = await open()
for (const [name, rounds] of [['nothing', 400], ['arithmetic', 15], ['html', 25], ['json_case', 15], ['calls', 25], ['states', 15], ['full_chat', 15], ['one_chat', 15], ['big_value', 15], ['objects', 15]]) {
    const call = engine.global.get(name)
    const times = []
    let result
    for (let round = 0; round < rounds; round++) { const start = performance.now(); result = call(); times.push(performance.now() - start) }
    lines.push({ run: 'page', name, page_ms: +middle(times).toFixed(4), result })
}
const times = []
for (let round = 0; round < 20; round++) { const start = performance.now(); const next = await open(); times.push(performance.now() - start); next.global.close() }
lines.push({ run: 'page', name: 'start', page_ms: +middle(times).toFixed(4) })
writeFileSync(process.argv[2], lines.map(line => JSON.stringify(line)).join('\n') + '\n')
console.log(lines.map(line => JSON.stringify(line)).join('\n'))
