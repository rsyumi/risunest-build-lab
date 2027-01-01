import { join, resolve } from 'node:path'
import { parseArgs } from 'node:util'
import { measureBaseline } from '../baselineMeasure.mjs'
import { SimulatorApp } from './app.mjs'
import { DeviceApp } from './device/app.mjs'
import { PhoneSession } from './phone.mjs'

// `baselineMeasure.mjs` for builds of the iPhone simulator, which share one identifier: each run installs its build anew. On macOS that file runs by itself.
// On a real phone the line names the identifier of an installed app, of which the phone holds one for each build, and no further runs follow uneven ones.
// node baseline.mjs --lines=main:typescript:<app folder>,rust:native:<app folder> --device=<simulator> --bridge=<library> --chat=short,usual --runs=2 --output=<folder>
const { values } = parseArgs({ options: {
    lines: { type: 'string' }, device: { type: 'string' }, bridge: { type: 'string' }, output: { type: 'string' }, chat: { type: 'string' },
    runs: { type: 'string', default: '2' }, sends: { type: 'string', default: '10' }, later: { type: 'string', default: '60' }, display: { type: 'string', default: 'balanced' }, trace: { type: 'boolean', default: false }, identifier: { type: 'string', default: 'io.github.rsyumi.risunest' },
} })
const onPhone = process.platform === 'ios'
const lines = values.lines.split(',').map(line => { const [name, route, ...binary] = line.split(':'); return { name, route, binary: onPhone ? binary.join(':') : resolve(binary.join(':')) } })
let failed = false
for (const chat of values.chat.split(',')) {
    const runs = await measureBaseline({ lines, chat, display: values.display, trace: values.trace, runs: Number(values.runs), sends: Number(values.sends), laterMs: Number(values.later) * 1000, output: join(resolve(values.output), chat), platform: 'ios', more: !onPhone,
        SessionType: PhoneSession, makeApp: ({ binary, ...options }) => onPhone ? new DeviceApp({ ...options, binary }) : new SimulatorApp({ ...options, binary: values.identifier, bundle: binary, device: values.device, bridge: resolve(values.bridge) }) })
    failed ||= runs.some(({ error }) => error)
}
process.exit(failed ? 1 : 0)
