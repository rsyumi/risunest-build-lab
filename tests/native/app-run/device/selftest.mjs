import assert from 'node:assert/strict'
import { execFile, spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { connect } from 'node:net'
import { join } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { promisify } from 'node:util'
import { crc32 } from 'node:zlib'
import { startProvider } from '../provider.mjs'

// What the host and the modules of `node` do, without an app: app-run-host selftest.js <empty folder>
const folder = process.argv[2], run = promisify(execFile)

const text = 'Hafen 항구 ⚓ 🛶'
assert.equal(Buffer.from(Buffer.from(text).toString('base64'), 'base64').toString(), text)
assert.equal(createHash('sha256').update('abc').digest('hex'), 'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad')
assert.equal(crc32(Buffer.from('xx123456789x').subarray(2, 11)), 0xcbf43926, 'a part of an array is its own bytes')
assert.deepEqual([3_723, 200, 1_234_567].map(value => value.toLocaleString('en-US')), ['3,723', '200', '1,234,567'])
assert.deepEqual({ a: [1, { b: 2 }] }, { a: [1, { b: 2 }] })
assert.equal((() => 1).toString(), '() => 1', 'a function keeps its source')
assert.equal(new URL('../b/c?d', 'http://127.0.0.1:81/a/x/y').href, 'http://127.0.0.1:81/a/b/c?d')

mkdirSync(join(folder, 'one/two'))
writeFileSync(join(folder, 'one/two/file.txt'), text)
assert.equal(readFileSync(join(folder, 'one/two/file.txt'), 'utf8'), text)
assert.equal(statSync(join(folder, 'one/two/file.txt')).size, Buffer.byteLength(text))
assert.deepEqual(readdirSync(folder, { withFileTypes: true, recursive: true }).filter(entry => entry.isFile()).map(({ name }) => name), ['file.txt'])
rmSync(join(folder, 'one'))
assert.ok(!existsSync(join(folder, 'one')))

assert.equal((await run('/bin/sh', ['-c', 'echo one; echo two'])).stdout, 'one\ntwo\n')
assert.match(await run('/bin/sh', ['-c', 'echo bad >&2; exit 3']).then(() => '', String), /ended with 3: bad/)
assert.match(await run('/bin/sh', ['-c', 'sleep 30'], { timeout: 200 }).then(() => '', String), /signal 15/)
assert.equal(spawnSync('/bin/sh', ['-c', 'printf here']).stdout.toString(), 'here')
const from = performance.now()
await delay(120)
assert.ok(performance.now() - from >= 119 && performance.now() - from < 400, 'a timer keeps its time')

/** One request over a connection of its own, and what came back when. */
const post = (origin, body, cutAfter = Infinity) => new Promise((resolve, reject) => {
    const found = [], socket = connect(Number(new URL(origin).port), {
        open: () => socket.write(`POST /v1/chat/completions HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: ${Buffer.byteLength(body)}\r\n\r\n${body}`),
        data(part) { found.push(Buffer.from(part).toString()); if (found.length === cutAfter) { socket.destroy(); resolve(found) } }, end: () => resolve(found), fail: reject,
    })
})
const plans = [{ parts: ['one ', 'two ', 'three'], delayMs: 60 }, { parts: Array.from({ length: 50 }, () => 'more '), delayMs: 40 }, { parts: ['whole'] }]
const provider = await startProvider(() => plans.shift())
const body = streamed => JSON.stringify({ stream: streamed, messages: [{ role: 'user', content: `${text} ${'x'.repeat(400_000)}` }] })
const parts = await post(provider.origin, body(true))
assert.ok(parts.length >= 4, `${parts.length} parts came one by one`)
assert.match(parts.join(''), /one [^]*two [^]*three[^]*\[DONE\][^]*0\r\n\r\n$/)
await delay(50)
const [first] = provider.requests
assert.deepEqual([first.finished, first.closed, first.sentAt.length, first.body.messages[0].content.slice(0, text.length)], [true, true, 3, text])
await post(provider.origin, body(true), 3)
await delay(200)
assert.deepEqual([provider.requests[1].finished, provider.requests[1].closed], [false, true], 'the provider sees that a reader left')
assert.match((await post(provider.origin, body(false))).join(''), /content-length: \d+[^]*whole/)
const { port } = new URL(provider.origin)
// A reader can leave as soon as it has the last part, before the host tells that the part is out.
const leaving = await new Promise(resolve => {
    const server = createServer((_, response) => { response.on('close', () => resolve(response.writableFinished)); response.write('a'); response.end('b'); globalThis.__event(99_999, 'end') })
    server.listen(0, '127.0.0.1', () => { globalThis.__event(server.id, 'accept', 99_999); globalThis.__event(99_999, 'data', Buffer.from('GET / HTTP/1.1\r\n\r\n')) })
})
assert.equal(leaving, true, 'the answer was whole when its reader left')
assert.equal((await fetch(`http://127.0.0.1:${port}/nowhere`)).status, 404)
await provider.close()
console.log('the host works')
