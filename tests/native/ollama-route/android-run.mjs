import assert from 'node:assert/strict'
import { execFile } from 'node:child_process'
import { createHash } from 'node:crypto'
import { on, once } from 'node:events'
import { createReadStream } from 'node:fs'
import { mkdir, readFile, stat, writeFile } from 'node:fs/promises'
import { dirname, isAbsolute, relative, resolve, sep } from 'node:path'
import { promisify } from 'node:util'
import { androidTarget, runnerOptions } from '../../../benchmarks/support/androidTarget.mjs'
import { REALM_BLOCKED_URL_PATTERNS } from '../../../scripts/realmBlocklist.mjs'
import { startOllamaFixture } from '../ollamaFixture.mjs'
import { UiDriver, runScenario, startScenario, until } from './driver.mjs'

const exec = promisify(execFile)
const root = resolve(import.meta.dirname, '../../..')
const appOrigin = 'http://tauri.localhost'
const scenario = 'PLUG-REPL'
const syntheticPackage = /^io\.github\.rsyumi\.risunest\.ollamaroutesynthetic\.s[0-9a-f]{12}$/
const readJson = async file => JSON.parse((await readFile(file, 'utf8')).replace(/^\uFEFF/, ''))

async function sha256(file) {
    const hash = createHash('sha256')
    for await (const chunk of createReadStream(file)) hash.update(chunk)
    return hash.digest('hex')
}

async function connect(port) {
    const target = await until(async () => {
        try {
            const response = await fetch(`http://127.0.0.1:${port}/json/list`, { signal: AbortSignal.timeout(1_000) })
            return (await response.json()).find(item => item.type === 'page' && new URL(item.url).origin === appOrigin)
        } catch { return null }
    }, Boolean, 'owned Android WebView')
    const endpoint = new URL(target.webSocketDebuggerUrl)
    assert.match(endpoint.pathname, /^\/devtools\/page\/[\w-]+$/)
    const socket = new WebSocket(`ws://127.0.0.1:${port}${endpoint.pathname}`)
    try { await once(socket, 'open', { signal: AbortSignal.timeout(5_000) }) }
    catch (error) { socket.close(); throw error }

    let sequence = 0
    async function send(method, params = {}) {
        const id = ++sequence
        const abort = AbortSignal.timeout(30_000)
        const events = on(socket, 'message', { signal: abort })
        try {
            socket.send(JSON.stringify({ id, method, params }))
            for await (const [event] of events) {
                const reply = JSON.parse(String(event.data))
                if (reply.id !== id) continue
                assert.ok(!reply.error, `Android CDP ${method} failed`)
                return reply.result
            }
        } finally { await events.return() }
    }
    return {
        close: () => socket.close(),
        send,
        async evaluate(expression) {
            const response = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true, userGesture: true })
            assert.ok(!response.exceptionDetails, 'Synthetic Android WebView evaluation failed')
            return response.result?.value
        },
    }
}

class AndroidUiDriver extends UiDriver {
    async click(selector) {
        const character = '[data-char-id="character"]'
        if (selector !== character || !await this.evaluate(`(() => {
            const items = document.querySelectorAll(${JSON.stringify(character)});
            return items.length === 1 && items[0].getClientRects().length === 0;
        })()`)) return super.click(selector)

        await super.click('button[aria-label="Menu"]')
        await super.click(character)
        await this.idle()

        const backdrop = '[role="button"].sidebar-dark-animation'
        const composerHit = `(() => {
            const composer = document.querySelector('textarea.text-input-area');
            if (!composer?.getClientRects().length) return null;
            const rect = composer.getBoundingClientRect();
            const hit = document.elementFromPoint(rect.left + rect.width / 2, rect.top + rect.height / 2);
            if (hit === composer) return 'composer';
            const overlay = document.querySelector(${JSON.stringify(backdrop)});
            if (hit && overlay?.getClientRects().length && overlay.parentElement?.contains(hit)) return 'sidebar';
            return null;
        })()`
        if (await until(() => this.evaluate(composerHit), Boolean, 'responsive composer hit target') === 'sidebar') {
            await super.click(backdrop)
            await until(() => this.evaluate(composerHit), hit => hit === 'composer', 'composer exposed after sidebar closes')
        }
    }
}

async function main() {
    if (process.argv.length === 3 && process.argv[2] === '--help') {
        console.log('Usage: node tests/native/ollama-route/android-run.mjs --serial=<emulator> --avd=<owned-synthetic-avd> --adb-port=<port> --cdp-port=<port> --health=<fresh-health.json> --apk=<witness.apk> --apk-sha256=<hash> --package=<unique-witness-id> --revision=<host-sha> --build-manifest=<build.json> --execution-manifest=<profile.json> --output=<new-report.json> [--apk-revision=<apk-source-sha>] [--adb=<path>] [--aapt=<path>]')
        console.log('The emulator must already be running with guest default networking cut. Package IDs use io.github.rsyumi.risunest.ollamaroutesynthetic.s<12 lowercase hex digits>.')
        return
    }
    const options = runnerOptions(process.argv.slice(2))
    const required = ['serial', 'avd', 'adb-port', 'apk', 'apk-sha256', 'package', 'revision',
        'health', 'build-manifest', 'execution-manifest', 'cdp-port', 'output']
    assert.ok(required.every(key => options[key]) &&
        Object.keys(options).every(key => [...required, 'adb', 'aapt', 'apk-revision'].includes(key)),
    'Supply explicit Android target, APK provenance, health, manifests, CDP port and output')
    assert.match(options.package, syntheticPackage, 'A unique Android witness application ID is required')
    assert.match(options.revision, /^[a-f0-9]{40}$/, 'Pin one clean source revision')
    const apkRevision = options['apk-revision'] ?? options.revision
    assert.match(apkRevision, /^[a-f0-9]{40}$/, 'Pin the APK source revision')
    assert.match(options['cdp-port'], /^\d+$/)
    const port = Number(options['cdp-port'])
    assert.ok(port >= 1024 && port <= 65535 && port !== Number(options['adb-port']), 'Separate local CDP port required')
    const android = androidTarget(options)
    const packageName = options.package
    const output = resolve(options.output)
    const adb = async (args, timeout = 10_000) =>
        (await exec(android.adb, android.args(args), { env: android.env, windowsHide: true, timeout })).stdout.trim()
    const verifySource = async () => {
        const git = async (...args) => (await exec('git', args, { cwd: root, windowsHide: true, timeout: 10_000 })).stdout.trim()
        assert.equal(await git('rev-parse', 'HEAD'), options.revision)
        assert.equal(await git('status', '--porcelain'), '', 'Witness checkout must be clean')
        await git('merge-base', '--is-ancestor', apkRevision, options.revision)
        const changed = await git('diff', '--name-only', apkRevision, options.revision, '--')
        return changed ? changed.split(/\r?\n/) : []
    }
    const hostChanges = await verifySource()
    const [health, build, manifest, apkHash] = await Promise.all([
        readJson(options.health), readJson(options['build-manifest']), readJson(options['execution-manifest']), sha256(options.apk),
    ])
    assert.equal(apkHash, options['apk-sha256'], 'Qualified APK hash')
    assert.equal(build.schema, 'risunest.ollama-ui/v1')
    assert.equal(build.mode, 'agent')
    assert.equal(build.entry, 'src/main.ts')
    for (const [file, digest] of Object.entries({ ...build.sourceHashes, ...manifest.sources, ...manifest.instrumentation })) {
        const absolute = resolve(root, file)
        const location = relative(root, absolute)
        assert.ok(!isAbsolute(location) && !location.startsWith('..' + sep), 'Manifest input outside the checkout')
        assert.equal(await sha256(absolute), digest, `Witness source mismatch: ${file}`)
    }
    assert.ok(health.Serial === android.serial && health.Seconds >= 120 && health.Samples >= 8 &&
        health.Passed === true && health.Failures === 0 && health.Push === true && health.Pull === true &&
        health.HashMatch === true && health.ConsolePing === true &&
        Date.now() - (await stat(options.health)).mtimeMs < 30 * 60_000, 'Fresh sustained health proof required')
    const badging = (await exec(android.aapt, ['dump', 'badging', resolve(options.apk)],
        { windowsHide: true, timeout: 10_000 })).stdout
    assert.equal(/^package: name='([^']+)'/m.exec(badging)?.[1], packageName, 'Refusing a non-witness APK')
    assert.match(badging, /^native-code:.*'x86_64'/m, 'x86_64 APK required')
    android.assertAvd(await adb(['emu', 'avd', 'name']))
    assert.equal(await adb(['shell', 'getprop', 'sys.boot_completed']), '1')
    assert.equal(await adb(['shell', 'getprop', 'ro.product.cpu.abi']), 'x86_64')
    assert.equal(await adb(['shell', 'am', 'get-current-user']), '0', 'Expected the synthetic emulator primary user')
    assert.match(await adb(['shell', 'dumpsys', 'connectivity']), /^Active default network:[ \t]*none[ \t]*$/m,
        'Cut guest default networking before the witness')
    assert.equal(await adb(['shell', 'pm', 'list', 'packages', '--user', '0', packageName]), '', 'Witness package must be new')

    let installed = false, forwarded = false, reversed = false, page, fixture
    let result
    try {
        assert.match(await adb(['install', '-t', resolve(options.apk)], 120_000), /^Success$/m)
        installed = true
        if (Number(await adb(['shell', 'getprop', 'ro.build.version.sdk'])) >= 33) {
            await adb(['shell', 'pm', 'grant', packageName, 'android.permission.POST_NOTIFICATIONS'])
        }
        const profile = await adb(['shell', 'run-as', packageName, 'pwd'])
        assert.ok(profile === `/data/user/0/${packageName}` || profile === `/data/data/${packageName}`, 'Unexpected witness sandbox')
        await adb(['shell', 'am', 'start', '-n', `${packageName}/io.github.rsyumi.risunest.MainActivity`])
        const pid = await until(() => adb(['shell', 'pidof', packageName]).catch(() => ''), value => /^\d+$/.test(value), 'owned Android app PID')
        await adb(['forward', '--no-rebind', `tcp:${port}`, `localabstract:webview_devtools_remote_${pid}`])
        forwarded = true
        page = await connect(port)
        await page.send('Network.enable')
        await page.send('Network.setBlockedURLs', {
            urls: [...REALM_BLOCKED_URL_PATTERNS, '*update.rsyumi.workers.dev/translator/prompt-presets.json*'],
        })
        const embedded = await until(() => page.evaluate('globalThis.__risunestOllamaUi?.build'), Boolean, 'agent startup gate')
        assert.deepEqual(embedded, build, 'Embedded witness build identity')
        assert.equal(await page.evaluate('globalThis.__risunestExecutionProfile.identity'), manifest.identity)
        const paths = await page.evaluate("globalThis.__TAURI_INTERNALS__.invoke('app_paths_roots')")
        assert.ok(paths.data === `/data/user/0/${packageName}/files` || paths.data === `/data/data/${packageName}/files`,
            'Native data root must belong to this Android witness package')

        fixture = await startOllamaFixture({ control: true, corsOrigin: appOrigin })
        await adb(['reverse', '--no-rebind', `tcp:${fixture.port}`, `tcp:${fixture.port}`])
        reversed = true
        const stateUrl = new URL('/__fixture/state', fixture.origin).href
        const probe = await page.evaluate(`(async () => {
            const response = await fetch(${JSON.stringify(stateUrl)}, {
                cache: 'no-store', credentials: 'omit', redirect: 'error', signal: AbortSignal.timeout(5_000),
            })
            return { status: response.status, requestCount: (await response.json()).requestCount }
        })()`)
        assert.deepEqual(probe, { status: 200, requestCount: 0 }, 'Owned reverse socket must work with the guest network cut')
        assert.equal(fixture.requestCount, 0)
        const driver = new AndroidUiDriver(page, manifest)
        await startScenario(driver, scenario, fixture.origin)
        result = await runScenario({ name: scenario, driver, fixture, manifest })
    } finally {
        page?.close()
        const cleanup = await Promise.allSettled([
            installed && adb(['shell', 'am', 'force-stop', packageName]),
            forwarded && adb(['forward', '--remove', `tcp:${port}`]),
            reversed && adb(['reverse', '--remove', `tcp:${fixture.port}`]),
            fixture?.close(),
        ])
        for (const step of cleanup) {
            if (step.status === 'rejected') {
                console.error('Owned Android witness cleanup failed')
                process.exitCode = 1
            }
        }
    }

    await verifySource()
    await mkdir(dirname(output), { recursive: true })
    const report = { platform: 'android-emulator', revision: apkRevision, hostRevision: options.revision, hostChanges,
        apkSha256: apkHash, packageName,
        serial: android.serial, avd: android.avd, build: build.identity, executionProfile: manifest.identity, result }
    await writeFile(output, JSON.stringify(report, null, 2) + '\n', { flag: 'wx' })
    console.log(`Android ${scenario}: passed (${result.requests} provider request)`)
}

main().catch(error => {
    // Record safe assertion messages without streaming emulator or app logs.
    console.error(error instanceof assert.AssertionError
        ? error.message.split('\n')[0] : 'Android witness failed: ' + (error.code ?? error.message.split('\n')[0]))
    process.exitCode = 1
})
