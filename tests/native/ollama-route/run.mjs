import assert from 'node:assert/strict'
import { spawn, execFile } from 'node:child_process'
import { createHash, randomUUID } from 'node:crypto'
import { copyFileSync, existsSync, mkdirSync, readFileSync, realpathSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:net'
import { dirname, join, resolve } from 'node:path'
import { promisify } from 'node:util'
import { setTimeout as delay } from 'node:timers/promises'
import { REALM_BLOCKED_URL_PATTERNS } from '../../../scripts/realmBlocklist.mjs'
import { startOllamaFixture } from '../ollamaFixture.mjs'
import { startOpenAiFixture } from '../openaiFixture.mjs'
import { startAnthropicFixture } from '../anthropicFixture.mjs'
import { UiDriver, runScenario, startScenario, scenarios, uncovered,
    historyComparisonProfile, openHistoryComparison, runHistoryComparison, seedHistoryComparison, isOpenAiScenario, isOpenAiStreamScenario, isClaudeCounterScenario, isAnthropicScenario, isAnthropicStreamScenario, isCompatibleContinueScenario,
    isEmbeddingMemoryScenario, memoryControlFor, miniLmUnavailableScenario, poScenario, chatExportScenarios,
    singleChatExportScenario, singleChatTxtScenario, chatImportScenarios, singleChatImportScenario } from './driver.mjs'
import { measureHistorySend, startRendererHeapObservation } from './historyMeasurement.mjs'
import { coldModuleScenario, launchSpecification, ownedCommandLinePattern, ownedProcessScript, readOwnedStreamCheckpoint, stageColdModuleLaunch } from './launch.mjs'
import { nativeEntryScenarios, nativeGateCases, createNativeControlState, cleanupNativeControls } from './nativeControls.mjs'

const exec = promisify(execFile)
const q = JSON.stringify
const root = resolve(import.meta.dirname, '../../..')
const argument = name => process.argv.find(value => value.startsWith(`--${name}=`))?.slice(name.length + 3)
const required = name => {
    const value = argument(name)
    if (!value) throw new Error(`ollama-ui:missing---${name}`)
    return value
}
const sha256 = file => createHash('sha256').update(readFileSync(file)).digest('hex')
const normalize = path => resolve(path).toLowerCase()
const MINI_LM_ASSET_PREFIXES = ['https://sv.risuai.xyz/transformers/Xenova/all-MiniLM-L6-v2/',
    'https://huggingface.co/Xenova/all-MiniLM-L6-v2/']
if (process.platform !== 'win32') throw new Error('ollama-ui:Windows-only')
assert.ok(process.env.LOCALAPPDATA && process.env.APPDATA)
const inputBinary = resolve(required('binary'))
const launchMode = argument('launch-mode') ?? 'binary'
assert.ok(['binary', 'test-executable'].includes(launchMode), 'Known native UI launch mode')
assert.equal(sha256(inputBinary), required('binary-sha256'), 'Qualified executable hash')
const build = JSON.parse(readFileSync(required('build-manifest'), 'utf8'))
const manifest = JSON.parse(readFileSync(required('execution-manifest'), 'utf8'))
assert.equal(build.schema, 'risunest.ollama-ui/v1')
assert.equal(build.mode, 'agent')
assert.equal(build.entry, 'src/main.ts')
const diagnostic = argument('diagnostic')
assert.ok(diagnostic === undefined || diagnostic === 'startup-only', 'Known diagnostic mode')
const diagnosticOnly = diagnostic === 'startup-only'
const measurementPairs = argument('history-measurement')
const measuring = measurementPairs !== undefined
const historyOption = argument('history-option')
assert.ok(historyOption === undefined || measuring && historyOption === 'on', 'Use --history-option=on with the paired history measurement')
const historyLimit = historyOption === 'on'
const productRevision = argument('history-product-revision')
const productSource = measuring ? resolve(required('history-product-source')) : root
let harnessBaseRevision
if (measuring) {
    assert.match(measurementPairs, /^[1-3]$/, 'One to three pairs of fresh Windows runs')
    assert.match(productRevision ?? '', /^[0-9a-f]{40}$/, 'Measured executable source revision')
    assert.ok(launchMode === 'binary' && !diagnosticOnly && argument('scenarios') === undefined,
        'History measurement uses the qualified agent executable and its own scenarios')
    const revisionAt = async cwd => (await exec('git', ['rev-parse', 'HEAD'], { cwd, windowsHide: true })).stdout.trim()
    const [verifiedRevision, harnessRevision] = await Promise.all([revisionAt(productSource), revisionAt(root)])
    assert.equal(verifiedRevision, productRevision, 'Measured product source checkout')
    harnessBaseRevision = harnessRevision
}
for (const [file, hash] of Object.entries({ ...build.sourceHashes, ...manifest.sources, ...manifest.instrumentation })) {
    assert.equal(sha256(resolve(productSource, file)), hash, `Build source mismatch: ${file}`)
}
const selected = measuring
    ? Array.from({ length: Number(measurementPairs) }, (_, index) => [`H8-JS-${index + 1}`, `H8-NATIVE-${index + 1}`]).flat()
    : (argument('scenarios') ?? 'SUCC,JS,UNSUPPORTED').split(',')
if (launchMode === 'test-executable') assert.ok(selected.every(name => nativeEntryScenarios.includes(name)), 'Explicit native entry scenario allowlist')
else assert.ok(selected.every(name => !Object.hasOwn(nativeGateCases, name)), 'Native gates require test-executable mode')
if (diagnosticOnly) assert.deepEqual(selected, ['SUCC'], 'Startup diagnostic performs only SUCC setup')
assert.ok(selected.length > 0 && new Set(selected).size === selected.length && selected.every(name => measuring || scenarios.includes(name)))
if (selected.includes('PLUGIN-NATIVE')) {
    assert.ok(selected.includes('PLUGIN-JS') && selected.indexOf('PLUGIN-JS') < selected.indexOf('PLUGIN-NATIVE'),
        'Run PLUGIN-JS before PLUGIN-NATIVE to capture the real TypeScript oracle')
}
const memoryPairs = selected.filter(name => memoryControlFor(name)).map(name => [name, memoryControlFor(name)])
for (const [native, oracle] of [['OPENAI-NATIVE', 'OPENAI-JS'], ['OPENAI-CLAUDE', 'OPENAI-CLAUDE-JS'],
    ['OPENAI-STREAM', 'OPENAI-STREAM-JS'], ['OPENAI-STREAM-STOP', 'OPENAI-STREAM-JS'],
    ['ANTHROPIC-STREAM', 'ANTHROPIC-STREAM-JS'], ['ANTHROPIC-STREAM-STOP', 'ANTHROPIC-STREAM-JS'],
    ['ANTHROPIC-NATIVE', 'ANTHROPIC-JS'], ['REROLL-NATIVE', 'REROLL-JS'], ['CONTINUE-NATIVE', 'CONTINUE-JS'],
    ['CONTINUE-WINDOW-NATIVE', 'CONTINUE-WINDOW-JS'], ['CONTINUE-STREAM-NATIVE', 'CONTINUE-STREAM-JS'],
    ['CONTINUE-CUSTOM-NATIVE', 'CONTINUE-CUSTOM-JS'],
    ['CONTINUE-CUSTOM-STOP', 'CONTINUE-CUSTOM-JS'], ['AUTO-CONTINUE-NATIVE', 'AUTO-CONTINUE-JS'],
    ['AUTO-CONTINUE-STOP', 'AUTO-CONTINUE-JS'], ...memoryPairs]) {
    if (selected.includes(native)) {
        assert.ok(selected.includes(oracle) && selected.indexOf(oracle) < selected.indexOf(native),
            `Run ${oracle} before ${native} to capture the real TypeScript wire and reply`)
    }
}
if (selected.includes('NATIVE-HISTORY')) {
    assert.ok(selected.includes('JS-HISTORY') && selected.indexOf('JS-HISTORY') < selected.indexOf('NATIVE-HISTORY'),
        'Run JS-HISTORY before NATIVE-HISTORY to capture the real TypeScript request')
}
const filePicker = [poScenario, ...chatExportScenarios, ...chatImportScenarios].some(name => selected.includes(name))
    ? realpathSync(required('file-picker')) : null
if (filePicker) assert.equal(launchMode, 'binary', 'Native file dialogs use the stock agent executable')
const runId = randomUUID().replaceAll('-', '')
const output = resolve(root, '.tmp/test-results/ollama-route', runId)
mkdirSync(join(output, 'binary'), { recursive: true })
const executable = join(output, 'binary', filePicker ? 'RisuNest.exe' : `RisuNest-${sha256(inputBinary).slice(0, 16)}.exe`)
copyFileSync(inputBinary, executable)
const results = []
const run = { schema: 'risunest.ollama-ui-report/v1', runId, binaryHash: sha256(executable),
    build, executionManifest: manifest, launchMode, selected, results, diagnosticOnly, acceptedControls: [], startupDiagnostics: [], fullV1: false,
    uncovered: [...uncovered, ...scenarios.filter(name => !selected.includes(name)).map(name => `Not selected: ${name}`)],
    platform: 'windows', otherPlatforms: 'intentionally not executed' }
if (measuring) run.historyMeasurement = {
    productRevision, harnessBaseRevision, profile: { ...historyComparisonProfile, historyLimit },
    note: 'Sampled peaks may miss allocations between samples. Null denotes no attributable sample.',
    harnessSourceHashes: Object.fromEntries([
        'tests/native/ollama-route/run.mjs', 'tests/native/ollama-route/driver.mjs',
        'tests/native/ollama-route/historyMeasurement.mjs', 'tests/native/ollama-route/commandWitness.mjs',
        'tests/native/ollamaFixture.mjs', 'benchmarks/phase3/tauri-cdp.mjs',
    ].map(file => [file, sha256(join(root, file))])),
}
const providerFixtureKeys = new Set()
let activeDriver
const redactFixtureKeys = value => {
    if (typeof value !== 'string') return value
    const key = activeDriver?.openAi?.key ?? activeDriver?.anthropic?.key
    if (key) providerFixtureKeys.add(key)
    for (const known of providerFixtureKeys) value = value.replaceAll(known, '[redacted]')
    return value
}
const report = () => writeFileSync(join(output, 'report.json'), JSON.stringify(run, (_, value) => redactFixtureKeys(value), 2))

async function freePort() {
    const server = createServer()
    await new Promise((accept, reject) => { server.once('error', reject); server.listen(0, '127.0.0.1', accept) })
    const port = server.address().port
    await new Promise((accept, reject) => server.close(error => error ? reject(error) : accept()))
    return port
}

async function connect(url, modelAssets) {
    const socket = new WebSocket(url)
    await new Promise((accept, reject) => {
        const timer = setTimeout(() => { socket.close(); reject(new Error('ollama-ui:CDP-open-timeout')) }, 5_000)
        socket.addEventListener('open', () => { clearTimeout(timer); accept() }, { once: true })
        socket.addEventListener('error', () => { clearTimeout(timer); reject(new Error('ollama-ui:CDP-open-error')) }, { once: true })
    })
    let sequence = 0
    const pending = new Map()
    let runtimeExceptionObserver
    const modelRequests = new Set()
    socket.addEventListener('message', event => {
        const message = JSON.parse(String(event.data))
        if (message.method === 'Runtime.exceptionThrown' && runtimeExceptionObserver) {
            const details = message.params?.exceptionDetails ?? {}
            const bounded = value => String(value ?? '').slice(0, 512)
            runtimeExceptionObserver({ text: bounded(details.text), className: bounded(details.exception?.className),
                description: bounded(details.exception?.description?.split('\n')[0]), lineNumber: details.lineNumber,
                columnNumber: details.columnNumber,
                frames: (details.stackTrace?.callFrames ?? []).slice(0, 8).map(frame => ({
                    functionName: bounded(frame.functionName), url: bounded(String(frame.url ?? '').split(/[?#]/)[0]),
                    lineNumber: frame.lineNumber, columnNumber: frame.columnNumber,
                })) })
        }
        if (modelAssets) {
            const params = message.params
            if (message.method === 'Network.requestWillBeSent' && MINI_LM_ASSET_PREFIXES.some(prefix => params.request.url.startsWith(prefix))) {
                modelRequests.add(params.requestId)
            } else if (message.method === 'Network.loadingFailed' && modelRequests.delete(params.requestId)) {
                if (params.blockedReason === 'inspector' || params.errorText === 'net::ERR_BLOCKED_BY_CLIENT') modelAssets.blocked += 1
                else modelAssets.otherFailures += 1
            } else if (message.method === 'Network.responseReceived' && modelRequests.delete(params.requestId)) modelAssets.responses += 1
        }
        const item = pending.get(message.id)
        if (!item) return
        pending.delete(message.id)
        clearTimeout(item.timer)
        message.error ? item.reject(new Error(`ollama-ui:CDP-${item.method}`)) : item.accept(message.result)
    })
    socket.addEventListener('close', () => {
        for (const item of pending.values()) {
            clearTimeout(item.timer)
            item.reject(new Error('ollama-ui:CDP-closed'))
        }
        pending.clear()
    })
    const send = (method, params = {}, timeoutMs = 30_000) => new Promise((accept, reject) => {
        const id = ++sequence
        const timer = setTimeout(() => { pending.delete(id); reject(new Error(`ollama-ui:CDP-timeout-${method}`)) }, timeoutMs)
        pending.set(id, { accept, reject, timer, method })
        socket.send(q({ id, method, params }))
    })
    return { send, close: () => socket.close(), isOpen: () => socket.readyState === WebSocket.OPEN, async observeRuntimeExceptions(observer) {
        runtimeExceptionObserver = observer
        await send('Runtime.enable')
    }, async evaluate(expression) {
        const response = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true, userGesture: true })
        if (response.exceptionDetails) throw new Error('ollama-ui:synthetic-evaluation-failed')
        return response.result?.value
    } }
}

// Matching both executable and profile prevents cleanup from touching another app.
async function ownedProcess(child, profile, action, creationIdentity) {
    const result = await exec('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', ownedProcessScript], {
        windowsHide: true, timeout: 10_000, env: { ...process.env, RISUNEST_UI_PID: String(child.pid),
            RISUNEST_UI_EXE: executable, RISUNEST_UI_PROFILE: profile,
            RISUNEST_UI_MODE: launchMode, RISUNEST_UI_COMMAND_PATTERN: ownedCommandLinePattern(executable, launchMode, profile),
            RISUNEST_UI_ACTION: action, RISUNEST_UI_CREATED: creationIdentity ?? '' },
    })
    return JSON.parse(result.stdout).created
}

async function gracefulClose(child, profile, exited, creationIdentity) {
    if (exited()) return
    await ownedProcess(child, profile, 'close', creationIdentity)
    const deadline = Date.now() + 30_000
    while (!exited() && Date.now() < deadline) await delay(100)
    if (!exited()) throw new Error('ollama-ui:owned-process-graceful-close-timeout')
}

for (const name of selected) {
    const profile = `agent-ollama-${runId.slice(0, 12)}-${selected.indexOf(name)}`
    assert.ok(/^[a-z0-9-]{1,32}$/.test(profile), 'Native profile name contract')
    const nativeData = resolve(process.env.LOCALAPPDATA, 'RisuNestProfiles-agent', profile, 'data')
    const configRoot = resolve(process.env.APPDATA, 'RisuNestProfiles-agent', profile)
    assert.equal(existsSync(dirname(nativeData)), false, 'Native profile must be fresh')
    assert.equal(existsSync(configRoot), false, 'Configuration profile must be fresh')
    const port = await freePort()
    const caseOutput = join(output, name)
    mkdirSync(caseOutput)
    if (name === coldModuleScenario) assert.equal(launchMode, 'binary', 'Only the stock app accepts the cold module argv file')
    const coldModuleArgs = name === coldModuleScenario ? stageColdModuleLaunch(caseOutput) : null
    let child
    let exited = true
    let launchError = null
    let creationIdentity
    let page
    let browser
    let stopHeapObservation
    let rendererHeap
    let fixture
    activeDriver = undefined
    let verified = false
    const nativeControl = launchMode === 'test-executable' ? createNativeControlState() : null
    const modelAssets = name === miniLmUnavailableScenario ? { blocked: 0, otherFailures: 0, responses: 0 } : null
    const startup = { scenario: name, milestones: [], runtimeExceptions: [], droppedExceptions: 0 }
    run.startupDiagnostics.push(startup)
    const recordStartup = event => {
        if (startup.milestones.length < 40) startup.milestones.push({ event: event.event, at: new Date().toISOString(),
            ...(event.error ? { error: event.error } : {}) })
        if (event.dom) startup.timeoutDom = event.dom
        report()
    }
    async function launch() {
        assert.equal(exited, true)
        exited = false
        launchError = null
        verified = false
        const specification = launchSpecification(launchMode, profile, process.env)
        const args = coldModuleArgs ? [...specification.args, ...coldModuleArgs()] : specification.args
        child = spawn(executable, args, {
            cwd: dirname(executable), windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'],
            env: { ...specification.env, WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${port}` },
        })
        child.on('exit', () => { exited = true })
        child.on('error', error => { launchError = error; exited = true })
        child.stdout.on('data', bytes => { if (verified) writeFileSync(join(caseOutput, 'stdout.log'), bytes, { flag: 'a' }) })
        child.stderr.on('data', bytes => { if (verified) writeFileSync(join(caseOutput, 'stderr.log'), bytes, { flag: 'a' }) })
        creationIdentity = await ownedProcess(child, profile, 'identity')
    }
    async function attach(previousToken) {
        const deadline = Date.now() + 45_000
        while (Date.now() < deadline && !exited) {
            let candidate
            try {
                const response = await fetch(`http://127.0.0.1:${port}/json`, { signal: AbortSignal.timeout(1000) })
                const targets = await response.json()
                const target = targets.find(value => value.type === 'page' && /^https?:\/\/tauri\.localhost(?:\/|$)/.test(value.url))
                if (!target) { await delay(100); continue }
                candidate = await connect(target.webSocketDebuggerUrl, modelAssets)
                await candidate.send('Network.enable')
                const urls = modelAssets ? [...REALM_BLOCKED_URL_PATTERNS, ...MINI_LM_ASSET_PREFIXES.map(prefix => prefix + '*')]
                    : REALM_BLOCKED_URL_PATTERNS
                await candidate.send('Network.setBlockedURLs', { urls })
                const roots = await candidate.evaluate("globalThis.__TAURI_INTERNALS__.invoke('app_paths_roots')")
                assert.equal(normalize(roots.data), normalize(nativeData), 'Native data root isolation')
                const identity = await candidate.evaluate('globalThis.__risunestOllamaUi && ({build:globalThis.__risunestOllamaUi.build,token:globalThis.__risunestOllamaUi.token})')
                if (!identity || identity.token === previousToken) { candidate.close(); await delay(100); continue }
                assert.deepEqual(identity.build, build, 'Embedded real-UI agent build identity')
                assert.equal(await candidate.evaluate('globalThis.__risunestExecutionProfile.identity'), manifest.identity)
                page?.close()
                page = candidate
                verified = true
                recordStartup({ event: 'native-root-realm-build-identities-verified' })
                await page.observeRuntimeExceptions(exception => {
                    if (startup.runtimeExceptions.length < 20) startup.runtimeExceptions.push(exception)
                    else startup.droppedExceptions += 1
                    report()
                })
                recordStartup({ event: 'runtime-exceptions-subscribed' })
                return { driver: new UiDriver(page, manifest, recordStartup), token: identity.token, origin: new URL(target.url).origin }
            } catch (error) {
                candidate?.close()
                if (error?.code === 'ERR_ASSERTION') throw error
                await delay(100)
            }
        }
        throw launchError ?? new Error('ollama-ui:owned-app-unavailable')
    }
    async function restart(previousToken) {
        await gracefulClose(child, profile, () => exited, creationIdentity)
        page?.close()
        await launch()
        return (await attach(typeof previousToken === 'string' ? previousToken : undefined)).driver
    }
    async function crashProcess(previousToken) {
        await ownedProcess(child, profile, 'crash', creationIdentity)
        const deadline = Date.now() + 10_000
        while (!exited && Date.now() < deadline) await delay(50)
        assert.equal(exited, true, 'Injected crash ends only the owned process')
        page?.close()
        await launch()
        return (await attach(previousToken)).driver
    }
    function checkpoint(ticket) {
        assert.ok(['STREAM-KILL', 'OPENAI-STREAM-STOP', 'ANTHROPIC-STREAM-STOP'].includes(name) && verified && page?.isOpen() && !exited,
            'Only the attached synthetic process can supply checkpoint evidence')
        const agentProfiles = realpathSync(dirname(dirname(nativeData)))
        assert.equal(normalize(realpathSync(nativeData)), normalize(join(agentProfiles, profile, 'data')),
            'Checkpoint lives under the exact owned agent profile')
        return readOwnedStreamCheckpoint(nativeData, ticket)
    }
    async function crash(driver) {
        const token = await driver.evaluate('globalThis.__risunestOllamaUi.token')
        const loss = page.send('Page.crash', {}, 3_000).catch(() => {})
        const recovered = await attach(token)
        await loss
        return recovered.driver
    }
    try {
        await launch()
        const attached = await attach()
        activeDriver = attached.driver
        let requestAt = null
        fixture = isAnthropicScenario(name) ? await startAnthropicFixture({ corsOrigin: attached.origin })
            : isOpenAiScenario(name) || isCompatibleContinueScenario(name) ? await startOpenAiFixture({ corsOrigin: attached.origin })
            : await startOllamaFixture({ corsOrigin: attached.origin, embeddings: isEmbeddingMemoryScenario(name),
                onChatRequest: measuring ? at => { requestAt ??= at } : undefined })
        if (measuring) {
            const native = name.startsWith('H8-NATIVE')
            const historyOracle = native && historyLimit
                ? results.find(result => result.name === name.replace('H8-NATIVE-', 'H8-JS-')) : undefined
            if (native && historyLimit) assert.ok(historyOracle, 'TypeScript measurement for this pair')
            const seededHistoryBytes = await seedHistoryComparison(attached.driver, native, fixture.origin, historyLimit)
            await attached.driver.startApp()
            const driver = await restart(attached.token)
            const openingReads = await openHistoryComparison(driver)
            try {
                const version = await fetch(`http://127.0.0.1:${port}/json/version`, { signal: AbortSignal.timeout(1000) })
                    .then(response => response.json())
                browser = await connect(version.webSocketDebuggerUrl)
            } catch { /* Page and owned app observations remain available. */ }
            results.push({ seededHistoryBytes, openingReads, ...await runHistoryComparison({
                name, driver, fixture, manifest, native, historyLimit, historyOracle,
                measure: reply => measureHistorySend({ page, browser, appPid: child.pid, reply, firstRequestAt: () => requestAt }),
            }) })
            run.acceptedControls.push(name)
            report()
            console.log(`Real UI ${name}: passed`)
            continue
        }
        await startScenario(attached.driver, name, fixture.origin)
        if (diagnosticOnly) {
            run.startupReady = true
            recordStartup({ event: 'startup-only-stopped-before-send' })
            console.log('Real UI startup diagnostic: ready, no control accepted')
        } else {
            const pickOwnedFile = async path => {
                assert.ok(filePicker && verified && child && !exited, 'File dialog belongs to the verified agent process')
                assert.equal(dirname(path), caseOutput, 'File picker only selects a case-owned path')
                await ownedProcess(child, profile, 'identity', creationIdentity)
                await exec('powershell.exe', ['-NoProfile', '-NonInteractive', '-File', filePicker,
                    '-Exe', executable, '-ProcessId', String(child.pid), '-Created', creationIdentity,
                    '-Path', path, '-TimeoutSec', '15'], { windowsHide: true, timeout: 25_000 })
            }
            const exportFilename = name === singleChatTxtScenario ? 'single-chat.txt'
                : name === singleChatExportScenario ? 'single-chat.json' : 'all-chats.json'
            const exported = join(caseOutput, exportFilename)
            const exportFile = chatExportScenarios.includes(name) ? {
                async save() {
                    assert.equal(existsSync(exported), false, 'Chat export output path is fresh')
                    await pickOwnedFile(exported)
                },
                read: () => readFileSync(exported),
            } : undefined
            const importFilename = name === singleChatImportScenario ? 'synthetic-single-chat.json' : 'synthetic-all-chats.json'
            const importFile = chatImportScenarios.includes(name) ? {
                filename: importFilename,
                async select(bytes) {
                    const input = join(caseOutput, importFilename)
                    writeFileSync(input, bytes, { flag: 'wx' })
                    await pickOwnedFile(input)
                },
            } : undefined
            const translated = join(caseOutput, 'translated.po')
            const poFile = name === poScenario ? {
                async select(source) {
                    const input = join(caseOutput, 'synthetic.po')
                    assert.equal(existsSync(translated), false, 'PO output path is fresh')
                    writeFileSync(input, source, { flag: 'wx' })
                    await pickOwnedFile(input)
                    await pickOwnedFile(translated)
                },
                read: () => existsSync(translated) ? readFileSync(translated, 'utf8') : null,
            } : undefined
            const pluginOracle = results.find(result => result.name === 'PLUGIN-JS')?.observation
            const openAiControl = isOpenAiStreamScenario(name) ? 'OPENAI-STREAM-JS'
                : isClaudeCounterScenario(name) ? 'OPENAI-CLAUDE-JS' : 'OPENAI-JS'
            const openAiOracle = results.find(result => result.name === openAiControl)?.observation
            const anthropicControl = isAnthropicStreamScenario(name) ? 'ANTHROPIC-STREAM-JS' : 'ANTHROPIC-JS'
            const anthropicOracle = results.find(result => result.name === anthropicControl)?.observation
            const memoryOracle = results.find(result => result.name === memoryControlFor(name))?.observation
            const historyOracle = name === 'NATIVE-HISTORY' ? results.find(result => result.name === 'JS-HISTORY') : undefined
            const rerollOracle = name === 'REROLL-NATIVE' ? results.find(result => result.name === 'REROLL-JS') : undefined
            const continueControl = name === 'CONTINUE-CUSTOM-STOP' ? 'CONTINUE-CUSTOM-JS'
                : name.startsWith('CONTINUE-') && name.endsWith('-NATIVE') ? name.replace(/-NATIVE$/, '-JS') : undefined
            const continueOracle = results.find(result => result.name === continueControl)
            const autoContinueOracle = name.startsWith('AUTO-CONTINUE-') && name !== 'AUTO-CONTINUE-JS'
                ? results.find(result => result.name === 'AUTO-CONTINUE-JS') : undefined
            const observeHeap = ['SUCC', 'PLUG-REPL'].every(scenario => selected.includes(scenario))
                && ['SUCC', 'PLUG-REPL'].includes(name)
            const heap = observeHeap ? {
                async start() { stopHeapObservation = await startRendererHeapObservation(page) },
                async stop() {
                    rendererHeap = await stopHeapObservation()
                    stopHeapObservation = undefined
                },
            } : undefined
            const observation = await runScenario({ name, driver: attached.driver, fixture, manifest, restart, crash, crashProcess,
                nativeControl, pluginOracle, heap, openAiOracle, anthropicOracle, historyOracle, memoryOracle, rerollOracle,
                continueOracle, autoContinueOracle, checkpoint, poFile, exportFile, importFile })
            if (modelAssets) {
                assert.ok(modelAssets.blocked > 0, 'The real MiniLM loader attempted a model asset blocked by CDP')
                assert.equal(modelAssets.responses, 0, 'No MiniLM asset was fetched')
            }
            results.push({ ...observation, ...(observeHeap ? { rendererHeap } : {}), ...(modelAssets ? { modelAssets } : {}) })
            run.acceptedControls.push(name)
            report()
            console.log(`Real UI ${name}: passed`)
        }
    } catch (error) {
        run.success = false
        run.failure = { scenario: name, error: error instanceof Error ? error.message : 'unknown',
            nativeControl: nativeControl?.evidence() ?? null, ...(modelAssets ? { modelAssets } : {}) }
        report()
        if (verified && page?.isOpen() && !exited) {
            try { run.failure.diagnostics = await new UiDriver(page, manifest).captureFailure(fixture) }
            catch { run.failure.diagnostics = { captureFailed: true } }
        } else run.failure.diagnostics = { captureSkipped: 'no-current-verified-page' }
        try { report() } catch {}
        if (error instanceof Error && redactFixtureKeys(error.stack) !== error.stack) {
            throw new Error(redactFixtureKeys(error.message))
        }
        throw error
    } finally {
        try {
            await stopHeapObservation?.()
            await cleanupNativeControls(nativeControl, async () => {
                await page?.evaluate(`(() => {
                    const witness = globalThis.__risunestOllamaUi?.witness
                    if (witness?.snapshot().blocked) witness.resume()
                })()`).catch(() => {})
            }, () => fixture?.release(), async () => {
                if (child) await gracefulClose(child, profile, () => exited, creationIdentity)
            })
        }
        catch (error) {
            run.success = false
            run.cleanupFailure = { scenario: name, ownedPid: child.pid, error: String(error),
                nativeCleanup: error.nativeCleanup ?? null, nativeControl: nativeControl?.evidence() ?? null }
            report()
            throw error
        } finally {
            page?.close()
            browser?.close()
            await fixture?.close()
        }
    }
}
run.success = true
report()
console.log(`Real UI evidence: ${join(output, 'report.json')}`)

