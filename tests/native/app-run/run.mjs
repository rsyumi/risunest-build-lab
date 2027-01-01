import assert from 'node:assert/strict'
import { mkdirSync, readdirSync, readFileSync, writeFileSync, existsSync, statSync } from 'node:fs'
import { basename, join, resolve } from 'node:path'
import { parseArgs } from 'node:util'
import { androidTarget } from '../../../benchmarks/support/androidTarget.mjs'
import { AndroidApp } from './android.mjs'
import { androidGroups } from './androidChecks.mjs'
import { App, told } from './app.mjs'
import { MacApp, SimulatorApp } from './apple/app.mjs'
import { DeviceApp } from './apple/device/app.mjs'
import { phone, PhoneSession } from './apple/phone.mjs'
import { groups as chatGroups, stillSaves } from './checks.mjs'
import { AndroidPhoneApp, AndroidPhoneSession } from './device/app.mjs'
import { featureGroups } from './featureChecks.mjs'
import { hookConsent } from './fixture.mjs'
import { LinuxApp } from './linux/app.mjs'
import { Session } from './session.mjs'
import { SyncSession, syncGroups } from './syncChecks.mjs'

const { values } = parseArgs({ options: {
    binary: { type: 'string' }, output: { type: 'string' }, groups: { type: 'string' }, bridge: { type: 'string' }, device: { type: 'string' },
    routes: { type: 'string', default: 'typescript,native' }, checks: { type: 'string' },
    apk: { type: 'string' }, serial: { type: 'string' }, avd: { type: 'string' }, 'adb-port': { type: 'string', default: '5037' }, 'sync-server': { type: 'string' },
    // On a real Android phone the driver runs there itself, in the host of `device`, with `--apk` and the APK of its relay.
    relay: { type: 'string' },
} })
const DesktopApp = { win32: App, darwin: MacApp, linux: LinuxApp }[process.platform]
// On a real iPhone the driver runs there itself.
const PhoneApp = process.platform === 'ios' ? DeviceApp : SimulatorApp
assert.ok(values.apk || values.device || DesktopApp, 'The checks drive WebView2, WKWebView or WebKitGTK, or an Android emulator with --apk')
assert.ok((values.binary || values.apk) && values.output, '--binary=<agent build> or --apk=<agent APK> --serial=<emulator> --avd=<disposable AVD>, --output=<new directory>')
assert.ok(values.apk || process.platform === 'win32' || values.bridge, '--bridge=<library made from apple/bridge.m or linux/bridge.c>')
// On a simulator and on a phone the binary is the identifier of the installed app.
const binary = values.device ? values.binary : resolve(values.apk ?? values.binary)
const target = values.apk && !values.relay && androidTarget(values)
const groups = [...chatGroups, ...featureGroups, ...(values['sync-server'] && !target ? syncGroups : [])]
const output = resolve(values.output)
mkdirSync(output, { recursive: true })
const wanted = values.groups?.split(',')
// A phone runs the other groups of the desktop only by name, since not each of their checks finds its way on a small screen.
const available = values.device || values.relay ? [phone, ...featureGroups, ...wanted ? chatGroups : []] : target ? androidGroups(groups) : groups
assert.ok(!wanted?.includes('sync') || values['sync-server'], '--sync-server=<build of server/sync> for the group sync')
const results = []

function record(route, group, id, status, detail) {
    results.push({ route, group, id, status, ...detail })
    writeFileSync(join(output, 'results.json'), JSON.stringify(results, null, 1))
    console.log(`${status.toUpperCase().padEnd(4)} ${route.padEnd(10)} ${id}${detail.error ? `\n       ${detail.error}` : ''}`)
}

/** Names of checks that end the page. What it could not save would end with it, unseen. */
const endsPage = /\b(reload|restart|ends|ended|lost|closes|closed|Back)\b/
const lostSave = /could not be saved|too large to save/
const describe = error => told(error).split('\n').slice(0, error?.code === 'ERR_ASSERTION' ? 20 : 4).join(' | ').slice(0, 1_200)
function* logFiles(directory) {
    if (!existsSync(directory)) return
    for (const entry of readdirSync(directory, { withFileTypes: true, recursive: true })) {
        const file = join(entry.parentPath, entry.name)
        if (entry.isFile() && /\.(log|txt|dmp|json)$/.test(entry.name) && statSync(file).size < 8e6) yield file
    }
}

async function runGroup(route, group) {
    const directory = join(output, `${group.id}-${route}`)
    const profile = `agent-app-run-${group.id}-${route === 'native' ? 'n' : 't'}`.slice(0, 32)
    const options = { binary, profile, output: directory, bridge: values.bridge && resolve(values.bridge), device: values.device }
    const app = values.relay ? new AndroidPhoneApp({ apk: binary, relay: values.relay, output: directory }) : target ? new AndroidApp({ target, apk: binary, output: directory, display: group.display, origin: () => session.provider.origin })
        : values.device ? new PhoneApp(options) : new DesktopApp(options)
    if (!values.device && !values.relay) assert.ok(!app.profileExists(), `the synthetic profile ${profile} is new`)
    const session = new (values.relay ? AndroidPhoneSession : values.device ? PhoneSession : group.session ?? Session)(app, route)
    if (target) session.narrow = group.display === 'phone'
    if (group.session === SyncSession) {
        session.syncServer = resolve(values['sync-server'])
        session.peerApp = Object.assign(new DesktopApp({ ...options, profile: `agent-app-run-${group.id}-peer`, output: join(directory, 'peer') }), { left: 700 })
    }
    session.spans = []
    try {
        await session.start(origin => group.options?.(origin) ?? {})
    } catch (error) {
        await app.screenshot('start').catch(() => {})
        record(route, group.id, `${group.id}: start`, 'fail', { error: describe(error) })
        app.kill()
        await session.provider?.close()
        app.done?.()
        for (const one of [app, ...session.others ?? []]) keep(one)
        return
    }
    /** Whatever the group tests, its page has to be able to save. */
    const look = async when => {
        // On a phone the settings open from another place.
        if (session.narrow) return
        const from = Date.now(), id = `6 ${group.id}: a changed setting is saved ${when}`
        session.spans.push({ from, id })
        try {
            await stillSaves(session)
            record(route, group.id, id, 'pass', { ms: Date.now() - from })
        } catch (error) {
            const dialogs = await app.evaluate(() => __appRun.modals().map(modal => __appRun.text(modal).slice(0, 400))).catch(String)
            await app.screenshot(`saved-${when.replaceAll(/\W+/g, '-')}`).catch(() => {})
            record(route, group.id, id, 'fail', { ms: Date.now() - from, error: describe(error), dialogs })
            if (app.child) await recover(session)
        }
    }
    for (const [id, check] of group.checks) {
        if (values.checks && !values.checks.split(',').includes(id.split(' ')[0])) continue
        if (endsPage.test(id)) await look(`before ${id.split(' ')[0]}`)
        const at = Date.now()
        const name = id.split(' ')[0]
        session.spans.push({ from: at, id })
        try {
            const evidence = await check(session)
            record(route, group.id, id, 'pass', { ms: Date.now() - at, evidence })
        } catch (error) {
            const state = await app.evaluate(() => ({ dialogs: __appRun.modals().map(modal => __appRun.text(modal).slice(0, 400)),
                rows: __appRun.rows().slice(-6).map(({ index, text }) => [index, text.slice(0, 160)]),
                composer: document.querySelector('textarea.text-input-area')?.value ?? null })).catch(String)
            for (const one of [app, ...session.others ?? []]) await one.screenshot(name).catch(() => {})
            const requests = session.provider.requests.slice(-3).map(({ kind, path, streamed, sent, held, closed }) => ({ kind, path, streamed, sent, held, closed }))
            record(route, group.id, id, 'fail', { ms: Date.now() - at, error: describe(error), state, requests,
                ipc: app.ipc.slice(-60).map(({ command, answer, result }) => [command, ...(answer === 'error' || /^native_generation_(res|exe|fin)/.test(command) ? [JSON.stringify(result)?.slice(0, 400)] : [])]) })
            if (!app.child) break
            await recover(session)
        }
    }
    if (app.child) await look('at the end')
    const exit = await session.close().catch(error => ({ error: describe(error) }))
    app.done?.()
    record(route, group.id, `6 ${group.id}: errors, panics and dialogs`, ...judge(session, exit, directory))
    for (const one of [app, ...session.others ?? []]) keep(one)
    writeFileSync(join(directory, 'requests.json'), JSON.stringify(session.provider.requests, null, 1))
}

/** Writes down what an app asked its core and what it wrote to its console. */
function keep({ ipc, console: lines, output: directory }) {
    mkdirSync(directory, { recursive: true })
    writeFileSync(join(directory, 'ipc.json'), JSON.stringify(ipc.map(({ at, command, ms, bytes, answer, result, args }) =>
        ({ at, command, ms, bytes, answer, args: JSON.stringify(args)?.slice(0, 300), result: JSON.stringify(result)?.slice(0, 400) }))))
    writeFileSync(join(directory, 'console.json'), JSON.stringify(lines, null, 1))
}

/** Leaves a failed check behind: nothing generates, no dialog waits and the next check starts from a fresh page. */
async function recover(session) {
    session.plans.length = 0
    session.provider.release()
    const done = session.expect()
    const reloaded = async one => {
        await one.app.reload()
        await one.ready()
    }
    try {
        for (const one of [session, session.peer]) if (one?.app.child) {
            // A reply that ends beside the reload can pause the new page, and the next reload ends that.
            await reloaded(one).catch(() => reloaded(one))
        }
        await done()
    } catch (error) { console.log(`       not recovered: ${describe(error)}`) }
}

function judge(session, exit, directory) {
    const { app } = session
    const expected = at => session.expected.some(({ from, to }) => at >= from - (app.slack ?? 0) && at <= to)
    const during = at => spans.findLast(span => span.from <= at)?.id ?? 'start'
    const spans = session.spans
    const list = (entries, read) => {
        const found = new Map()
        for (const entry of entries) {
            const text = read(entry)
            const known = found.get(text) ?? { times: 0, during: new Set(), text }
            known.times += 1
            known.during.add(during(entry.at))
            found.set(text, known)
        }
        return [...found.values()].map(value => ({ ...value, during: [...value.during] }))
    }
    const unexpected = entries => entries.filter(({ at }) => !expected(at))
    // A call belongs to a check until it is answered.
    const refused = app.ipc.filter(({ answer, at, ms = 0 }) => answer === 'error' && !expected(at) && !expected(at + ms))
    // A read of a revision that a commit has replaced: the page asks again for the current one.
    // A write beside the end of a reply is refused in the same way, and the page writes the same again.
    // The HTTP plugin also cancels a body that it has read to its end, and drops the answer.
    const written = ({ args }) => JSON.stringify({ ...args?.commit, expectedRevision: null })
    const raced = ({ at, command, result, args }) => (command === 'pds_acquire_revision' && result?.code === 'revision-conflict')
        || (command === 'pds_read_native_receive_evidence' && result?.code === 'revision-conflict' && app.ipc.some(call => call.command === command && call.answer === 'ok' && call.at > at))
        || (command === 'pds_commit' && result?.code === 'revision-conflict'
            && app.ipc.some(call => call.command === command && call.answer === 'ok' && call.at > at && written(call) === written({ args })))
        // The sweep of the maintenance and a step of the sync find each other busy, and the app takes the next turn.
        || (command === 'pds_message_object_sweep' && result?.code === 'commit-busy')
        || (command.startsWith('server_sync_lww_') && result?.code === 'library-operation-busy' && app.ipc.some(call => call.command === command && call.answer === 'ok' && call.at > at))
        // The mark of a later revision has overtaken this one.
        || (command === 'pds_commit_working_set_change_cursor' && result?.message === 'Content index rebuild required'
            && app.ipc.some(call => call.command === command && call.answer === 'ok' && call.args?.revision > args?.revision && call.at >= at))
        || (command === 'plugin:http|fetch_cancel_body' && /resource id \d+ is invalid/.test(String(result)))
    // The app writes a nameless error down without a dialog.
    const nameless = ({ at, text }) => text === 'Script error.' && app.failures.some(failure => failure.kind === 'nameless error' && Math.abs(failure.at - at) < 1_000)
    // On iOS Tauri takes over the output of the app, so there only the app's own log tells of a panic.
    const logs = [...logFiles(directory), ...logFiles(join(app.data, '..'))]
    const own = logs.filter(file => basename(file) === 'risunest.log')
    const found = {
        exits: app.exits,
        logLines: own.map(file => readFileSync(file, 'utf8').split('\n').length - 1),
        failures: list(unexpected(app.failures).filter(({ kind }) => kind !== 'resize notice' && kind !== 'nameless error'), ({ kind, text }) => `${kind}: ${text}`),
        resizeNotices: app.failures.filter(({ kind }) => kind === 'resize notice').length,
        namelessErrors: app.failures.filter(({ kind }) => kind === 'nameless error').length,
        // After this warning every answer of the core takes a slower way.
        console: list(unexpected(app.console).filter(entry => ['error', 'exception', 'assert'].includes(entry.type) && !nameless(entry)
            || entry.text.startsWith('IPC custom protocol failed')), ({ text }) => text),
        dialogs: list(app.dialogs.filter(({ at, text }) => !expected(at) || lostSave.test(text))
            .filter(({ text }) => !text.includes('To use RisuNest, accept') && !text.includes(hookConsent)), ({ text }) => text),
        refused: list(refused.filter(call => !raced(call)), ({ command, result }) => `${command}: ${JSON.stringify(result)?.slice(0, 300)}`),
        raced: list(refused.filter(raced), ({ command }) => command),
        panics: logs.flatMap(file => readFileSync(file, 'utf8').split('\n').filter(line => /panicked at|panic captured|fatal runtime error|FATAL EXCEPTION/.test(line)).map(line => line.slice(0, 400))),
        warnings: list(app.console.filter(({ type }) => type === 'warning'), ({ text }) => text.slice(0, 300)).slice(0, 30),
        whileExpected: list(app.console.filter(({ at, type }) => expected(at) && ['error', 'exception'].includes(type)), ({ text }) => text.slice(0, 300)).slice(0, 20),
    }
    const clean = !exit?.error && ['failures', 'console', 'dialogs', 'refused', 'panics'].every(kind => !found[kind].length) && app.exits.every(({ code }) => code === 0)
    return [clean ? 'pass' : 'fail', { ...found, ...(exit?.error ? { error: exit.error } : {}) }]
}

if (values.apk) {
    const device = await (values.relay ? new AndroidPhoneApp({ apk: binary, relay: values.relay, output }) : new AndroidApp({ target, apk: binary, output })).prepare()
    writeFileSync(join(output, 'device.json'), JSON.stringify(device))
    console.log(JSON.stringify(device))
}
for (const route of values.routes.split(',')) {
    for (const group of available) {
        if (wanted && !wanted.includes(group.id)) continue
        if (route === 'typescript' && !group.short && !wanted && !values.device) continue
        await runGroup(route, group)
    }
}
const failed = results.filter(({ status }) => status !== 'pass').length
console.log(`\n${results.length - failed} passed, ${failed} failed`)
process.exitCode = failed ? 1 : 0
