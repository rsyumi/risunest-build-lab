import { join, resolve } from 'node:path'
import { parseArgs } from 'node:util'
import { measureBaseline } from '../baselineMeasure.mjs'
import { AndroidPhoneSession, MeasuredAndroidPhoneApp } from './app.mjs'

// The measuring of `baselineMeasure.mjs` on a phone.
// app-run-host measure.js --lines=main:typescript:<apk>,rust:native:<apk> --relay=<apk> --chat=usual,long --runs=2 --output=<folder>
const { values } = parseArgs({ options: {
    lines: { type: 'string' }, relay: { type: 'string' }, chat: { type: 'string' }, runs: { type: 'string', default: '2' }, sends: { type: 'string', default: '6' }, later: { type: 'string', default: '20' },
    output: { type: 'string' }, display: { type: 'string', default: 'balanced' },
} })
const lines = values.lines.split(',').map(line => { const [name, route, binary] = line.split(':'); return { name, route, binary } })
let failed = false
for (const chat of values.chat.split(',')) {
    const runs = await measureBaseline({ lines, chat, display: values.display, platform: 'android phone', runs: Number(values.runs), sends: Number(values.sends), laterMs: Number(values.later) * 1000, more: false,
        output: join(resolve(values.output), chat), SessionType: AndroidPhoneSession, makeApp: ({ binary, output }) => new MeasuredAndroidPhoneApp({ apk: binary, relay: values.relay, output }) })
    failed ||= runs.some(({ error }) => error)
}
process.exitCode = failed ? 1 : 0
