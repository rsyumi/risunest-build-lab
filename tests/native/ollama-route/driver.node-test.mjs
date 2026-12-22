import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync, mkdtempSync, writeFileSync, unlinkSync, rmdirSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createHash } from 'node:crypto'
import { runInNewContext } from 'node:vm'
import { verifyColdModuleImport, verifyRecoveryWitness, verifyRestart, verifyTerminalWitness, cancelHeldBody, verifyWireFailure, verifyWireProof, UiDriver, startScenario, verifyJsControl, verifyJsRestart, verifyUnsupportedReservation, verifyUnheldCompletion, qualifyLoreOracle, verifyLoreRequest, verifyLoreState, verifyLoreReceipts, verifyLoreModuleRows,
    captureOpenAiWire, qualifyResponseOracle, verifyHypaWindowBodyReads, qualifyTriggerOracle, verifyTriggerState, verifyTriggerReceipts, verifyTriggerRows, verifyJsStartTrigger, verifyTriggerStopOutcome, verifyTriggerStopMemory, verifyTriggerStopWitness, verifyTriggerStopRows, verifyHistorySuffix, runScenario, unsupportedPattern } from './driver.mjs'
import { installCommandWitness } from './commandWitness.mjs'
import { installExecutionProfile, assertNoJsProcessing } from '../execution-profile/profile.mjs'
import { startOllamaFixture } from '../ollamaFixture.mjs'
import { startOpenAiFixture, CHAT_COMPLETIONS_PATH } from '../openaiFixture.mjs'

test('cold module proof requires the same prepared, sealed and committed job without exposing the source path', async () => {
    const source = JSON.parse(readFileSync(new URL('../../fixtures/ui/synthetic-cold-module.json', import.meta.url)))
    const module = { ...source, id: '11111111-2222-4333-8444-555555555555', updateLineage: source.id, updateBase: 'assets/local' }
    const path = 'C:\\synthetic-owned-profile\\synthetic-cold-module.json'
    const jobId = 'cold-job'
    const content = { format: 'module-json', casSessionId: jobId, assets: [], metadata: { location: { kind: 'module' } },
        nativeMapping: { outcome: 'mapped', module }, syntheticRawSource: path }
    const results = new Map([['opened_files_take', [path]], ['import_intake_classify', [{ kind: 'module' }]],
        ['native_file_job_start', { jobId }], ['native_file_job_prepared_content', content]])
    const witness = installCommandWitness({ invoke: async command => results.get(command) })
    witness.begin({ captureOpenedModule: true })
    await witness.invoke('opened_files_take')
    await witness.invoke('import_intake_classify')
    await witness.invoke('native_file_job_start', { request: { importDestination: 'moduleJson', kind: 'prepare-content-import',
        displayName: 'synthetic-cold-module.json', source: { type: 'desktopPath', path } } })
    await witness.invoke('native_file_job_prepared_content', { jobId })
    await witness.invoke('asset_cas_job_seal_prepared_content', { sessionId: jobId })
    await witness.invoke('asset_cas_job_release', { sessionId: jobId, outcome: 'committed' })
    await witness.invoke('native_file_job_forget', { jobId })
    const { openedModules } = witness.end()
    verifyColdModuleImport(openedModules, module)
    assert.throws(() => verifyColdModuleImport(openedModules.filter(event => event.command !== 'asset_cas_job_seal_prepared_content'), module), /same cold-open file/)
    assert.throws(() => verifyColdModuleImport(openedModules, { ...module, id: source.id }), /regular expression/)
    assert.ok(!JSON.stringify(openedModules).includes('synthetic-owned-profile'))
    assert.ok(!JSON.stringify(openedModules).includes(source.description))
})

test('reopening the same accepted profile selects the chat through the UI without a store inspection', async () => {
    const actions = []
    const driver = new UiDriver({ async evaluate(expression) {
        if (expression.includes('.release()')) actions.push('start')
        else if (expression.includes('data-char-id')) actions.push('sidebar')
        else {
            assert.match(expression, /querySelectorAll\('\.z-modal'\)/, 'Only the terms dialog is observed before selection')
            actions.push('dialog')
        }
        return true
    } }, {})
    driver.click = async selector => { actions.push(selector) }
    await driver.startApp({ waitForIdle: false, termsPreviouslyAccepted: true })
    assert.deepEqual(actions, ['start', 'sidebar', 'dialog', '[data-char-id="character"]'])
})

test('Custom API scenarios seed owned streaming profiles and OpenAI wire evidence omits its bearer', async () => {
    const fixture = await startOpenAiFixture()
    try {
        const stored = {}
        let nativeRouteSetting
        const driver = new UiDriver({ evaluate(expression) {
            const capture = expression.match(/^globalThis.__risunestOllamaUi.witness.inspect\("([^"]+)", (.*)\)$/)
            assert.ok(capture, expression)
            const [, command, args] = capture
            stored[command] = JSON.parse(args)
            if (command === 'pds_set_device_setting' && stored[command].key === 'risuNestNativeOllamaGeneration') {
                nativeRouteSetting = stored[command].value
            }
            return command === 'pds_open' ? { revision: 0 } : { stagingId: 'synthetic-stage' }
        } }, {})
        driver.startApp = async () => {}
        for (const [name, native] of [['OPENAI-STREAM-JS', false], ['OPENAI-STREAM-STOP', true], ['OPENAI-STREAM', true]]) {
            await startScenario(driver, name, fixture.origin)
            assert.equal(stored.pds_replace_put_root.root.useStreaming, true, name)
            assert.equal(nativeRouteSetting, String(native), name)
        }
        const preset = stored.pds_replace_put_presets.presets[0]
        assert.equal(preset.aiModel, 'reverse_proxy')
        assert.equal(preset.forceReplaceUrl, 'risu::' + fixture.origin + CHAT_COMPLETIONS_PATH)
        assert.equal(stored.pds_replace_add_characters.characters[0].chats[0].message.length, 2)
        const { key, model, input } = driver.openAi
        const request = { model, stream: true, messages: [{ role: 'user', content: input }], nested: { option: { sample: true } } }
        const response = await fetch(fixture.origin + CHAT_COMPLETIONS_PATH, {
            method: 'POST', body: JSON.stringify(request), headers: {
                authorization: 'Bearer ' + key, 'content-type': 'application/json',
                'x-proxy-risu': 'RisuAI', 'x-synthetic-header': 'a5-loopback',
            },
        })
        assert.equal(response.status, 200)
        await response.json()
        const [arrival] = fixture.requests
        const expected = { key, input, model, origin: fixture.origin, streaming: true }
        const wire = captureOpenAiWire(arrival, expected)
        assert.equal(wire.body, JSON.stringify(request))
        assert.ok(!JSON.stringify(wire).includes(key))
        assert.throws(() => captureOpenAiWire(arrival, { ...expected, streaming: false }), /model, mode and composer/)
        assert.throws(() => captureOpenAiWire(arrival, { ...expected, key: 'wrong' }), /synthetic bearer/)
        assert.throws(() => captureOpenAiWire(arrival, { ...expected, origin: fixture.secondaryOrigin }), /fixture authority/)
        const duplicateAuth = { ...arrival, rawHeaders: [...arrival.rawHeaders, ['Authorization', 'synthetic duplicate']] }
        assert.throws(() => captureOpenAiWire(duplicateAuth, expected), /one Authorization/)
        for (const leak of [
            { ...arrival, text: arrival.text + key },
            { ...arrival, rawHeaders: [...arrival.rawHeaders, ['X-Proxy-Authorization', 'Bearer ' + key]] },
        ]) {
            assert.throws(() => captureOpenAiWire(leak, expected), error =>
                error.message === 'OpenAI bearer stays in the Authorization header' && !String(error).includes(key))
        }
        await startScenario(driver, 'OPENAI-HTTP', fixture.origin)
        assert.equal(stored.pds_replace_put_root.root.requestRetrys, 2)
        await assert.rejects(startScenario(driver, 'OPENAI-JS', 'https://example.invalid'), /http:/)
        for (const [name, native] of [['ANTHROPIC-STREAM-JS', false], ['ANTHROPIC-STREAM', true], ['ANTHROPIC-STREAM-STOP', true]]) {
            await startScenario(driver, name, fixture.origin)
            const preset = stored.pds_replace_put_presets.presets[0]
            const root = stored.pds_replace_put_root.root
            assert.equal(preset.customAPIFormat, 2, name)
            assert.equal(preset.forceReplaceUrl, fixture.origin + '/fixture/v1', name)
            assert.equal(root.useStreaming, true, name)
            assert.equal(root.streamingThoughtMode, 'recent', name)
            assert.equal(nativeRouteSetting, String(native), name)
            assert.deepEqual(root.additionalParams.find(([key]) => key === 'thinking'),
                ['thinking', 'json::{"type":"enabled","budget_tokens":2048}'], name)
        }
        for (const [name, native] of [['CONTINUE-CUSTOM-JS', false], ['CONTINUE-CUSTOM-NATIVE', true], ['CONTINUE-CUSTOM-STOP', true]]) {
            await startScenario(driver, name, fixture.origin)
            const preset = stored.pds_replace_put_presets.presets[0]
            const seededRows = stored.pds_replace_add_characters.characters[0].chats[0].message
            assert.equal(preset.forceReplaceUrl, 'risu::' + fixture.origin + CHAT_COMPLETIONS_PATH, name)
            assert.deepEqual(preset.promptTemplate.map(card => card.type), ['postEverything', 'chat'], name)
            assert.deepEqual([seededRows.at(-1).role, seededRows.at(-1).chatId], ['char', 'continue-original'], name)
            assert.equal(stored.pds_replace_put_root.root.useStreaming, false, name)
            assert.equal(stored.pds_replace_put_root.root.autoContinueChat, false, name)
            assert.equal(nativeRouteSetting, String(native), name)
        }
    } finally { await fixture.close() }
})

const ticket = { epoch: 'synthetic-epoch', sequence: '7' }
const otherTickets = [{ ...ticket, epoch: 'other-epoch' }, { ...ticket, sequence: '8' }]
const status = { ticket, phase: 'completed', output: 'committed' }
const proof = { ticket, at: 'completed', receipts: { output: { receiptRevision: 9 } } }

for (const [name, model] of [
    ['OPENAI-DIRECT-RESERVE', 'gpt-5.5'],
    ['RESPONSES-DIRECT-RESERVE', 'gpt-5.5-response-api'],
    ['GEMINI-FLASH-RESERVE', 'gemini-flash-latest'],
    ['GEMINI-FLASH-LITE-RESERVE', 'gemini-flash-lite-latest'],
    ['OPENROUTER-RESERVE', 'openrouter'],
    ['NANOGPT-RESERVE', 'nanogpt'],
    ['DEEPSEEK-V4-FLASH-RESERVE', 'deepseek-v4-flash'],
    ['REROLL-DIRECT-RESERVE', 'gpt41-mini'],
]) test(`public stock runner selects the no-dispatch path for ${name}`, async () => {
    const calls = []
    let stagedConversation
    const witness = installCommandWitness({ invoke(command) {
        calls.push(command)
        switch (command) {
            case 'pds_read_revision': return 1
            case 'pds_read_library_identity': return 'synthetic-library'
            case 'pds_lww_binding_state': return { targetAuthority: null }
            case 'native_generation_host_init': return undefined
            case 'native_generation_reserve_ollama': return { ticket }
            case 'native_generation_status': return { phase: 'reserved', dispatch: 'none', output: 'none' }
            case 'native_generation_cancel': return { phase: 'cancelled', dispatch: 'none', output: 'none' }
            default: throw new Error('Unexpected IPC: ' + command)
        }
    } })
    const manifest = { entries: [{ id: 'send.entry' }] }
    const driver = {
        evaluate: expression => runInNewContext(expression, { __risunestOllamaUi: { witness }, navigator: { userAgent: 'Synthetic' } }),
        begin: () => witness.begin(),
        witness: () => witness.snapshot(),
        messages: () => [{ role: 'user', data: 'Synthetic earlier message.' }],
        conversation: () => stagedConversation,
        profile: () => ({ counts: { 'send.entry': { 'must-be-native': 0, 'allowed-webview': 0, 'web-only': 0 } } }),
        seed(_origin, enabled, _unsupported, _historyLimit, _lore, _triggerscript, _historyRows, _plugin, _historyCharacters, _variables, seed) {
            assert.equal(enabled, true)
            assert.equal(seed.preset.aiModel, model)
            assert.equal(seed.root.useStreaming, name !== 'REROLL-DIRECT-RESERVE')
            assert.equal(seed.preset.forceReplaceUrl, undefined)
            if (model.startsWith('gemini-')) assert.equal(seed.root.google.accessToken, 'synthetic-gemini-reserve-key')
            if (model === 'openrouter') {
                assert.equal(seed.root.openrouterKey, 'synthetic-openrouter-reserve-key')
                assert.equal(seed.preset.openrouterRequestModel, 'openrouter/auto')
            }
            if (model === 'nanogpt') {
                assert.equal(seed.root.nanogptKey, 'synthetic-nanogpt-reserve-key')
                assert.equal(seed.root.nanogptRequestModel, 'openai/gpt-4o-mini')
                assert.equal(seed.root.nanogptUseSubscriptionEndpoint, false)
            }
            if (model === 'deepseek-v4-flash') {
                assert.equal(seed.root.OaiCompAPIKeys.deepseek, 'synthetic-deepseek-reserve-key')
                assert.equal(seed.preset.deepseekThinkingType, 'off')
            }
            if (name === 'REROLL-DIRECT-RESERVE') {
                assert.equal(seed.preset.useStreaming, false)
                assert.equal(seed.conversation.rerollRecovery.phase, 'generating')
                stagedConversation = { ...seed.conversation, message: seed.initialMessages }
            }
        },
    }
    await startScenario(driver, name, 'http://127.0.0.1:1')
    await assert.rejects(witness.invoke('native_generation_execute', { ticket }), /reservation-only-command-refused/)
    const result = await runScenario({ name, driver, fixture: { requestCount: 0 }, manifest })
    assert.equal(result.requests, 0)
    assert.deepEqual(calls, ['pds_read_revision', 'pds_read_library_identity', 'pds_lww_binding_state',
        'native_generation_host_init', 'native_generation_reserve_ollama', 'native_generation_status', 'native_generation_cancel'])
})

test('response witnesses require complete, current TypeScript captures with the exact stored output and a variable change', () => {
    const path = 'tests/fixtures/native-generation/ollama-owner-response.json'
    const source = readFileSync(new URL('../../fixtures/native-generation/ollama-owner-response.json', import.meta.url), 'utf8')
    const fixtures = JSON.parse(source).cases
    const capture = {
        schema: 1,
        complete: true,
        faultLedger: [],
        sourceHashes: { [path]: createHash('sha256').update(source).digest('hex') },
        cases: ['output-braces-code', 'output-late-unsupported'].map(id => {
            const fixture = fixtures.find(entry => entry.id === id)
            return { id, observations: {
                request: { count: 1 },
                afterExplicitFlush: { messages: [{ role: 'char', data: fixture.output }] },
                scriptstate: { before: fixture.conversation?.scriptstate, after: { preserve: 'value', $mood: 'bright' } },
            } }
        }),
    }
    assert.equal(qualifyResponseOracle(capture, 'RESP-BRACES').storedReply, 'Code: {{ name }} for Synthetic user.')
    assert.equal(qualifyResponseOracle(capture, 'RESP-SETVAR').scriptstate.after.$mood, 'bright')
    assert.throws(() => qualifyResponseOracle({ ...capture, complete: false }, 'RESP-BRACES'), /capture completed/)
    assert.throws(() => qualifyResponseOracle({ ...capture, sourceHashes: {} }, 'RESP-BRACES'), /fixture hash/)
    const changed = structuredClone(capture)
    changed.cases[0].observations.afterExplicitFlush.messages[0].data = 'Code: for Synthetic user.'
    assert.throws(() => qualifyResponseOracle(changed, 'RESP-BRACES'), /exact fixture output/)
    const stale = structuredClone(capture)
    stale.cases[1].observations.scriptstate.after.$mood = stale.cases[1].observations.scriptstate.before.$mood
    assert.throws(() => qualifyResponseOracle(stale, 'RESP-SETVAR'), /changes the displayed variable/)
})

const event = (command, result, state = 'resolved') => ({ command, state, result })
const terminal = () => [event('native_generation_status', status), event('native_generation_proof', proof)]
const before = () => ({ events: [event('native_generation_host_init', null),
    event('native_generation_reserve_ollama', { ticket }),
    event('native_generation_execute', { ticket, phase: 'running', dispatch: 'issued' }), ...terminal()], blocked: 'terminal-proof', active: true })
const recovered = () => ({ events: [event('native_generation_active', [{ ticket, phase: 'running' }]), ...terminal()], blocked: null, active: true })

test('active recovery needs this ticket terminal status and proof from the recovered renderer', () => {
    assert.equal(verifyRecoveryWitness(before(), recovered(), ticket, 'completed'), 'active-ticket recovery')
    for (const command of ['native_generation_status', 'native_generation_proof']) {
        const missing = recovered()
        missing.events = missing.events.filter(value => value.command !== command)
        assert.throws(() => verifyRecoveryWitness(before(), missing, ticket, 'completed'), /this ticket terminal/,
            'The withheld pre-loss proof and status cannot replace recovered observations')
        for (const other of otherTickets) {
            const unrelated = recovered()
            const target = unrelated.events.find(value => value.command === command)
            target.result = { ...target.result, ticket: other }
            assert.throws(() => verifyRecoveryWitness(before(), unrelated, ticket, 'completed'), /this ticket terminal/)
        }
        const pending = recovered()
        pending.events.find(value => value.command === command).state = 'pending'
        assert.throws(() => verifyRecoveryWitness(before(), pending, ticket, 'completed'), /this ticket terminal/)
    }
})

test('recovery rejects an extra execute even when it fails or sends no second provider request', () => {
    for (const committed of [false, true]) {
        for (const state of ['pending', 'resolved', 'rejected']) {
            const after = committed ? { events: [event('native_generation_active', [])] } : recovered()
            after.events.push(event('native_generation_execute', state === 'resolved' ? status : null, state))
            assert.throws(() => verifyRecoveryWitness(before(), after, ticket, 'completed', { committed }), /Recovery never executes/)
        }
    }
    const duplicateBefore = before()
    duplicateBefore.events.push(event('native_generation_execute', status))
    assert.throws(() => verifyRecoveryWitness(duplicateBefore, recovered(), ticket, 'completed'), /Only the real product Send/)
})

test('committed snapshot initialization observes the ticket absent without inventing a new terminal proof', () => {
    const after = { events: [event('native_generation_active', [])] }
    const rows = [{ chatId: 'earlier-question', role: 'user', data: 'Earlier question', metadata: { time: 1 } },
        { chatId: 'earlier-answer', role: 'char', data: 'Earlier answer' },
        { chatId: 'reply', role: 'char', data: 'Committed reply', generationInfo: { model: 'fixture' } }]
    const options = { committed: true, beforeRows: rows, recoveredRows: structuredClone(rows) }
    assert.equal(verifyRecoveryWitness(before(), after, ticket, 'completed', options), 'committed snapshot initialization')
    assert.throws(() => verifyRecoveryWitness(before(), after, ticket, 'completed', { committed: true }), /snapshot rows are captured/)
    for (const change of [values => { values[0].data = 'Changed earlier question' },
        values => { [values[0], values[1]] = [values[1], values[0]] },
        values => { values[0].metadata.time = 2 }]) {
        const recoveredRows = structuredClone(rows)
        change(recoveredRows)
        assert.throws(() => verifyRecoveryWitness(before(), after, ticket, 'completed', { ...options, recoveredRows }),
            /Full ordered rows survive committed snapshot initialization/)
    }
    for (const events of [[], [event('native_generation_active', [], 'pending')],
        [event('native_generation_active', [{ ticket }])], [event('native_generation_active', null)]]) {
        assert.throws(() => verifyRecoveryWitness(before(), { events }, ticket, 'completed', options), /committed ticket is inactive/)
    }
})

test('ordinary terminal observations reject another ticket and the wrong terminal phase', () => {
    verifyTerminalWitness({ events: terminal() }, ticket, 'completed')
    assert.throws(() => verifyTerminalWitness({ events: terminal() }, ticket, 'cancelled'), /this ticket terminal status/)
    for (const other of otherTickets) {
        assert.throws(() => verifyTerminalWitness({ events: terminal() }, other, 'completed'), /this ticket terminal status/)
    }
    assert.throws(() => verifyTerminalWitness({ events: [event('native_generation_proof', { ...proof, ticket: otherTickets[0] })] },
        ticket, 'completed', { requireStatus: false }), /this ticket terminal adoption proof/)
})

const manifest = { identity: 'synthetic-profile', ledgerSha256: 'synthetic-ledger',
    sources: { 'synthetic-product.ts': 'source-hash' }, instrumentation: { 'synthetic-observer.mjs': 'observer-hash' },
    entries: [{ id: 'send.entry', class: 'allowed-webview' }, { id: 'send.preparation', class: 'must-be-native' }] }
const sendSnapshot = () => {
    const profile = installExecutionProfile(manifest, {})
    profile.begin(manifest.identity)
    profile.enter(manifest.identity, 'send.entry')
    return profile.end(manifest.identity)
}
function restartBoundary({ execute = false, send = false, processing = false, identity = manifest.identity } = {}) {
    const profile = installExecutionProfile(manifest, {})
    const witness = installCommandWitness({ invoke: async () => [] })
    let rowsChecked = false
    return {
        driver: {
            async begin() { profile.begin(manifest.identity); witness.begin() },
            async startApp() {
                await witness.invoke('native_generation_active', {})
                if (execute) await witness.invoke('native_generation_execute', { ticket })
                if (send) profile.enter(manifest.identity, 'send.entry')
                if (processing) profile.enter(manifest.identity, 'send.preparation')
            },
            async profile(end) { assert.equal(rowsChecked, true); assert.equal(end, true); return { ...profile.end(manifest.identity), identity } },
            async witness() { return witness.snapshot() },
        },
        async checkRows() { rowsChecked = true },
    }
}

test('ordinary restart observes startup, retains raw counts and validates only actual counts across epochs', async () => {
    const boundary = restartBoundary()
    const original = sendSnapshot()
    const evidence = await verifyRestart(boundary.driver, manifest, original, boundary.checkRows)
    assert.equal(evidence.snapshot.counts['send.entry']['allowed-webview'], 0)
    assert.equal(original.counts['send.entry']['allowed-webview'], 1)
    assert.deepEqual(evidence.witness.events.map(value => value.command), ['native_generation_active'])
})

test('ordinary restart rejects a new Send, execute, JS processing or mismatched observer identity', async () => {
    for (const [options, expected] of [[{ execute: true }, /Restart never executes/],
        [{ send: true }, /Restart never enters Send/], [{ processing: true }, /js-processing:send.preparation/],
        [{ identity: 'other-profile' }, /observation-identity/]]) {
        const boundary = restartBoundary(options)
        await assert.rejects(verifyRestart(boundary.driver, manifest, sendSnapshot(), boundary.checkRows), expected)
    }
})


test('body cancellation waits for real partial-body progress and terminal cancellation before release', { timeout: 5_000 }, async () => {
    const fixture = await startOllamaFixture()
    const controller = new AbortController()
    let stopped = false
    let settled = false
    let clientOutcome
    const release = fixture.release
    fixture.release = () => { assert.equal(settled, true, 'Cancellation must settle before release'); release() }
    const cancelled = { ticket, phase: 'cancelled', cancelDecision: 'user', dispatch: 'issued', checkpoint: '0', output: 'none' }
    try {
        fixture.holdBody(8)
        const cancellation = cancelHeldBody({
            async stop() { stopped = true; controller.abort() },
            async settled(actual) { assert.deepEqual(actual, ticket); await clientOutcome; settled = true; return cancelled },
        }, fixture, ticket)
        assert.equal(stopped, false, 'Stop waits for body progress rather than request arrival')
        clientOutcome = assert.rejects(fetch(`${fixture.origin}/api/chat`, {
            method: 'POST', body: '{}', signal: controller.signal,
        }).then(response => response.text()))
        const evidence = await cancellation
        assert.deepEqual(evidence.bodyStart, { bodyStartedCount: 1, heldCount: 1 })
        assert.equal(evidence.status, cancelled)
        assert.equal(evidence.abortedCount, 1)
        assert.equal(fixture.requestCount, 1)
        assert.equal(fixture.heldCount, 0)
    } finally { await fixture.close() }
})

test('wire error cases require native failure descriptors and use the native visible message', () => {
    for (const [name, category, field, stage] of [['PERR-JSON', 'decode', 'syntax', 'buffered-json'],
        ['PERR-NUMBER', 'type', 'indexOf', 'transform']]) {
        const failure = { category, field, stage, sdkMessage: 'Synthetic native diagnostic, independent of browser wording.' }
        assert.equal(verifyWireFailure(name, { failure }), failure.sdkMessage)
        for (const key of ['category', 'field', 'stage', 'sdkMessage']) {
            assert.throws(() => verifyWireFailure(name, { failure: { ...failure, [key]: '' } }))
        }
    }
})

test('wire outcomes preserve effects and forbid checkpoints and output for body cancellation and response failures', () => {
    const effects = [{ requestId: 'synthetic-effect', intentDigest: 'synthetic-digest', receiptRevision: 4 }]
    for (const name of ['CANA-BODY', 'PERR-JSON', 'PERR-NUMBER']) {
        const status = { ticket, phase: name === 'CANA-BODY' ? 'cancelled' : 'failed',
            dispatch: 'issued', cancelDecision: name === 'CANA-BODY' ? 'user' : null, checkpoint: '0', output: 'none' }
        const proof = { ticket, at: status.phase, receipts: { effects, output: null }, outputMessageId: null, failedWithOutput: false }
        const issued = { receipts: { effects } }
        verifyWireProof(name, status, proof, issued)
        for (const changed of [{ ...status, checkpoint: '1' }, { ...status, output: 'committed' }, { ...status, phase: 'completed' }]) {
            assert.throws(() => verifyWireProof(name, changed, proof, issued))
        }
        for (const changed of [{ ...proof, receipts: { ...proof.receipts, effects: [] } },
            { ...proof, receipts: { ...proof.receipts, output: { receiptRevision: 5 } } },
            { ...proof, outputMessageId: 'unexpected-output' }, { ...proof, ticket: otherTickets[0] }]) {
            assert.throws(() => verifyWireProof(name, status, changed, issued))
        }
        if (name === 'CANA-BODY') assert.throws(() => verifyWireProof(name, { ...status, cancelDecision: 'edit' }, proof, issued))
    }
})


const jsManifest = { ...manifest, entries: JSON.parse(readFileSync(
    new URL('../execution-profile/js-processing-ledger.json', import.meta.url), 'utf8')).entries }
function jsSnapshot(historyLimit = true) {
    const profile = installExecutionProfile(jsManifest, {})
    profile.begin(jsManifest.identity)
    for (const id of ['send.entry', 'send.preparation', 'request.wrapper', 'request.main', 'request.ollama',
        'response.application', 'tokenizer.explicit', ...(historyLimit ? ['send.history-window'] : [])]) {
        profile.enter(jsManifest.identity, id)
    }
    return profile.end(jsManifest.identity)
}

test('scenario startup seeds the history option, native opt-in and refusal trigger before the real product entry can start', async () => {
    for (const name of ['JS-HISTORY', 'NATIVE-HISTORY', 'JS', 'SUCC', 'SUCC-UNHELD', 'NATIVE-NO-PROMOTION', 'UNSUPPORTED',
        'CONTINUE-STREAM-JS', 'CONTINUE-STREAM-NATIVE', 'UNSUPPORTED-CONTINUE']) {
        const driver = new UiDriver(null, jsManifest)
        const stored = { settings: {}, root: null, presets: null, characters: null, committed: false, started: false }
        driver.invoke = async (command, args = {}) => {
            if (command === 'pds_open') return { revision: 0 }
            if (command === 'pds_replace_begin') return { stagingId: 'synthetic-stage' }
            if (command === 'pds_replace_put_root') stored.root = structuredClone(args.root)
            if (command === 'pds_replace_put_presets') stored.presets = structuredClone(args.presets)
            if (command === 'pds_replace_add_characters') stored.characters = structuredClone(args.characters)
            if (command === 'pds_replace_commit') stored.committed = true
            if (command === 'pds_set_device_setting') stored.settings[args.key] = JSON.parse(args.value)
            return {}
        }
        driver.startApp = async () => {
            assert.equal(stored.committed, true, 'Synthetic data is committed before product startup')
            assert.equal(stored.settings.risuNestNativeOllamaGeneration, !['JS', 'JS-HISTORY', 'CONTINUE-STREAM-JS'].includes(name))
            assert.equal(stored.root.language, 'en')
            assert.equal(stored.root.maxContext, 4000)
            assert.equal(stored.root.requestRetrys, 0)
            const seeded = stored.characters[0].chats[0].message
            const continuing = name.includes('CONTINUE')
            assert.equal(stored.root.useStreaming, continuing, name)
            if (continuing) assert.equal(seeded.at(-1).chatId, 'continue-original', name)
            else assert.equal(seeded.length, name.endsWith('-HISTORY') ? 80 : name === 'NATIVE-NO-PROMOTION' ? 96 : 2)
            assert.equal(stored.root.aiModel, 'ollama-hosted', name)
            assert.deepEqual(stored.presets.map(preset => preset.aiModel), ['ollama-hosted'], name)
            const outputRules = stored.characters[0].customscript.filter(rule => rule.type === 'editoutput')
            assert.deepEqual(outputRules.map(rule => rule.in), name.startsWith('UNSUPPORTED') ? [unsupportedPattern] : [], name)
            if (name.endsWith('-HISTORY')) {
                assert.deepEqual(stored.settings.risuNestDeviceSettings, {
                    schema: 'risunest.device-settings/v1', performanceProfile: 'normal',
                    androidKeepAliveDuringGeneration: true, nativeFileLogEnabled: true,
                    generationHistoryLimitEnabled: true, generationHistoryLimitMultiplier: 2,
                    messageSendKey: 'enter', pluginOutputCurrentChatOnly: false,
                })
            } else assert.equal(stored.settings.risuNestDeviceSettings, undefined, 'Existing controls retain their default history setting')
            stored.started = true
        }
        await startScenario(driver, name, 'http://127.0.0.1:1')
        assert.equal(stored.started, true)
    }
})

test('the MiniLM unavailable case uses the real local model with the ordinary V3 memory seed', async () => {
    const driver = new UiDriver(null, jsManifest)
    let seed
    driver.seed = async (_origin, native, unsupported, historyLimit, _lore, _trigger, _rows, _plugin, _bytes, _response, source) => {
        assert.equal(native, true)
        assert.equal(unsupported, false)
        assert.equal(historyLimit, false)
        seed = source
    }
    driver.startApp = async () => assert.ok(seed)
    await startScenario(driver, 'HYPA-V3-MINILM-UNAVAILABLE', 'http://127.0.0.1:1')
    assert.equal(seed.root.hypaModel, 'MiniLM')
    assert.equal(seed.root.hypaCustomSettings, undefined)
    assert.equal(seed.root.hypaV3, true)
    assert.equal(seed.conversation.hypaV3Data.summaries.length, 3)
    assert.equal(driver.memory.composer, seed.messages.at(-1).data)
})

test('the two HypaV3 history controls seed the same stored boundary outside the viewport', async () => {
    for (const native of [false, true]) {
        const driver = new UiDriver(null, jsManifest)
        let seeded = false
        driver.seed = async (_origin, selectedNative, _unsupported, historyLimit, _lore, _trigger, _rows, _plugin, _bytes, _response, seed) => {
            assert.equal(selectedNative, native)
            assert.equal(historyLimit, true)
            assert.equal(seed.root.hypaV3, true)
            const window = driver.memory.window
            assert.equal(seed.messages[window.boundaryIndex].chatId, window.boundaryMemo)
            assert.equal(window.boundaryIndex, 1535)
            assert.equal(seed.messages.length, 1536 + 8 + 1)
            const stagedConversation = { ...seed.conversation, message: seed.messages.slice(0, -1) }
            assert.ok(Buffer.byteLength(JSON.stringify({ ...seed.character, chats: [stagedConversation] })) < 1024 * 1024)
            const [older, boundary, orphan] = seed.conversation.hypaV3Data.summaries
            assert.equal(older.chatMemos[0], seed.messages[0].chatId)
            assert.equal(boundary.chatMemos.at(-1), window.boundaryMemo)
            assert.ok(seed.messages.length - window.boundaryIndex < 64 && seed.messages.length > 64)
            assert.ok(!seed.messages.some(row => row.chatId === orphan.chatMemos[0]))
            const expected = driver.memory.observation.afterReloadStored.hypaV3Data.value
            assert.deepEqual(expected.summaries, [older, boundary])
            assert.deepEqual(window.prompt.slice(1, -1).map(row => row.content),
                seed.messages.slice(window.boundaryIndex + 1, -1).map(row => row.data.split(':')[0] + '.'))
            seeded = true
        }
        driver.startApp = async () => assert.ok(seeded)
        const reads = { complete: 0, windowed: 1, maxWindowRows: 64, earliestWindowStart: 0 }
        let observed = false
        driver.evaluate = async expression => {
            if (!expression.endsWith('end()')) return
            assert.ok(observed, 'Opening must wait for a completed body window, even after a request is issued')
            return { conversationReads: reads }
        }
        let pending = true
        driver.witness = async () => {
            if (pending) {
                pending = false
                return { conversationReads: { ...reads, maxWindowRows: 0, earliestWindowStart: null } }
            }
            observed = true
            return { conversationReads: reads }
        }
        await startScenario(driver, native ? 'HYPA-V3-WINDOW-NATIVE' : 'HYPA-V3-WINDOW-JS', 'http://127.0.0.1:1')
        assert.deepEqual(driver.memory.openingReads, reads)
    }
})

test('the HypaV3 body-read witness allows the row-zero save probe and bounds native delivery', () => {
    const reads = { complete: 0, windowed: 15, maxWindowRows: 64, earliestWindowStart: 0 }
    assert.deepEqual(verifyHypaWindowBodyReads(reads, 1544, true), { historicalRows: 1544, bodyRowsUpperBound: 960 })
    const enoughToCoverHistory = { ...reads, windowed: 25 }
    assert.throws(() => verifyHypaWindowBodyReads(enoughToCoverHistory, 1544, true), /could receive 1600 body rows/)
    assert.equal(verifyHypaWindowBodyReads(enoughToCoverHistory, 1544, false).bodyRowsUpperBound, 1600)
    for (const native of [false, true]) {
        assert.throws(() => verifyHypaWindowBodyReads({ ...reads, complete: 1 }, 1544, native), /complete conversation/)
        assert.throws(() => verifyHypaWindowBodyReads({ ...reads, maxWindowRows: 65 }, 1544, native), /one viewport page/)
    }
})

test('the history witness rejects a complete request, gaps and the wrong endpoint of the suffix', () => {
    const turns = indices => indices.map(index => ({ content: `History turn ${index}.` }))
    assert.equal(verifyHistorySuffix(turns([77, 78, 79])), 77)
    assert.throws(() => verifyHistorySuffix(turns(Array.from({ length: 80 }, (_, index) => index))), /omits the oldest turn/)
    for (const indices of [[0, 78, 79], [77, 79], [77, 78], [79, 78]]) {
        assert.throws(() => verifyHistorySuffix(turns(indices)), /contiguous recent suffix/)
    }
})

test('UNSUPPORTED requires its seeded refusal and names a lifted refusal as a stale trigger', () => {
    const reservation = (result, state = 'resolved') => ({ events: [event('native_generation_host_init', null),
        event('native_generation_reserve_ollama', result, state)] })
    verifyUnsupportedReservation(reservation({ unsupported: 'regex.engine' }))
    for (const [witness, observed] of [[reservation({ ticket }), 'a reserved ticket'],
        [reservation({ unsupported: 'requestRetrys' }), 'refusal requestRetrys'],
        [reservation(null, 'rejected'), 'a rejected reservation'], [{ events: [] }, 'a missing reservation']]) {
        assert.throws(() => verifyUnsupportedReservation(witness),
            new RegExp(`Stale UNSUPPORTED trigger: expected refusal regex\\.engine, observed ${observed}`))
    }
})

test('an unheld native completion fails on a renderer cancellation or a non-completed phase', () => {
    verifyUnheldCompletion(before(), status)
    const cancelled = before()
    cancelled.events.push(event('native_generation_cancel', { ticket, phase: 'cancelled', cancelDecision: 'authority' }))
    assert.throws(() => verifyUnheldCompletion(cancelled, { ...status, phase: 'cancelled' }),
        /cancelled an unheld native completion \(resolved cancelled\/authority\)/)
    assert.throws(() => verifyUnheldCompletion(before(), { ...status, phase: 'failed' }), /unheld native reply completes/)
})

test('the history positive requires a measured history entry while existing JS-zero and native-zero controls stay strict', () => {
    const enabled = jsSnapshot()
    const disabled = jsSnapshot(false)
    verifyJsControl(enabled, jsManifest, { historyLimit: true })
    verifyJsControl(disabled, jsManifest)
    assert.throws(() => verifyJsControl(disabled, jsManifest, { historyLimit: true }), /history-window positive control/)
    assert.throws(() => verifyJsControl(enabled, jsManifest), /history limit disabled/)
    const missing = structuredClone(enabled)
    delete missing.counts['send.history-window']
    assert.throws(() => verifyJsControl(missing, jsManifest), /entry-counts/)
    assert.throws(() => assertNoJsProcessing(enabled, jsManifest), /js-processing/)
    const native = installExecutionProfile(jsManifest, {})
    native.begin(jsManifest.identity)
    native.enter(jsManifest.identity, 'send.entry')
    assertNoJsProcessing(native.end(jsManifest.identity), jsManifest)
})

function jsRestartBoundary({ changedRows = false, native = false, processing = false, scan = true, scanPending = false, active = [], identity = jsManifest.identity } = {}) {
    const rows = [{ chatId: 'earlier', role: 'user', data: 'Earlier question', metadata: { time: 1 } },
        { chatId: 'reply', role: 'char', data: 'Synthetic JS history reply.' }]
    const profile = installExecutionProfile(jsManifest, {})
    const witness = installCommandWitness({ invoke: async command => command === 'native_generation_active'
        ? scanPending ? new Promise(() => {}) : active : status })
    const state = { visible: null }
    return { rows, output: rows[1], state, driver: {
        async begin() { profile.begin(jsManifest.identity); witness.begin() },
        async startApp() {
            if (scan) {
                const activeScan = witness.invoke('native_generation_active', {})
                if (!scanPending) await activeScan
            }
            if (native) await witness.invoke('native_generation_execute', { ticket })
            if (processing) profile.enter(jsManifest.identity, 'send.preparation')
        },
        async messages() { const value = structuredClone(rows); if (changedRows) value[0].metadata.time = 2; return value },
        async shown(chatId, data) { state.visible = { chatId, data } },
        async profile(end) { assert.equal(end, true); return { ...profile.end(jsManifest.identity), identity } },
        async witness() { return witness.snapshot() },
    } }
}

test('JS history restart retains full ordered rows, visible reply, raw zero-processing profile and empty native active scan', async () => {
    const boundary = jsRestartBoundary()
    const evidence = await verifyJsRestart(boundary.driver, jsManifest, jsSnapshot(), boundary.rows, boundary.output)
    assert.deepEqual(boundary.state.visible, { chatId: boundary.output.chatId, data: boundary.output.data })
    assert.equal(evidence.rowsVerified, true)
    assert.equal(evidence.snapshot.counts['send.entry']['allowed-webview'], 0)
    assert.equal(evidence.witness.events.length, 1)
    assert.equal(evidence.witness.events[0].command, 'native_generation_active')
    assert.deepEqual(evidence.witness.events[0].result, [])
})

test('JS history restart rejects earlier-row changes, native execution, generation processing and foreign observers', async () => {
    for (const [options, expected] of [[{ changedRows: true }, /rows survive actual app restart/],
        [{ native: true }, /permits only empty native active scans/],
        [{ scan: false }, /observes an empty native active scan/], [{ active: [status] }, /permits only empty native active scans/],
        [{ scanPending: true }, /permits only empty native active scans/], [{ active: null }, /permits only empty native active scans/],
        [{ processing: true }, /performs no generation processing/],
        [{ identity: 'other-profile' }, /observation-identity/]]) {
        const boundary = jsRestartBoundary(options)
        await assert.rejects(verifyJsRestart(boundary.driver, jsManifest, jsSnapshot(), boundary.rows, boundary.output), expected)
    }
})


const loreFixtureSource = readFileSync(new URL('../../fixtures/native-generation/ollama-text.json', import.meta.url), 'utf8')
function loreOracleBoundary(caseId = 'lore-global-local-state') {
    const fixture = JSON.parse(loreFixtureSource)
    const source = fixture.cases.find(entry => entry.id === caseId)
    assert.ok(source, 'Expected actual oracle input case')
    const assignments = (caseId === 'module-selected-order'
        ? ['__internal_ka_selected-b', '__internal_ka_selected-a', '__internal_ka_selected-c']
        : ['__internal_ka_global', '__internal_da_local']).map(name => ({ name, value: 'true' }))
    const state = { preserve: 'value', ...Object.fromEntries(assignments.map(({ name, value }) => ['$' + name, value])) }
    const expected = { id: source.id, body: JSON.stringify({ model: 'synthetic-model',
        messages: [{ role: 'system', content: 'Local reads true.' }], stream: false }),
        prepared: { messages: [{ role: 'system', content: 'Local reads true.' }] }, output: { text: source.expectedOutput },
        database: { ...fixture.root, ...source.root, botPresets: [{ ...fixture.preset, ...source.preset }],
            characters: [{ ...fixture.character, ...source.character, chats: [{ ...fixture.conversation,
                ...source.conversation, message: fixture.messages }] }] },
        loreObservation: { assignments, requestScriptstate: state, storedScriptstate: { ...state } } }
    const oracle = { schema: 1, fixtureSha256: createHash('sha256').update(loreFixtureSource).digest('hex'),
        cases: fixture.cases.map(entry => entry.id === source.id ? expected : { id: entry.id }) }
    return { oracle, expected, lore: qualifyLoreOracle(oracle, loreFixtureSource, caseId) }
}

test('lore oracle qualification rejects stale input, incomplete identities and missing observed keep/dont outcomes', () => {
    const { oracle } = loreOracleBoundary()
    assert.equal(qualifyLoreOracle(oracle).caseId, 'lore-global-local-state')
    for (const change of [value => { value.fixtureSha256 = 'stale' },
        value => { value.cases.pop() }, value => { value.cases.reverse() },
        value => { value.cases.find(entry => entry.id === 'lore-global-local-state').output.text = 'false|true' },
        value => { delete value.cases.find(entry => entry.id === 'lore-global-local-state').loreObservation.requestScriptstate.$__internal_ka_global },
        value => { value.cases.find(entry => entry.id === 'lore-global-local-state').loreObservation.storedScriptstate.preserve = 'changed' },
        value => { value.cases.find(entry => entry.id === 'lore-global-local-state').loreObservation.assignments.reverse() }]) {
        const changed = structuredClone(oracle)
        change(changed)
        assert.throws(() => qualifyLoreOracle(changed), /Lore oracle/)
    }
})

test('lore request verifier requires the actual TS request bytes and one request, while module fallback requires module content', () => {
    const { lore } = loreOracleBoundary()
    const request = { method: 'POST', url: '/api/chat', text: lore.expected.body, json: JSON.parse(lore.expected.body) }
    verifyLoreRequest([request], lore)
    assert.throws(() => verifyLoreRequest([request, request], lore), /exactly one fixture request/)
    assert.throws(() => verifyLoreRequest([{ ...request, text: request.text.replace('true', 'false') }], lore), /request bytes match real TS Send/)
    assert.throws(() => verifyLoreRequest([request], lore, 'Selected module lore.'), /Selected module reaches the JS request/)
    const moduleRequest = { ...request, json: { ...request.json,
        messages: [...request.json.messages, { role: 'system', content: 'Selected module lore.' }] } }
    verifyLoreRequest([moduleRequest], lore, 'Selected module lore.')
    assert.throws(() => verifyLoreRequest([{ ...moduleRequest, json: { ...moduleRequest.json, stream: true } }], lore, 'Selected module lore.'))
})

test('lore stored-map evidence rejects lost, wrongly typed or unrelated changed state at Issued, completion and restart', () => {
    const { lore } = loreOracleBoundary()
    for (const phase of ['issued', 'terminal', 'restart']) {
        const conversation = { scriptstate: structuredClone(lore.expected.loreObservation.storedScriptstate) }
        verifyLoreState(conversation, lore, phase)
        for (const change of [state => { delete state.$__internal_ka_global },
            state => { state.$__internal_da_local = true }, state => { state.preserve = 'changed' }]) {
            const changed = structuredClone(conversation)
            change(changed.scriptstate)
            assert.throws(() => verifyLoreState(changed, lore, phase), /full stored variable map/)
        }
    }
})

test('lore proof requires the scriptstate unit and preserves real generic receipt identities', () => {
    const effects = [{ requestId: 'preparation', intentDigest: 'digest', receiptRevision: 3 }]
    const keys = [['root', 'statics'], ['character', 'character', 'lastInteraction'],
        ['conversation', 'character', 'conversation', 'lastMemory'], ['conversation', 'character', 'conversation', 'scriptstate']].map(key => JSON.stringify(key))
    const issued = { at: 'issued', outputMessageId: null, affectedUnitKeys: keys, receipts: { effects, output: null } }
    const completed = { receipts: { effects: structuredClone(effects) } }
    verifyLoreReceipts(completed, issued)
    assert.throws(() => verifyLoreReceipts(completed, { ...issued, affectedUnitKeys: keys.slice(0, -1) }), /includes stored variable effects/)
    assert.throws(() => verifyLoreReceipts({ receipts: { effects: [] } }, issued), /receipt identities survive completion/)
    assert.throws(() => verifyLoreReceipts({ receipts: { effects: [{ ...effects[0], receiptRevision: 4 }] } }, issued), /receipt identities survive completion/)
})

function loreSeedBoundary() {
    const stored = {}
    const driver = new UiDriver(null, jsManifest)
    driver.invoke = async (command, args = {}) => {
        if (command === 'pds_open') return { revision: 0 }
        if (command === 'pds_replace_begin') return { stagingId: 'synthetic' }
        if (command === 'pds_replace_put_root') stored.root = structuredClone(args.root)
        if (command === 'pds_replace_put_presets') stored.presets = structuredClone(args.presets)
        if (command === 'pds_replace_add_characters') stored.characters = structuredClone(args.characters)
        if (command === 'pds_replace_commit') stored.committed = true
        return {}
    }
    return { stored, driver }
}

test('lore seed preserves captured root-owned budget and lore before a real composer submission', async () => {
    for (const selected of [false, true]) {
        const { lore } = loreOracleBoundary()
        if (selected) lore.module = { id: 'unselected-lore-module', lorebook: [{ content: 'Selected module lore.' }] }
        const { stored, driver } = loreSeedBoundary()
        await driver.seed('http://127.0.0.1:1', true, false, false, lore)
        assert.equal(stored.root.loreBookToken, 200)
        assert.equal(stored.presets[0].loreBookToken, 0)
        assert.deepEqual(stored.characters[0].globalLore, lore.expected.database.characters[0].globalLore)
        assert.deepEqual(stored.characters[0].chats[0].localLore, lore.expected.database.characters[0].chats[0].localLore)
        assert.deepEqual(stored.characters[0].chats[0].message, lore.expected.database.characters[0].chats[0].message.slice(0, -1))
        assert.equal(stored.characters[0].chats[0].message.some(message => message.data === lore.input), false)
        assert.deepEqual(stored.root.enabledModules, selected ? ['unselected-lore-module'] : [])
    }
})

test('module fallback preserves ordered history and rejects extra output, changed prior rows or extra composer submissions', () => {
    const { lore } = loreOracleBoundary()
    const beforeRows = structuredClone(lore.expected.database.characters[0].chats[0].message.slice(0, -1))
    const composer = { role: 'user', data: lore.input, chatId: 'composer-generated', time: 123 }
    const output = { role: 'char', data: lore.expected.output.text, chatId: 'output-generated', time: 456 }
    const rows = [...beforeRows, composer, output]
    assert.deepEqual(verifyLoreModuleRows(rows, beforeRows, lore), output)
    assert.throws(() => verifyLoreModuleRows([...rows, { ...output, chatId: 'duplicate-output' }], beforeRows, lore),
        /one composer row and one output/)
    const changedPrefix = structuredClone(rows)
    changedPrefix[0].data = 'Changed earlier question.'
    assert.throws(() => verifyLoreModuleRows(changedPrefix, beforeRows, lore), /preserves exact ordered pre-Send rows/)
    assert.throws(() => verifyLoreModuleRows([...beforeRows, composer, { ...composer, chatId: 'duplicate-composer' }, output], beforeRows, lore),
        /one composer row and one output/)
})

test('selected-module refusal rejects a ticket or another refusal instead of accepting a stale control', () => {
    const witness = unsupported => ({ events: [event('native_generation_reserve_ollama', { unsupported })] })
    verifyUnsupportedReservation(witness('modules'), 'modules', 'LORE-MODULE')
    assert.throws(() => verifyUnsupportedReservation({ events: [event('native_generation_reserve_ollama', { unsupported: 'modules', ticket })] },
        'modules', 'LORE-MODULE'), /a reserved ticket/)
    assert.throws(() => verifyUnsupportedReservation(witness('fallbackModels'), 'modules', 'LORE-MODULE'), /Stale LORE-MODULE trigger/)
    assert.throws(() => verifyUnsupportedReservation({ events: [event('native_generation_reserve_ollama', { ticket })] },
        'modules', 'LORE-MODULE'), /a reserved ticket/)
})


async function withLoreOracleBoundary(oracle, run) {
    const source = JSON.stringify(oracle)
    const directory = mkdtempSync(join(tmpdir(), 'risunest-module-route-'))
    const file = join(directory, 'oracle.json')
    const previous = Object.fromEntries(['RISUNEST_OLLAMA_PREPARATION_ORACLE', 'RISUNEST_OLLAMA_PREPARATION_ORACLE_SHA256']
        .map(key => [key, process.env[key]]))
    writeFileSync(file, source)
    try {
        process.env.RISUNEST_OLLAMA_PREPARATION_ORACLE = file
        process.env.RISUNEST_OLLAMA_PREPARATION_ORACLE_SHA256 = createHash('sha256').update(source).digest('hex')
        return await run()
    } finally {
        for (const [key, value] of Object.entries(previous)) {
            if (value === undefined) delete process.env[key]
            else process.env[key] = value
        }
        unlinkSync(file)
        rmdirSync(directory)
    }
}

test('module fallback startup selects a genuine unsupported caption before the real product starts', async () => {
    const { oracle } = loreOracleBoundary()
    await withLoreOracleBoundary(oracle, async () => {
        const { stored, driver } = loreSeedBoundary()
        driver.startApp = async () => {
            assert.equal(stored.committed, true)
            assert.deepEqual(stored.root.enabledModules, ['unselected-lore-module'])
            assert.equal(stored.root.modules[0].customModuleToggle, 'synthetic=Synthetic module caption=caption')
            assert.equal(stored.root.modules[0].lorebook[0].content, 'Unselected module lore.')
            stored.started = true
        }
        await startScenario(driver, 'LORE-MODULE', 'http://127.0.0.1:1')
        assert.equal(stored.started, true)
    })
})

test('MODULE oracle keeps its own exact write order and map while the LORE default rejects that row', () => {
    const { oracle, expected } = loreOracleBoundary('module-selected-order')
    assert.equal(qualifyLoreOracle(oracle, loreFixtureSource, 'module-selected-order').caseId, 'module-selected-order')
    assert.throws(() => qualifyLoreOracle(oracle, loreFixtureSource, 'literal-groups'), /Qualified lore\/module oracle case/)
    const missing = structuredClone(oracle)
    missing.cases = missing.cases.filter(entry => entry.id !== 'module-selected-order')
    assert.throws(() => qualifyLoreOracle(missing, loreFixtureSource, 'module-selected-order'), /complete case identities/)
    for (const change of [value => { value.loreObservation.assignments.reverse() },
        value => { value.loreObservation.requestScriptstate['$__internal_ka_poison'] = 'true' },
        value => { delete value.loreObservation.storedScriptstate['$__internal_ka_selected-b'] }]) {
        const changed = structuredClone(oracle)
        change(changed.cases.find(entry => entry.id === 'module-selected-order'))
        assert.throws(() => qualifyLoreOracle(changed, loreFixtureSource, 'module-selected-order'), /Lore oracle|Module oracle/)
    }
    const misplaced = structuredClone(oracle)
    misplaced.cases[misplaced.cases.findIndex(entry => entry.id === 'lore-global-local-state')] = { ...structuredClone(expected), id: 'lore-global-local-state' }
    assert.throws(() => qualifyLoreOracle(misplaced), /Lore oracle/)
})

test('MODULE startup preserves captured library order and all selection sources instead of the one-module fallback overlay', async () => {
    const { oracle, lore } = loreOracleBoundary('module-selected-order')
    const captured = lore.expected.database
    await withLoreOracleBoundary(oracle, async () => {
        const { stored, driver } = loreSeedBoundary()
        driver.startApp = async () => {
            assert.equal(stored.committed, true)
            assert.deepEqual(stored.root.modules, captured.modules)
            assert.deepEqual(stored.root.enabledModules, captured.enabledModules)
            assert.equal(stored.root.moduleIntergration, captured.moduleIntergration)
            assert.equal(stored.presets[0].moduleIntergration, captured.botPresets[0].moduleIntergration)
            assert.equal(stored.root.selectedPersona, captured.selectedPersona)
            assert.deepEqual(stored.root.personas, captured.personas)
            assert.deepEqual(stored.characters[0].modules, captured.characters[0].modules)
            assert.deepEqual(stored.characters[0].chats[0].modules, captured.characters[0].chats[0].modules)
            assert.equal(stored.characters[0].chats[0].bindedPersona, captured.characters[0].chats[0].bindedPersona)
            assert.deepEqual(stored.characters[0].chats[0].message, captured.characters[0].chats[0].message.slice(0, -1))
            stored.started = true
        }
        await startScenario(driver, 'MODULE', 'http://127.0.0.1:1')
        assert.equal(stored.started, true)
    })
})


function triggerOracleBoundary() {
    const fixture = JSON.parse(loreFixtureSource)
    const database = (entry, messages = fixture.messages) => ({ ...fixture.root, ...entry.root, botPresets: [{ ...fixture.preset, ...entry.preset }],
        characters: [{ ...fixture.character, ...entry.character, chats: [{ ...fixture.conversation, ...entry.conversation, message: structuredClone(messages) }] }] })
    const prompt = [{ role: 'system', content: 'Synthetic trigger prompt.' }]
    const sendRow = (id, state, note, storedMessages = fixture.messages, messages = prompt) => {
        const source = fixture.cases.find(entry => entry.id === id)
        return { id, body: JSON.stringify({ model: 'synthetic-model', messages, stream: false }), prepared: { messages },
            output: { text: source.expectedOutput }, database: database(source), triggerObservation: { requestScriptstate: { ...state },
                storedScriptstate: { ...state }, storedNote: note, storedMessages: structuredClone(storedMessages) } }
    }
    const base = { preserve: 'value' }
    const luaPrompt = JSON.parse(readFileSync(new URL('../../fixtures/rust-core/prompt/ollama-text.expected.json', import.meta.url), 'utf8'))
        .cases.find(row => row.id === 'lua-edit-request-listener').result.messages
    const authorNote = { role: 'system', content: fixture.conversation.note }
    const rows = {
        'lua-edit-request-listener': sendRow('lua-edit-request-listener', { ...base, $requestLength: '10' }, fixture.conversation.note,
            fixture.messages, luaPrompt),
        'lua-module-trigger': sendRow('lua-module-trigger',
            { ...base, $moduleLua: 'character>first:nil>second' }, fixture.conversation.note),
        'lua-module-edit-request': sendRow('lua-module-edit-request', { ...base, $briefCount: '3', $requestModule: 'selected' },
            fixture.conversation.note, fixture.messages, [{ ...authorNote, content: authorNote.content + ' [selected module request] 3: selected scene / as Synthetic character / for Synthetic user / Synthetic persona.' }]),
        'lua-module-edit-request-deselected': sendRow('lua-module-edit-request-deselected', base,
            fixture.conversation.note, fixture.messages, [authorNote]),
        'trigger-decline-module-trigger': sendRow('trigger-decline-module-trigger', { ...base, $moduleRan: 'yes' }, fixture.conversation.note),
        'trigger-module-deselected': sendRow('trigger-module-deselected', base, fixture.conversation.note),
        'trigger-setvar-string': sendRow('trigger-setvar-string',
            { ...base, $count: '10', $greeting: 'hello Synthetic character', $copied: 'hello Synthetic character' }, fixture.conversation.note),
        'trigger-author-note': sendRow('trigger-author-note', { ...base, $before: 'Old author note.', $after: 'Trigger author note.' }, 'Trigger author note.'),
        'trigger-decline-command': sendRow('trigger-decline-command', { ...base, $commandRan: 'yes', $afterCommand: 'yes' }, fixture.conversation.note),
    }
    const stop = { id: 'trigger-stop', outcome: 'stop', requests: 0, body: null, error: null,
        database: database(fixture.effects.find(entry => entry.id === 'trigger-stop'), fixture.effectMessages),
        triggerObservation: { requestScriptstate: null, storedScriptstate: { ...base, $stopped: 'true', $afterStop: 'still-runs' },
            storedNote: fixture.conversation.note, storedMessages: [] } }
    const oracle = { schema: 1, fixtureSha256: createHash('sha256').update(loreFixtureSource).digest('hex'),
        cases: fixture.cases.map(entry => rows[entry.id] ?? { id: entry.id }),
        effects: fixture.effects.map(entry => entry.id === 'trigger-stop' ? stop : { id: entry.id }) }
    return { oracle, fixture, trigger: name => qualifyTriggerOracle(oracle, loreFixtureSource, name) }
}
const triggerNames = ['TRIGGER-VAR', 'TRIGGER-NOTE', 'TRIGGER-DECLINE', 'TRIGGER-STOP', 'LUA-REQUEST',
    'LUA-MODULE-START', 'LUA-MODULE-REQUEST', 'LUA-MODULE-DESELECTED', 'TRIGGER-MODULE-START', 'TRIGGER-MODULE-DESELECTED']

test('trigger oracle qualification takes each refusal from its fixture row and rejects stale or incomplete oracle rows', () => {
    const { oracle, fixture, trigger } = triggerOracleBoundary()
    const qualified = Object.fromEntries(triggerNames.map(name => [name, trigger(name)]))
    assert.deepEqual(Object.values(qualified).map(value => [value.caseId, value.decline]), [['trigger-setvar-string', null],
        ['trigger-author-note', null], ['trigger-decline-command', 'triggers'], ['trigger-stop', null], ['lua-edit-request-listener', null],
        ['lua-module-trigger', null], ['lua-module-edit-request', null], ['lua-module-edit-request-deselected', null],
        ['trigger-decline-module-trigger', null], ['trigger-module-deselected', null]])
    assert.deepEqual(qualified['TRIGGER-VAR'].units, ['scriptstate'])
    assert.deepEqual(qualified['TRIGGER-MODULE-START'].units, ['scriptstate'])
    assert.deepEqual(qualified['TRIGGER-STOP'].units, ['scriptstate'])
    assert.deepEqual(qualified['TRIGGER-NOTE'].units, ['scriptstate', 'note'])
    assert.equal(qualified['TRIGGER-DECLINE'].input, fixture.messages.at(-1).data)
    assert.deepEqual(qualified['TRIGGER-STOP'].triggerscript, fixture.effects.find(entry => entry.id === 'trigger-stop').character.triggerscript)
    const row = (value, id) => value.cases.find(entry => entry.id === id) ?? value.effects.find(entry => entry.id === id)
    for (const [name, change, expected = /Trigger oracle/] of [['TRIGGER-VAR', value => { value.fixtureSha256 = 'stale' }],
        ['TRIGGER-STOP', value => { value.effects.shift() }],
        ['TRIGGER-VAR', value => { delete row(value, 'trigger-setvar-string').triggerObservation.storedScriptstate }],
        ['TRIGGER-NOTE', value => { row(value, 'trigger-author-note').triggerObservation.storedNote = 'Old author note.' }],
        ['TRIGGER-DECLINE', value => { row(value, 'trigger-decline-command').output.text = 'no|no' }],
        ['TRIGGER-STOP', value => { row(value, 'trigger-stop').requests = 1 }],
        ['LUA-REQUEST', value => { delete row(value, 'lua-edit-request-listener').triggerObservation.requestScriptstate.$requestLength }, /writes its request length before dispatch/],
        ['LUA-MODULE-START', value => { row(value, 'lua-module-trigger').triggerObservation.storedScriptstate.$moduleLua += '>duplicate' }, /expected stored variables/],
        ['LUA-MODULE-REQUEST', value => { delete row(value, 'lua-module-edit-request').triggerObservation.storedScriptstate.$briefCount }, /expected stored variables/],
        ['LUA-MODULE-REQUEST', value => { row(value, 'lua-module-edit-request').body = row(value, 'lua-module-edit-request-deselected').body }, /appends its text once/],
        ['LUA-MODULE-DESELECTED', value => { row(value, 'lua-module-edit-request-deselected').triggerObservation.requestScriptstate.$requestModule = 'selected' }, /leaves the request variables unchanged/],
        ['TRIGGER-MODULE-START', value => { row(value, 'trigger-decline-module-trigger').triggerObservation.storedScriptstate.$moduleRan = 'no' }, /expected stored variables/],
        ['TRIGGER-MODULE-DESELECTED', value => { row(value, 'trigger-module-deselected').triggerObservation.storedScriptstate.$moduleRan = 'yes' }, /leaves the stored variables unchanged/],
        ['TRIGGER-STOP', value => { row(value, 'trigger-stop').triggerObservation.jsonUnsafe = [{ at: 'storedScriptstate.$x', value: 'undefined' }] }]]) {
        const changed = structuredClone(oracle)
        change(changed)
        assert.throws(() => qualifyTriggerOracle(changed, loreFixtureSource, name), expected)
    }
    // A refused row whose fixture stops naming a refusal no longer qualifies as the refusal scenario.
    const lifted = JSON.parse(loreFixtureSource)
    delete lifted.cases.find(entry => entry.id === 'trigger-decline-command').decline
    const liftedSource = JSON.stringify(lifted)
    const relabeled = { ...structuredClone(oracle), fixtureSha256: createHash('sha256').update(liftedSource).digest('hex') }
    assert.throws(() => qualifyTriggerOracle(relabeled, liftedSource, 'TRIGGER-DECLINE'), /runs natively or names its refusal/)
    // A stop row whose fixture names a refusal again no longer qualifies as the native stop scenario.
    const declined = JSON.parse(loreFixtureSource)
    declined.effects.find(entry => entry.id === 'trigger-stop').decline = 'trigger-stop-sending'
    const declinedSource = JSON.stringify(declined)
    const redeclined = { ...structuredClone(oracle), fixtureSha256: createHash('sha256').update(declinedSource).digest('hex') }
    assert.throws(() => qualifyTriggerOracle(redeclined, declinedSource, 'TRIGGER-STOP'), /runs natively or names its refusal/)
    assert.throws(() => qualifyTriggerOracle(oracle, loreFixtureSource, 'LORE'), /Qualified trigger oracle scenario/)
})

test('trigger stored maps are compared whole per phase, and the stored author note at every phase', () => {
    const { trigger } = triggerOracleBoundary()
    for (const name of ['TRIGGER-VAR', 'TRIGGER-NOTE', 'LUA-MODULE-DESELECTED']) {
        const qualified = trigger(name)
        const observation = qualified.expected.triggerObservation
        // Issued compares the map the request was built with, the later phases the stored map.
        observation.requestScriptstate = { ...observation.requestScriptstate, $requestOnly: 'synthetic' }
        for (const phase of ['issued', 'terminal', 'restart']) {
            const conversation = { scriptstate: structuredClone(observation[phase === 'issued' ? 'requestScriptstate' : 'storedScriptstate']),
                note: observation.storedNote }
            verifyTriggerState(conversation, qualified, phase)
            for (const change of [state => { state.preserve = 'changed' }, state => { delete state.preserve },
                state => { state.$extra = 'synthetic' }]) {
                const changed = structuredClone(conversation)
                change(changed.scriptstate)
                assert.throws(() => verifyTriggerState(changed, qualified, phase), new RegExp(`Trigger ${phase} full stored variable map`))
            }
            const other = { ...conversation, scriptstate: structuredClone(observation[phase === 'issued' ? 'storedScriptstate' : 'requestScriptstate']) }
            assert.throws(() => verifyTriggerState(other, qualified, phase), /full stored variable map/)
            assert.throws(() => verifyTriggerState({ ...conversation, note: 'Old author note.' }, qualified, phase),
                new RegExp(`Trigger ${phase} stored author note`))
        }
    }
})

test('trigger receipts require the scriptstate unit, the note unit for an author note write, and surviving effect receipts', () => {
    const effects = [{ requestId: 'preparation', intentDigest: 'digest', receiptRevision: 3 },
        { requestId: 'variables', intentDigest: 'digest-2', receiptRevision: 4 }]
    const unit = name => JSON.stringify(['conversation', 'character', 'conversation', name])
    const keys = [JSON.stringify(['root', 'statics']), JSON.stringify(['character', 'character', 'lastInteraction']),
        unit('scriptstate'), unit('note'), unit('lastMemory')]
    const issued = { at: 'issued', outputMessageId: null, affectedUnitKeys: keys, receipts: { effects, output: null } }
    const completed = { receipts: { effects: structuredClone(effects) } }
    for (const units of [['scriptstate'], ['scriptstate', 'note']]) verifyTriggerReceipts(completed, issued, units)
    const without = name => ({ ...issued, affectedUnitKeys: keys.filter(key => key !== unit(name)) })
    assert.throws(() => verifyTriggerReceipts(completed, without('scriptstate'), ['scriptstate']), /conversation scriptstate unit/)
    assert.throws(() => verifyTriggerReceipts(completed, without('note'), ['scriptstate', 'note']), /conversation note unit/)
    assert.throws(() => verifyTriggerReceipts({ receipts: { effects: effects.slice(0, 1) } }, issued, ['scriptstate']), /survive completion/)
    assert.throws(() => verifyTriggerReceipts(completed, issued, []), /name their conversation units/)
})

test('trigger requests carry the real TS bytes once under the trigger labels', () => {
    const qualified = triggerOracleBoundary().trigger('TRIGGER-VAR')
    const request = { method: 'POST', url: '/api/chat', text: qualified.expected.body, json: JSON.parse(qualified.expected.body) }
    verifyLoreRequest([request], qualified, null, 'Trigger')
    assert.throws(() => verifyLoreRequest([request, request], qualified, null, 'Trigger'), /Trigger sends exactly one fixture request/)
    assert.throws(() => verifyLoreRequest([{ ...request, text: request.text.replace('trigger', 'other') }], qualified, null, 'Trigger fallback'),
        /Trigger fallback request bytes match real TS Send/)
})

test('trigger rows keep the earlier rows TS stored, one composer row and the TS output', () => {
    const { trigger } = triggerOracleBoundary()
    for (const name of ['TRIGGER-VAR', 'TRIGGER-DECLINE']) {
        const qualified = trigger(name)
        const earlier = structuredClone(qualified.expected.triggerObservation.storedMessages.slice(0, -1))
        const composer = { role: 'user', data: qualified.input, chatId: 'composer-generated', time: 1 }
        const output = { role: 'char', data: qualified.expected.output.text, chatId: 'output-generated' }
        const rows = [...earlier, composer, output]
        assert.deepEqual(verifyTriggerRows(rows, qualified), output)
        for (const [changed, expected] of [[[...rows, { ...output, chatId: 'second-output' }], /one composer row and one output/],
            [[{ ...earlier[0], data: 'Changed earlier row.' }, ...rows.slice(1)], /earlier rows TS stored/],
            [[...earlier, composer, { ...output, data: 'Other output.' }], /stores the TS output/],
            [[...earlier, { ...composer, data: 'Other composer text.' }, output], /stores the composer row/]]) {
            assert.throws(() => verifyTriggerRows(changed, qualified), expected)
        }
    }
    // The earlier rows are the ones TS stored, so seeded rows a TS trigger edited do not satisfy it.
    const decline = trigger('TRIGGER-DECLINE')
    const seeded = decline.expected.database.characters[0].chats[0].message.slice(0, -1)
    decline.expected.triggerObservation.storedMessages[0] = { ...seeded[0], data: 'Edited by the TS trigger.' }
    assert.throws(() => verifyTriggerRows([...seeded, { role: 'user', data: decline.input }, { role: 'char', data: decline.expected.output.text }],
        decline), /earlier rows TS stored/)
})

test('a Lua trigger request compares every member and keeps message order when JSON key order differs', () => {
    const { trigger } = triggerOracleBoundary()
    const lua = trigger('LUA-REQUEST')
    const captured = JSON.parse(lua.expected.body)
    const reordered = { stream: captured.stream, messages: captured.messages.map(row => ({ content: row.content, role: row.role })),
        model: captured.model }
    const request = json => ({ method: 'POST', url: '/api/chat', json, text: JSON.stringify(json) })
    const options = { compareMembers: true }
    verifyLoreRequest([request(reordered)], lua, null, 'Trigger', options)
    assert.throws(() => verifyLoreRequest([request(reordered)], lua, null, 'Trigger'), /request bytes match/)
    assert.throws(() => verifyLoreRequest([request({ ...reordered, messages: reordered.messages.toReversed() })],
        lua, null, 'Trigger', options), /request members match/)
    const messages = reordered.messages.map((row, index) => index === reordered.messages.length - 1
        ? { ...row, content: 'Synthetic author note.' } : row)
    assert.throws(() => verifyLoreRequest([request({ ...reordered, messages })], lua, null, 'Trigger', options), /request members match/)
})

function startTriggerSnapshot(entries) {
    const profile = installExecutionProfile(jsManifest, {})
    profile.begin(jsManifest.identity)
    for (const [id, mode] of entries) profile.enter(jsManifest.identity, id, mode)
    return profile.end(jsManifest.identity)
}

test('the refused-effect fallback shows the JS start trigger beside the ordinary JS control', () => {
    verifyJsStartTrigger(startTriggerSnapshot([['send.entry'], ['triggers.mode', 'start']]))
    assert.throws(() => verifyJsStartTrigger(jsSnapshot(false)), /ran the start trigger/)
})

test('a stopped native Send ends Cancelled without dispatch, output or error, with trigger receipts and unchanged stored Memory', () => {
    const unit = name => JSON.stringify(['conversation', 'character', 'conversation', name])
    const stopped = { ticket, phase: 'cancelled', dispatch: 'none', output: 'none', pendingCommit: false, cancelDecision: null,
        failure: null, preparationError: null, stopped: true, messageId: 'reserved-output' }
    const stopProof = { ticket, at: 'cancelled', outputMessageId: null, failedWithOutput: false,
        affectedUnitKeys: [JSON.stringify(['root', 'statics']), JSON.stringify(['character', 'character', 'lastInteraction']),
            unit('scriptstate'), unit('note'), unit('lastMemory')],
        receipts: { normalization: null, output: null, effects: [{ requestId: 'variables', intentDigest: 'digest', receiptRevision: 4 }] } }
    verifyTriggerStopOutcome(stopped, stopProof, ['scriptstate'])
    for (const change of [{ phase: 'failed' }, { phase: 'completed' }, { dispatch: 'issued' }, { output: 'committed' }, { pendingCommit: true },
        { cancelDecision: 'user' }, { failure: { category: 'sdk', stage: 'prepare', field: null, httpStatus: null, sdkMessage: 'stop' } },
        { preparationError: { kind: 'invalid', field: 'stopSending' } }]) {
        assert.throws(() => verifyTriggerStopOutcome({ ...stopped, ...change }, stopProof, ['scriptstate']),
            /ends Cancelled without dispatch, output, cancel reason or error/, JSON.stringify(change))
    }
    // A cancellation that lands before execution leaves the same fields without the stop.
    assert.throws(() => verifyTriggerStopOutcome({ ...stopped, stopped: false }, stopProof, ['scriptstate']), /reports the stop/)
    for (const [change, expected] of [[{ at: 'issued' }, /terminal proof/], [{ ticket: otherTickets[0] }, /terminal proof/],
        [{ outputMessageId: 'reserved-output' }, /attaches no output/],
        [{ receipts: { ...stopProof.receipts, output: { receiptRevision: 5 } } }, /attaches no output/],
        [{ receipts: { ...stopProof.receipts, effects: [] } }, /keeps its trigger write receipts/],
        [{ affectedUnitKeys: stopProof.affectedUnitKeys.filter(key => key !== unit('scriptstate')) }, /conversation scriptstate unit/]]) {
        assert.throws(() => verifyTriggerStopOutcome(stopped, { ...stopProof, ...change }, ['scriptstate']), expected, JSON.stringify(change))
    }
    assert.throws(() => verifyTriggerStopOutcome(stopped, stopProof, []), /keeps its trigger write receipts/)

    const before = { lastMemory: 'message-a', supaMemoryData: 'message-a\nSynthetic retained Memory summary.' }
    for (const phase of ['settlement', 'restart']) {
        assert.deepEqual(verifyTriggerStopMemory({ ...before, scriptstate: { $stopped: 'true' } }, before, phase), before)
        assert.deepEqual(verifyTriggerStopMemory({}, {}, phase), {})
        for (const changed of [
            { ...before, lastMemory: 'message-b' },
            { ...before, supaMemoryData: 'Changed.' },
            { lastMemory: before.lastMemory },
            { supaMemoryData: before.supaMemoryData },
        ]) assert.throws(() => verifyTriggerStopMemory(changed, before, phase), /preserves stored Memory/)
        for (const field of Object.keys(before)) {
            assert.throws(() => verifyTriggerStopMemory({ [field]: null }, {}, phase), /preserves stored Memory/)
            assert.throws(() => verifyTriggerStopMemory({}, { [field]: null }, phase), /preserves stored Memory/)
        }
    }
})

test('the real product receives a stopped native Send Cancelled from its one execute and adopts its terminal proof', () => {
    const stopEvents = () => [event('native_generation_host_init', null), event('native_generation_reserve_ollama', { ticket }),
        event('native_generation_capture_witness', null), event('native_generation_execute', { ticket, phase: 'cancelled', dispatch: 'none' }),
        event('native_generation_proof', { ticket, at: 'cancelled' })]
    const witness = events => ({ events, blocked: null, active: true })
    verifyTriggerStopWitness(witness(stopEvents()), ticket)
    const changed = change => { const events = stopEvents(); change(events); return witness(events) }
    for (const [events, expected] of [
        [changed(events => { events[3].result.phase = 'running' }), /receives the stopped Send as Cancelled from execute/],
        [changed(events => { events[3].result.ticket = otherTickets[1] }), /receives the stopped Send as Cancelled from execute/],
        [changed(events => { events.push(event('native_generation_cancel', { ticket, phase: 'cancelled', cancelDecision: 'user' })) }), /never cancels/],
        [changed(events => { events.pop() }), /terminal adoption proof/],
        [changed(events => { events[4].result.at = 'issued' }), /terminal adoption proof/],
        [changed(events => { events.splice(3, 0, structuredClone(events[3])) }), /Only the real product Send issues execute/],
        [changed(events => { events.splice(1, 1) }), /native_generation_reserve_ollama/]]) {
        assert.throws(() => verifyTriggerStopWitness(events, ticket), expected)
    }
})

test('a stopped Send keeps the exact earlier rows and only the composer row', () => {
    const before = [{ role: 'user', data: 'Synthetic earlier question.', chatId: 'message-a' },
        { role: 'char', data: 'Synthetic earlier answer.', chatId: 'message-b' }]
    const composer = { role: 'user', data: 'Synthetic composer question.', chatId: 'composer' }
    verifyTriggerStopRows([...before, composer], before)
    assert.throws(() => verifyTriggerStopRows([...before, composer, { role: 'char', data: 'Synthetic native UI reply.', chatId: 'reply' }], before),
        /keeps only the composer row/)
    assert.throws(() => verifyTriggerStopRows([{ ...before[0], data: 'Changed.' }, before[1], composer], before), /preserves exact ordered earlier rows/)
    assert.throws(() => verifyTriggerStopRows([...before, { ...composer, role: 'char' }], before), /stores the composer row/)
})

test('trigger startup seeds the oracle row, or the stop trigger over the ordinary history, before the real product starts', async () => {
    const { oracle, fixture } = triggerOracleBoundary()
    await withLoreOracleBoundary(oracle, async () => {
        for (const name of triggerNames) {
            const stored = { settings: {} }
            const driver = new UiDriver(null, jsManifest)
            driver.invoke = async (command, args = {}) => {
                if (command === 'pds_open') return { revision: 0 }
                if (command === 'pds_replace_begin') return { stagingId: 'synthetic' }
                if (command === 'pds_replace_add_characters') stored.characters = structuredClone(args.characters)
                if (command === 'pds_replace_put_root') stored.root = structuredClone(args.root)
                if (command === 'pds_replace_commit') stored.committed = true
                if (command === 'pds_set_device_setting') stored.settings[args.key] = JSON.parse(args.value)
                return {}
            }
            driver.startApp = async () => {
                assert.equal(stored.committed, true, 'Synthetic data is committed before product startup')
                assert.equal(stored.settings.risuNestNativeOllamaGeneration, true)
                assert.equal(driver.trigger.scenario, name)
                const [character] = stored.characters
                if (name === 'TRIGGER-STOP') {
                    assert.deepEqual(character.triggerscript, fixture.effects.find(entry => entry.id === 'trigger-stop').character.triggerscript)
                    assert.deepEqual(character.chats[0].message.map(message => message.chatId), ['message-a', 'message-b'])
                    assert.deepEqual(character.chats[0].scriptstate, fixture.conversation.scriptstate)
                } else {
                    const database = driver.trigger.expected.database
                    const captured = database.characters[0]
                    assert.deepEqual([stored.root.modules, stored.root.enabledModules], [database.modules, database.enabledModules])
                    assert.deepEqual([character.modules, character.chats[0].modules], [captured.modules, captured.chats[0].modules])
                    if (name === 'LUA-MODULE-START') {
                        assert.deepEqual(stored.root.personas, database.personas)
                        assert.equal(character.chats[0].bindedPersona, captured.chats[0].bindedPersona)
                    }
                    assert.deepEqual(character.triggerscript, captured.triggerscript)
                    assert.deepEqual(character.chats[0].message, captured.chats[0].message.slice(0, -1))
                    assert.deepEqual([character.chats[0].scriptstate, character.chats[0].note], [captured.chats[0].scriptstate, captured.chats[0].note])
                }
                stored.started = true
            }
            await startScenario(driver, name, 'http://127.0.0.1:1')
            assert.equal(stored.started, true)
        }
    })
})
