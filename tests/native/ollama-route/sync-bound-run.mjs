// Two synthetic agent devices bound to one running local RisuNest Sync server through the real settings screen.
// Device A sends natively to the loopback Ollama fixture and device B receives the stored reply; A then sends again
// and its WebView reloads while the provider reply is held. Windows only, ordinary agent executable, fresh profiles.
import assert from 'node:assert/strict'
import { execFile, spawn } from 'node:child_process'
import { createHash, randomUUID } from 'node:crypto'
import { copyFileSync, existsSync, mkdirSync, readFileSync, realpathSync, writeFileSync } from 'node:fs'
import { createConnection } from 'node:net'
import { dirname, join, resolve } from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { setTimeout as delay } from 'node:timers/promises'
import { promisify } from 'node:util'
import { REALM_BLOCKED_URL_PATTERNS } from '../../../scripts/realmBlocklist.mjs'
import { DEFAULT_PLUGIN_NAMES } from '../../../src/ts/plugins/defaultPlugins.ts'
import { languageEnglish } from './language.mjs'
import { startOllamaFixture } from '../ollamaFixture.mjs'
import { UiDriver, until } from './driver.mjs'
import { launchSpecification, ownedCommandLinePattern, ownedProcessScript } from './launch.mjs'

const exec = promisify(execFile)
const q = JSON.stringify
const root = resolve(import.meta.dirname, '../../..')
const argument = name => process.argv.find(value => value.startsWith(`--${name}=`))?.slice(name.length + 3)
const required = name => {
    const value = argument(name)
    if (!value) throw new Error(`sync-bound:missing---${name}`)
    return value
}
const sha256 = file => createHash('sha256').update(readFileSync(file)).digest('hex')
const normalize = path => resolve(path).toLowerCase()
const serverCopy = languageEnglish.risuNest.serverSync
const sends = [
    { name: 'send', input: 'Synthetic bound question.', reply: 'Synthetic bound reply.', reload: false },
    { name: 'reload-during-send', input: 'Synthetic bound question before reload.', reply: 'Synthetic bound reply after reload.', reload: true },
]
const messagesKey = q(['messages', 'character', 'conversation'])

if (process.platform !== 'win32') throw new Error('sync-bound:Windows-only')
assert.ok(process.env.LOCALAPPDATA && process.env.APPDATA)
const inputBinary = resolve(required('binary'))
assert.equal(sha256(inputBinary), required('binary-sha256'), 'Qualified executable hash')
const build = JSON.parse(readFileSync(required('build-manifest'), 'utf8'))
const manifest = JSON.parse(readFileSync(required('execution-manifest'), 'utf8'))
assert.equal(build.schema, 'risunest.ollama-ui/v1')
assert.equal(build.mode, 'agent')
assert.equal(build.entry, 'src/main.ts')
for (const [file, hash] of Object.entries({ ...build.sourceHashes, ...manifest.sources, ...manifest.instrumentation })) {
    assert.equal(sha256(resolve(root, file)), hash, `Build source mismatch: ${file}`)
}
const cdpPorts = required('cdp-ports').split(',').map(Number)
const endpoint = new URL(required('sync-endpoint'))
const registrations = [resolve(required('registration-a')), resolve(required('registration-b'))]
assert.equal(cdpPorts.length, 2, 'One CDP port per device')
assert.ok(cdpPorts.every(port => Number.isInteger(port) && port > 1024 && port < 65536) && cdpPorts[0] !== cdpPorts[1])
assert.ok(endpoint.protocol === 'http:' && endpoint.hostname === '127.0.0.1' && endpoint.pathname === '/' && endpoint.port,
    'A loopback Sync server')
const diagnostic = argument('diagnostic')
assert.ok(diagnostic === undefined || diagnostic === 'startup-only', 'Known diagnostic mode')

// Each file holds one device's registration code; only the endpoint it names is compared, nothing of it is printed.
for (const file of registrations) {
    let named
    try {
        const code = new URL(readFileSync(file, 'utf8').trim())
        if (`${code.protocol}//${code.host}${code.pathname}` !== 'risunestlocal://sync-server/register') throw new Error()
        named = new URL(JSON.parse(Buffer.from(code.hash.slice(1), 'base64url').toString()).endpoint).origin
    } catch {
        throw new Error('sync-bound:registration-file-unreadable')
    }
    assert.equal(named, endpoint.origin, 'Registration names the supplied Sync server')
}
assert.notEqual(sha256(registrations[0]), sha256(registrations[1]), 'One registration per device')

const runId = randomUUID().replaceAll('-', '')
const output = resolve(root, '.tmp/test-results/ollama-route', runId, 'sync-bound')
mkdirSync(join(output, 'binary'), { recursive: true })
const executable = join(output, 'binary', `RisuNest-${sha256(inputBinary).slice(0, 16)}.exe`)
copyFileSync(inputBinary, executable)
const run = { schema: 'risunest.ollama-ui-sync-bound/v1', runId, binaryHash: sha256(executable), build, executionManifest: manifest,
    diagnostic: diagnostic ?? null, cdpPorts, syncServer: endpoint.origin, devices: [], steps: [], phases: [],
    platform: 'windows', otherPlatforms: 'intentionally not executed' }
const report = () => writeFileSync(join(output, 'report.json'), JSON.stringify(run, null, 2))
const step = name => { run.steps.push({ name, at: new Date().toISOString() }); report() }

function portOpen(port) {
    return new Promise(accept => {
        const socket = createConnection(Number(port), '127.0.0.1')
        const settle = value => { socket.destroy(); accept(value) }
        socket.once('connect', () => settle(true))
        socket.once('error', () => settle(false))
        socket.setTimeout(500, () => settle(false))
    })
}

async function connect(url) {
    const socket = new WebSocket(url)
    await new Promise((accept, reject) => {
        const timer = setTimeout(() => { socket.close(); reject(new Error('sync-bound:CDP-open-timeout')) }, 5_000)
        socket.addEventListener('open', () => { clearTimeout(timer); accept() }, { once: true })
        socket.addEventListener('error', () => { clearTimeout(timer); reject(new Error('sync-bound:CDP-open-error')) }, { once: true })
    })
    let sequence = 0
    const pending = new Map()
    socket.addEventListener('message', event => {
        const message = JSON.parse(String(event.data))
        const item = pending.get(message.id)
        if (!item) return
        pending.delete(message.id)
        clearTimeout(item.timer)
        message.error ? item.reject(new Error(`sync-bound:CDP-${item.method}`)) : item.accept(message.result)
    })
    socket.addEventListener('close', () => {
        for (const item of pending.values()) { clearTimeout(item.timer); item.reject(new Error('sync-bound:CDP-closed')) }
        pending.clear()
    })
    const send = (method, params = {}, timeoutMs = 30_000) => new Promise((accept, reject) => {
        const id = ++sequence
        const timer = setTimeout(() => { pending.delete(id); reject(new Error(`sync-bound:CDP-timeout-${method}`)) }, timeoutMs)
        pending.set(id, { accept, reject, timer, method })
        socket.send(q({ id, method, params }))
    })
    return { send, close: () => socket.close(), isOpen: () => socket.readyState === WebSocket.OPEN, async evaluate(expression) {
        const response = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true, userGesture: true })
        if (response.exceptionDetails) throw new Error('sync-bound:synthetic-evaluation-failed')
        return response.result?.value
    } }
}

function createDevice(index) {
    const profile = `agent-ollama-${runId.slice(0, 12)}-${index}`
    const nativeData = resolve(process.env.LOCALAPPDATA, 'RisuNestProfiles-agent', profile, 'data')
    const configRoot = resolve(process.env.APPDATA, 'RisuNestProfiles-agent', profile)
    assert.equal(existsSync(dirname(nativeData)), false, 'Native profile must be fresh')
    assert.equal(existsSync(configRoot), false, 'Configuration profile must be fresh')
    const device = { name: index === 0 ? 'A' : 'B', profile, nativeData, port: cdpPorts[index], registration: registrations[index],
        child: null, exited: true, created: null, page: null, driver: null, token: null, origin: null }
    run.devices.push({ name: device.name, profile, cdpPort: device.port })
    return device
}

// Matching both executable and profile keeps every action on this run's own process.
async function ownedProcess(device, action) {
    const result = await exec('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', ownedProcessScript], {
        windowsHide: true, timeout: 60_000, env: { ...process.env, RISUNEST_UI_PID: String(device.child.pid),
            RISUNEST_UI_EXE: executable, RISUNEST_UI_PROFILE: device.profile, RISUNEST_UI_MODE: 'binary',
            RISUNEST_UI_COMMAND_PATTERN: ownedCommandLinePattern(executable, 'binary', device.profile),
            RISUNEST_UI_ACTION: action, RISUNEST_UI_CREATED: device.created ?? '' },
    })
    return JSON.parse(result.stdout).created
}

async function launch(device) {
    assert.equal(await portOpen(device.port), false, `CDP port ${device.port} is free`)
    const specification = launchSpecification('binary', device.profile, process.env)
    device.exited = false
    device.child = spawn(executable, specification.args, {
        cwd: dirname(executable), windowsHide: true, stdio: ['ignore', 'ignore', 'ignore'],
        env: { ...specification.env, WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${device.port}` },
    })
    device.child.on('exit', code => { device.exited = true; device.exitCode = code })
    device.child.on('error', () => { device.exited = true })
    device.created = await ownedProcess(device, 'identity')
}

async function verifyRoot(device) {
    const roots = await device.page.evaluate("globalThis.__TAURI_INTERNALS__.invoke('app_paths_roots')")
    assert.equal(normalize(roots.data), normalize(device.nativeData), `Device ${device.name} native data root isolation`)
}

// Waits for this device's instrumented document whose startup token differs from `previousToken`. A reload keeps
// the page's CDP session, and with it the Realm blocklist. A failure names the last stage it reached.
async function attach(device, previousToken = null) {
    const deadline = Date.now() + 45_000
    let last = 'no-debugger'
    while (Date.now() < deadline && !device.exited) {
        let candidate
        try {
            const targets = await (await fetch(`http://127.0.0.1:${device.port}/json`, { signal: AbortSignal.timeout(1000) })).json()
            const target = targets.find(value => value.type === 'page' && /^https?:\/\/tauri\.localhost(?:\/|$)/.test(value.url))
            if (!target) { last = `no-app-page-of-${targets.length}`; await delay(100); continue }
            candidate = device.page?.isOpen() ? device.page : await connect(target.webSocketDebuggerUrl)
            await candidate.send('Network.enable')
            await candidate.send('Network.setBlockedURLs', { urls: REALM_BLOCKED_URL_PATTERNS })
            const roots = await candidate.evaluate("globalThis.__TAURI_INTERNALS__.invoke('app_paths_roots')")
            assert.equal(normalize(roots.data), normalize(device.nativeData), `Device ${device.name} native data root isolation`)
            const identity = await candidate.evaluate('globalThis.__risunestOllamaUi && ({build:globalThis.__risunestOllamaUi.build,token:globalThis.__risunestOllamaUi.token})')
            if (!identity || identity.token === previousToken) {
                last = identity ? 'same-document' : 'no-instrumented-document'
                if (candidate !== device.page) candidate.close()
                await delay(100)
                continue
            }
            assert.deepEqual(identity.build, build, 'Embedded real-UI agent build identity')
            assert.equal(await candidate.evaluate('globalThis.__risunestExecutionProfile.identity'), manifest.identity)
            device.page = candidate
            device.token = identity.token
            device.origin = new URL(target.url).origin
            device.driver = new UiDriver(candidate, manifest)
            return device.driver
        } catch (error) {
            if (candidate && candidate !== device.page) candidate.close()
            if (error?.code === 'ERR_ASSERTION') throw error
            last = String(error?.message ?? error).slice(0, 128)
            await delay(100)
        }
    }
    throw new Error(`sync-bound:device-${device.name}-unavailable:${last}:${device.exited ? `exit-${device.exitCode}` : 'running'}`)
}

async function gracefulClose(device) {
    if (!device.child || device.exited) return
    await ownedProcess(device, 'close')
    const deadline = Date.now() + 30_000
    while (!device.exited && Date.now() < deadline) await delay(100)
    if (!device.exited) throw new Error(`sync-bound:device-${device.name}-graceful-close-timeout`)
}

// The receiving device starts with no character, so connecting it replaces nothing.
async function seedEmpty(driver, origin) {
    await driver.invoke('native_startup_status')
    assert.equal((await driver.invoke('pds_open')).revision, 0, 'Only a fresh store can be seeded')
    const fixture = JSON.parse(readFileSync(new URL('../../fixtures/native-generation/ollama-text.json', import.meta.url), 'utf8'))
    const rootValue = { ...fixture.root, ...fixture.preset, botPresetsId: fixture.preset.id, selectedPersona: fixture.root.personas[0].id,
        characterOrder: [], language: 'en', theme: '', didFirstSetup: true, ollamaURL: origin, requestRetrys: 0 }
    delete rootValue.id
    delete rootValue.name
    const { stagingId } = await driver.invoke('pds_replace_begin')
    await driver.invoke('pds_replace_put_root', { stagingId, root: rootValue })
    await driver.invoke('pds_replace_put_presets', { stagingId, presets: [fixture.preset] })
    await driver.invoke('pds_replace_commit', { stagingId, expectedRevision: 0 })
    await driver.invoke('pds_set_device_setting', { key: 'risuNestDefaultPluginsAttempted', value: JSON.stringify(DEFAULT_PLUGIN_NAMES) })
}

// Accepts only RisuNest's own English terms dialog in this synthetic profile, as `UiDriver.startApp` does.
async function startWithoutCharacter(driver) {
    await driver.evaluate('globalThis.__risunestOllamaUi.release()')
    await until(() => driver.evaluate(`!!document.querySelector('.rs-sidebar')`), Boolean, 'product sidebar without a character')
    const ownTerms = `[...document.querySelectorAll('.z-modal')].filter(element =>
        element.getClientRects().length && element.textContent.includes('To use RisuNest, accept')
        && element.textContent.includes('Terms of Use') && element.textContent.includes('Privacy Notice'))`
    const accepted = () => driver.evaluate(`globalThis.__TAURI_INTERNALS__
        .invoke('pds_get_device_setting', { key: 'risunest_tos_v1' }).then(value => value === 'true')`)
    if (!await accepted()) {
        await until(() => driver.evaluate(`(() => {
            const own = ${ownTerms}
            if (own.length !== 1) return false
            const buttons = [...own[0].querySelectorAll('button')].filter(button =>
                button.getClientRects().length && !button.disabled && button.textContent.trim() === 'Accept')
            if (buttons.length !== 1) return false
            buttons[0].click()
            return true
        })()`), Boolean, 'unique own RisuNest Terms acceptance')
    }
    await until(async () => await accepted() && await driver.evaluate(`(${ownTerms}).length === 0`), Boolean, 'persisted own RisuNest Terms acceptance')
}

async function clickLabel(driver, scope, label) {
    await until(() => driver.evaluate(`(() => {
        const items = [...document.querySelectorAll(${q(scope + ' button')})].filter(button => button.getClientRects().length
            && !button.disabled && button.textContent.replace(/\\s+/g, ' ').trim() === ${q(label)})
        if (items.length !== 1) return false
        items[0].scrollIntoView({ block: 'center' })
        items[0].click()
        return true
    })()`), Boolean, `control ${label}`)
}

const syncSection = '[data-risunest-panel="sync"] #risunest-server-sync'
const checkboxDialog = '[role="dialog"][aria-labelledby="checkbox-confirm-title"]'

// The same sidebar route the driver's settings scenario takes, then the RisuNest menu and its Sync tab.
async function openSyncSettings(driver) {
    await driver.openSidebar()
    const settingsGear = '.rs-sidebar button:has(svg.lucide-settings)'
    if (!await driver.evaluate(`[...document.querySelectorAll(${q(settingsGear)})].some(button => button.getClientRects().length)`)) {
        await driver.click('.rs-sidebar button:has(svg.lucide-list)')
    }
    await driver.click(settingsGear)
    await clickLabel(driver, '.rs-setting-cont', languageEnglish.risuNest.menuTitle)
    await driver.click('[data-risunest-tab="sync"]')
    await until(() => driver.evaluate(`!!document.querySelector(${q(syncSection + ' #server-registration')})`), Boolean, 'Sync registration input')
}

async function closeSettings(driver) {
    await driver.click('.rs-setting-cont-2 > button')
    await until(() => driver.evaluate(`!document.querySelector('.rs-setting-cont')`), Boolean, 'settings closed')
}

function syncView(driver) {
    return driver.evaluate(`(() => {
        const visible = element => element.getClientRects().length > 0
        const dialog = [...document.querySelectorAll(${q(checkboxDialog)})].find(visible)
        if (dialog) return { dialog: 'checkbox', title: document.getElementById('checkbox-confirm-title')?.textContent.trim() ?? '' }
        const modal = [...document.querySelectorAll('.z-modal')].find(visible)
        if (modal) return { dialog: 'modal', text: modal.textContent.replace(/\\s+/g, ' ').trim().slice(0, 256) }
        const section = document.querySelector(${q(syncSection)})
        return { dialog: null, tone: section?.querySelector('[aria-live="polite"][data-tone]')?.dataset.tone ?? null,
            busy: !!section?.querySelector('button[aria-busy="true"]'), registration: !!section?.querySelector('#server-registration'),
            alert: section?.querySelector('[role="alert"]')?.textContent.trim().slice(0, 256) ?? null }
    })()`)
}

// Fills the device's code into the registration input in the page (it never reaches a log), reads it, connects and
// answers the binding confirmations a person would: connect without downloading, replace only where allowed.
async function bind(device, { replace }) {
    await verifyRoot(device)
    const { driver } = device
    await openSyncSettings(driver)
    const filled = await driver.evaluate(`(() => {
        const area = document.querySelector(${q(syncSection + ' #server-registration')})
        if (!area || area.disabled) return false
        Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(area, ${q(readFileSync(device.registration, 'utf8').trim())})
        area.dispatchEvent(new Event('input', { bubbles: true }))
        return true
    })()`)
    assert.equal(filled, true, 'Registration input accepted the code')
    await clickLabel(driver, syncSection, serverCopy.readRegistration)
    await until(() => syncView(driver), view => view.dialog === null && !view.registration, 'registration review')
    await clickLabel(driver, syncSection, serverCopy.connect)
    const answered = []
    const view = await until(async () => {
        const current = await syncView(driver)
        if (current.dialog === 'checkbox') {
            if (current.title === languageEnglish.lwwSync.previousFilesTitle) {
                await clickLabel(driver, checkboxDialog, serverCopy.connect)
            } else if (current.title === languageEnglish.lwwSync.replaceTitle && replace) {
                await driver.click(`${checkboxDialog} input[type="checkbox"]`)
                await clickLabel(driver, checkboxDialog, languageEnglish.lwwSync.replaceAction)
            } else throw new Error(`sync-bound:unexpected-binding-dialog:${current.title}`)
            answered.push(current.title)
            await until(() => syncView(driver), next => next.dialog !== 'checkbox' || next.title !== current.title, 'binding dialog closed')
            return false
        }
        if (current.dialog === 'modal') throw new Error(`sync-bound:unexpected-dialog:${current.text}`)
        return current.tone === 'connected' && !current.busy && !current.alert ? current : false
    }, Boolean, `device ${device.name} connected`, 180_000)
    return { answered, tone: view.tone }
}

// What the main screen offers: the composer, an enabled Send, Stop, the settings, the character list and any dialog.
function chatView(driver) {
    return driver.evaluate(`(() => {
        const visible = element => element.getClientRects().length > 0
        const modal = [...document.querySelectorAll('.z-modal')].find(visible)
        return { composer: !!document.querySelector('textarea.text-input-area'),
            send: !!document.querySelector('.button-icon-send:not(:disabled)'),
            stop: !!document.querySelector('button[aria-labelledby="cancel"]'),
            settings: !!document.querySelector('.rs-setting-cont'),
            sidebar: [...document.querySelectorAll('.rs-sidebar')].some(visible),
            characters: new Set([...document.querySelectorAll('[data-char-id]')].map(element => element.dataset.charId)).size,
            loading: document.body.textContent.includes(${q(languageEnglish.loadingChatData)}),
            modal: modal ? modal.textContent.replace(/\\s+/g, ' ').trim().slice(0, 256) : null }
    })()`)
}

// Once settings close, A is expected to show the chat it had open. Otherwise the screen is recorded, and when no chat
// is open at all, the character is opened again from the list, as a person would, and the report says so.
async function chatAfterBinding(device, characterId) {
    const label = 'chat shown after binding'
    const shown = await until(() => chatView(device.driver), view => view.composer && view.send && !view.stop, label)
        .catch(error => { if (error?.message === `ollama-ui:timeout:${label}`) return null; throw error })
    if (shown) return { reopened: false }
    const view = await chatView(device.driver)
    run.chatAfterBinding = { reopened: false, view }
    report()
    if (view.composer || view.stop || view.settings || view.modal) throw new Error(`sync-bound:chat-not-ready-after-binding:${q(view)}`)
    await device.driver.openSidebar()
    await device.driver.click(`[data-char-id=${q(characterId)}]`)
    await device.driver.idle()
    return { reopened: true, view }
}

async function stored(device, reply) {
    const rows = await device.driver.messages().catch(() => [])
    return rows.filter(value => value.data === reply)
}

// Device B is expected to pull the reply on its own; when it has not within the bound, its Sync now button asks once.
async function received(device, reply) {
    await verifyRoot(device)
    try {
        await until(async () => (await stored(device, reply)).length === 1, Boolean, `device ${device.name} automatic receive`, 60_000)
        return 'automatic'
    } catch (error) {
        if (error?.message !== `ollama-ui:timeout:device ${device.name} automatic receive`) throw error
    }
    await clickLabel(device.driver, '[data-risunest-panel="sync"]', serverCopy.syncNow)
    await until(async () => (await stored(device, reply)).length === 1, Boolean, `device ${device.name} receive after Sync now`, 120_000)
    return 'sync-now'
}

async function sendOnA(a, b, fixture, entry) {
    await verifyRoot(a)
    const requestsBefore = fixture.requestCount
    fixture.setReply({ content: entry.reply })
    if (entry.reload) fixture.hold()
    await a.driver.begin()
    await a.driver.send(false, entry.input)
    const ticket = await a.driver.ticket()
    await fixture.waitForRequests(requestsBefore + 1, 45_000)
    let runningAfterReload = null
    if (entry.reload) {
        await a.page.send('Page.reload', {})
        await attach(a, a.token)
        await verifyRoot(a)
        await a.driver.begin()
        await a.driver.startApp({ termsPreviouslyAccepted: true, waitForIdle: false })
        runningAfterReload = (await a.driver.status(ticket)).phase
        assert.equal(runningAfterReload, 'running', `${entry.name}: the run outlives the reload`)
        fixture.release()
    }
    const status = await a.driver.settled(ticket)
    assert.equal(status.phase, 'completed', `${entry.name}: native run completed`)
    const rows = await until(() => stored(a, entry.reply), value => value.length === 1, `${entry.name}: reply stored on A`)
    await a.driver.shown(rows[0].chatId, entry.reply)
    assert.equal(fixture.requestCount, requestsBefore + 1, `${entry.name}: one provider request`)
    await a.driver.profile(true)
    await a.driver.evaluate('globalThis.__risunestOllamaUi.witness.end()')
    const pulledBy = await received(b, entry.reply)
    return { name: entry.name, reload: entry.reload, ticket, phase: status.phase, runningAfterReload, requests: 1, pulledBy }
}

// Keys and stamps of the library's unit tables; values stay in the profile.
function unitListing(device) {
    const file = join(realpathSync(device.nativeData), 'persistent', 'persistent.sqlite')
    assert.equal(normalize(realpathSync(file)), normalize(file), 'Library database inside the verified synthetic profile')
    const database = new DatabaseSync(file, { readOnly: true })
    try {
        const rows = table => database.prepare(`SELECT key, stamp FROM ${table} ORDER BY key`).all()
            .map(row => ({ key: row.key, stamp: JSON.parse(row.stamp) }))
        return { units: rows('lww_units'), outbox: rows('lww_outbox') }
    } finally {
        database.close()
    }
}

function compareListings(a, b) {
    const stamps = listing => new Map(listing.units.map(row => [row.key, q(row.stamp)]))
    const [left, right] = [stamps(a), stamps(b)]
    const shared = [...left.keys()].filter(key => right.has(key))
    return {
        unitsA: left.size, unitsB: right.size, sameStamp: shared.filter(key => left.get(key) === right.get(key)).length,
        differentStamp: shared.filter(key => left.get(key) !== right.get(key)),
        onlyA: [...left.keys()].filter(key => !right.has(key)), onlyB: [...right.keys()].filter(key => !left.has(key)),
        outboxA: a.outbox.map(row => row.key), outboxB: b.outbox.map(row => row.key),
        messagesStampEqual: left.has(messagesKey) && left.get(messagesKey) === right.get(messagesKey),
    }
}

const devices = [createDevice(0), createDevice(1)]
const [a, b] = devices
let fixture
try {
    assert.equal(await portOpen(endpoint.port), true, 'The Sync server is listening')
    for (const device of devices) {
        await launch(device)
        await attach(device)
        step(`device-${device.name}-attached`)
    }
    assert.equal(a.origin, b.origin, 'Both devices load the same app origin')
    fixture = await startOllamaFixture({ corsOrigin: a.origin })
    await verifyRoot(a)
    await a.driver.seed(fixture.origin)
    await a.driver.startApp()
    const characters = await a.driver.evaluate(`[...new Set([...document.querySelectorAll('[data-char-id]')].map(element => element.dataset.charId))]`)
    assert.equal(characters.length, 1, 'Device A lists its one synthetic character')
    step('device-A-started')
    await verifyRoot(b)
    await seedEmpty(b.driver, fixture.origin)
    await startWithoutCharacter(b.driver)
    step('device-B-started')
    if (diagnostic === 'startup-only') {
        for (const device of devices) {
            await verifyRoot(device)
            await openSyncSettings(device.driver)
            step(`device-${device.name}-sync-settings`)
        }
        run.startupReady = true
    } else {
        run.binding = { A: await bind(a, { replace: false }) }
        step('device-A-connected')
        run.binding.B = await bind(b, { replace: true })
        step('device-B-connected')
        await verifyRoot(a)
        await closeSettings(a.driver)
        run.chatAfterBinding = await chatAfterBinding(a, characters[0])
        step(run.chatAfterBinding.reopened ? 'device-A-chat-reopened' : 'device-A-chat-shown')
        for (const entry of sends) {
            run.phases.push(await sendOnA(a, b, fixture, entry))
            step(`${entry.name}-received-on-B`)
        }
        for (const device of devices) await gracefulClose(device)
        const listings = devices.map(unitListing)
        writeFileSync(join(output, 'units-a.json'), JSON.stringify(listings[0], null, 2))
        writeFileSync(join(output, 'units-b.json'), JSON.stringify(listings[1], null, 2))
        run.listings = compareListings(...listings)
        assert.ok(run.listings.messagesStampEqual, 'Device B stores the messages unit with the stamp device A wrote')
        assert.ok(!run.listings.outboxA.includes(messagesKey), 'Device A published the messages unit')
    }
    run.success = true
    report()
    console.log(`Sync-bound ${diagnostic ?? 'witness'}: passed`)
} catch (error) {
    run.success = false
    run.failure = { error: error instanceof Error ? error.message.slice(0, 512) : 'unknown', steps: run.steps.length }
    report()
    throw error
} finally {
    for (const device of devices) {
        try { await gracefulClose(device) } catch (error) { run.cleanupFailure = String(error).slice(0, 512) }
        device.page?.close()
    }
    fixture?.release()
    await fixture?.close()
    report()
    console.log(`Sync-bound evidence: ${join(output, 'report.json')}`)
}
