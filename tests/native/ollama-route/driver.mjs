import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { createHash } from 'node:crypto'
import { isDeepStrictEqual } from 'node:util'
import { setTimeout as delay } from 'node:timers/promises'
import { assertNoJsProcessing } from '../execution-profile/profile.mjs'
import { CHAT_COMPLETIONS_PATH } from '../openaiFixture.mjs'
import { languageEnglish } from '../../../src/lang/en.ts'
import { hasStatusAfterIssuedProof } from './commandWitness.mjs'
import { coldModuleFilename, coldModuleScenario } from './launch.mjs'
import { rerollAutoContinueRows, rerollAutoContinueSettings, runRerollAutoContinueScenario } from './rerollAutoContinue.mjs'
import { nativeGateCases, nativeEntryScenarios, verifyNativeGateOutcome, verifyStaleNativeToken, cancelAtNativeGate } from './nativeControls.mjs'

const fixtureSource = readFileSync(new URL('../../fixtures/native-generation/ollama-text.json', import.meta.url), 'utf8')
const fixtureData = JSON.parse(fixtureSource)
const sha256 = value => createHash('sha256').update(value).digest('hex')
const responseFixturePath = 'tests/fixtures/native-generation/ollama-owner-response.json'
const responseFixture = readFileSync(new URL('../../fixtures/native-generation/ollama-owner-response.json', import.meta.url), 'utf8')
const outputData = JSON.parse(responseFixture)
const outputTriggerPath = 'tests/fixtures/native-generation/ollama-owner-output-triggers.json'
const outputTriggerFixture = readFileSync(new URL('../../fixtures/native-generation/ollama-owner-output-triggers.json', import.meta.url), 'utf8')
const rerollFixture = JSON.parse(readFileSync(new URL('../../fixtures/native-generation/ollama-reroll.json', import.meta.url), 'utf8'))
const continueFixture = JSON.parse(readFileSync(new URL('../../fixtures/native-generation/ollama-continue.json', import.meta.url), 'utf8'))
const autoContinueFixture = JSON.parse(readFileSync(new URL('../../fixtures/native-generation/ollama-auto-continue.json', import.meta.url), 'utf8'))
const coldModuleFixture = JSON.parse(readFileSync(new URL(`../../fixtures/ui/${coldModuleFilename}`, import.meta.url), 'utf8'))
const q = JSON.stringify
const reply = 'Synthetic native UI reply.'
const arrayCoercionDisplayedOutput = 'alpha ,7,nested,tail'
const input = 'Synthetic composer question.'
const edited = 'Synthetic edited question.'
const otherText = 'Synthetic other conversation.'
const characterId = 'character'
const conversationId = 'conversation'
const row = id => `[data-chat-id="${id}"]`
export const unsupportedRefusal = 'regex.engine'
export const unsupportedPattern = `${'(?:'.repeat(300)}<note>.*?</note>${')'.repeat(300)}`
// Start trigger rows of the real TS Send oracle. `units` are the conversation units the native variable receipt must name.
const triggerScenarios = {
    'TRIGGER-VAR': { caseId: 'trigger-setvar-string', native: true, units: ['scriptstate'] },
    'TRIGGER-NOTE': { caseId: 'trigger-author-note', native: true, units: ['scriptstate', 'note'] },
    'LUA-REQUEST': { caseId: 'lua-edit-request-listener', native: true, lua: true, units: ['scriptstate'] },
    'TRIGGER-MODULE-START': { caseId: 'trigger-decline-module-trigger', native: true, units: ['scriptstate'] },
    'TRIGGER-MODULE-DESELECTED': { caseId: 'trigger-module-deselected', native: true, unchanged: true },
    'LUA-MODULE-START': { caseId: 'lua-module-trigger', native: true, lua: true, units: ['scriptstate'] },
    'LUA-MODULE-REQUEST': { caseId: 'lua-module-edit-request', native: true, lua: true, units: ['scriptstate'] },
    'LUA-MODULE-DESELECTED': { caseId: 'lua-module-edit-request-deselected', native: true, lua: true, unchanged: true },
    'TRIGGER-DECLINE': { caseId: 'trigger-decline-command', native: false },
    'TRIGGER-STOP': { caseId: 'trigger-stop', native: true, units: ['scriptstate'] },
}
const responseScenarios = {
    'RESP-BRACES': 'output-braces-code',
    'RESP-SETVAR': 'output-late-unsupported',
    'RESP-OUTPUT-TRIGGER': 'output-trigger-parsed-reply',
    'RESP-LUA-OUTPUT': 'output-lua-listener-order',
    'RESP-LUA-TRIGGER': 'output-lua-trigger-windowed-error-prefix',
    'RESP-LUA-MODULE-OUTPUT': 'output-lua-module-listener-selected',
    'RESP-LUA-MODULE-TRIGGER': 'output-lua-module-trigger-selected',
    'RESP-LUA-MODULE-DESELECTED': 'output-lua-module-deselected',
}
const moduleOutputModes = {
    'RESP-LUA-MODULE-OUTPUT': 'listener',
    'RESP-LUA-MODULE-TRIGGER': 'trigger',
    'RESP-LUA-MODULE-DESELECTED': 'deselected',
}
const moodRowId = 'message-b'
const moodPrefix = 'Synthetic mood: '
const streamScenarios = {
    'STREAM-SUCC': 'plain',
    'STREAM-STOP': 'stop-before-2',
    'STREAM-STOP-EARLY': 'stop-before-0',
    'STREAM-FLUSH': 'plain',
    'STREAM-NAV': 'plain',
    'STREAM-EDIT': 'stop-before-2',
    'STREAM-RELOAD': 'plain',
    'STREAM-PERR': 'provider-error',
    'STREAM-KILL': 'output-regex',
}
const pluginOracleScenarios = ['PLUGIN-JS', 'PLUGIN-NATIVE', 'PLUGIN-EDITOUTPUT']
const providerScenarios = ['PLUG-PROV', 'PLUG-PROV-STOP', 'PLUG-PROV-FAIL', 'PLUG-PROV-STREAM', 'PLUG-PROV-STREAM-STOP']
const providerName = 'synthetic-route-provider'
const providerPartial = 'Synthetic native'
const pluginRoundTripScenarios = {
    'PLUG-REPL': 'forward',
    'PLUG-REPL-STOP': 'hang',
    'PLUG-REPL-THROW': 'throw',
    'PLUG-REPL-RELOAD': 'hang',
    'PLUG-AFTER': 'after',
}
const pluginSuffix = ' [synthetic editoutput]'
const replacerFailure = 'Synthetic beforeRequest failure.'
const replacerLost = 'Plugin sandbox terminated'
const pluginFixture = (editOutput, extra = '') => ({
    name: 'ollama-route-plugin-fixture', version: '3.0', enabled: true,
    arguments: {}, realArg: {}, customLink: [], argMeta: {},
    script: [
        "await Risuai.registerButton({ name: 'Synthetic plugin button', icon: '', iconType: 'none', id: 'ollama-route-test-button' }, () => {});",
        "await Risuai.registerSetting('Synthetic plugin setting', () => {}, '', 'none', 'ollama-route-test-setting');",
        ...(editOutput ? ["await Risuai.addRisuScriptHandler('editoutput', text => text + " + q(pluginSuffix) + ");"] : []),
        extra,
    ].filter(Boolean).join('\n'),
})
function pluginProviderFixture(name) {
    return pluginFixture(false, `
const scenario = ${q(name)};
const save = value => Risuai.pluginStorage.setItem('ollama-route-x1', value);
let entries = 0;
await Risuai.addProvider(${q(providerName)}, async (arg, signal) => {
    const observed = { entries: ++entries, mode: arg.mode, maxTokens: arg.max_tokens,
        composer: arg.prompt_chat.findLast(message => message.role === 'user')?.content };
    await save(observed);
    if (scenario === 'PLUG-PROV-FAIL') {
        if (entries === 1) throw new Error('First synthetic failure');
        return { success: false, content: 'Synthetic failure ' + entries };
    }
    if (scenario === 'PLUG-PROV-STOP') {
        return new Promise(resolve => {
            const stop = async () => {
                await save({ ...observed, aborted: true });
                resolve({ success: true, content: 'Too late' });
            };
            if (signal.aborted) stop();
            else signal.addEventListener('abort', stop, { once: true });
        });
    }
    if (!scenario.includes('STREAM')) return { success: true, content: ${q(reply)} };
    let pending = Promise.resolve();
    function record(field) {
        observed[field] = true;
        pending = pending.then(() => save({ ...observed }));
        return pending;
    }
    signal.addEventListener('abort', () => record('aborted'), { once: true });
    return { success: true, content: new ReadableStream({
        start(controller) {
            controller.enqueue(${q(providerPartial)});
            if (!scenario.endsWith('STOP')) {
                controller.enqueue(${q(reply.slice(providerPartial.length))});
                controller.close();
            }
        },
        cancel() { return record('cancelled'); }
    }) };
});
`)
}
function pluginRoundTripFixture(name) {
    return pluginFixture(false, `
const mode = ${q(pluginRoundTripScenarios[name])};
const composer = ${q(input)};
const key = 'ollama-route-x1';
async function record(update) {
    const previous = await Risuai.pluginStorage.getItem(key) ?? {};
    await Risuai.pluginStorage.setItem(key, update(previous));
}
function append(messages, expected, suffix) {
    const match = messages.findLastIndex(message => message.role === 'user' && message.content === expected);
    if (match < 0) throw new Error('Synthetic replacer input mismatch');
    return messages.map((message, index) => index === match
        ? { ...message, content: message.content + suffix } : message);
}
if (mode === 'after') {
    for (const stage of ['first', 'second']) {
        await Risuai.addRisuReplacer('afterRequest', async (text, requestMode) => {
            if (requestMode !== 'model' || typeof text !== 'string') throw new Error('Synthetic response input mismatch');
            await record(previous => ({ ...previous, afterSeen: [...(previous.afterSeen ?? []), { hook: stage, input: text, inputType: typeof text }] }));
            return text + ' [' + stage + ']';
        });
    }
} else {
await Risuai.addRisuReplacer('beforeRequest', async (messages, requestMode) => {
    if (requestMode !== 'model') throw new Error('Synthetic model mode mismatch');
    let database;
    if (mode === 'forward') {
        const db = await Risuai.getDatabase(['characters']);
        const owner = db?.characters.find(character => character.chaId === ${q(characterId)});
        const chat = owner?.chats.find(chat => chat.id === ${q(conversationId)});
        database = { characterId: owner?.chaId, conversationId: chat?.id, composer: chat?.message.at(-1)?.data };
    }
    await record(previous => ({ ...previous, entries: (previous.entries ?? 0) + 1, ...(database ? { database } : {}) }));
    if (mode === 'hang') return new Promise(() => {});
    if (mode === 'throw') throw new Error(${q(replacerFailure)});
    return append(messages, composer, ' [first]');
});
await Risuai.addRisuReplacer('beforeRequest', async messages => {
    return append(messages, composer + ' [first]', ' [second]');
});
}
await Risuai.addRisuChatListener('output', async ({ char, chat, messageIndex }) => {
    const reply = chat.message[messageIndex];
    await record(previous => ({
        ...previous, listenerCalls: (previous.listenerCalls ?? 0) + 1,
        output: { characterId: char.chaId, conversationId: chat.id, messageIndex,
            messageId: reply?.chatId, text: reply?.data },
    }));
}, { history: 'current' });
`)
}
const openAiStreamScenarios = ['OPENAI-STREAM-JS', 'OPENAI-STREAM', 'OPENAI-STREAM-STOP']
export const isOpenAiStreamScenario = name => openAiStreamScenarios.includes(name)
const directOpenAiReserveModels = {
    'OPENAI-DIRECT-RESERVE': 'gpt-5.5',
    'RESPONSES-DIRECT-RESERVE': 'gpt-5.5-response-api',
}
const directGeminiReserveModels = {
    'GEMINI-FLASH-RESERVE': 'gemini-flash-latest',
    'GEMINI-FLASH-LITE-RESERVE': 'gemini-flash-lite-latest',
}
const directOpenRouterReserve = 'OPENROUTER-RESERVE'
const directNanoGptReserve = 'NANOGPT-RESERVE'
const directDeepSeekReserve = 'DEEPSEEK-V4-FLASH-RESERVE'
const directRerollReserve = 'REROLL-DIRECT-RESERVE'
const directReservationModels = {
    ...directOpenAiReserveModels, ...directGeminiReserveModels,
    [directOpenRouterReserve]: 'openrouter', [directNanoGptReserve]: 'nanogpt',
    [directDeepSeekReserve]: 'deepseek-v4-flash',
    [directRerollReserve]: 'gpt41-mini',
}
const openAiScenarios = ['OPENAI-JS', 'OPENAI-NATIVE', 'OPENAI-CLAUDE-JS', 'OPENAI-CLAUDE', 'OPENAI-HTTP', 'OPENAI-CANCEL',
    ...Object.keys(directOpenAiReserveModels), ...openAiStreamScenarios]
export const isOpenAiScenario = name => openAiScenarios.includes(name)
export const isClaudeCounterScenario = name => name === 'OPENAI-CLAUDE' || name === 'OPENAI-CLAUDE-JS'
const isOpenAiJs = name => name === 'OPENAI-JS' || name === 'OPENAI-CLAUDE-JS' || name === 'OPENAI-STREAM-JS'
const openAiHeader = 'x-synthetic-header'
const openAiHeaderValue = 'a5-loopback'
const anthropicStream = { streaming: true, sendCase: 'budget-thinking' }
const anthropicStreamScenarios = {
    'ANTHROPIC-STREAM-JS': anthropicStream,
    'ANTHROPIC-STREAM': anthropicStream,
    'ANTHROPIC-STREAM-STOP': anthropicStream,
}
export const isAnthropicStreamScenario = name => Object.hasOwn(anthropicStreamScenarios, name)
const anthropicScenarios = {
    'ANTHROPIC-JS': {},
    'ANTHROPIC-NATIVE': {},
    'ANTHROPIC-DEFAULT-RESERVE': {},
    'ANTHROPIC-HTTP': { ownerCase: 'http-400' },
    'ANTHROPIC-INVALID-JSON': { ownerCase: 'http-500-non-json' },
    'ANTHROPIC-OVERLOAD': { ownerCase: 'overload-default' },
    'ANTHROPIC-STOP': { ownerCase: 'stop-while-response-held' },
    ...anthropicStreamScenarios,
}
export const isAnthropicScenario = name => Object.hasOwn(anthropicScenarios, name)
const anthropicHeader = 'x-synthetic-header'
const anthropicHeaderValue = 'an9-loopback'

const memoryScenarios = {
    'MEMORY-JS': { caseId: 'supa-summary-success' },
    'MEMORY-NATIVE': { caseId: 'supa-summary-success', control: 'MEMORY-JS' },
    'MEMORY-STOP': { caseId: 'supa-summary-success', control: 'MEMORY-JS', stopSupa: true },
    'HYPA-V3-JS': { caseId: 'hypav3-summary-success' },
    'HYPA-V3-NATIVE': { caseId: 'hypav3-summary-success', control: 'HYPA-V3-JS' },
    'HYPA-V3-FAILURE-JS': { caseId: 'hypav3-partial-summary-retained' },
    'HYPA-V3-FAILURE': { caseId: 'hypav3-partial-summary-retained', control: 'HYPA-V3-FAILURE-JS' },
    'HYPA-V3-STOP-JS': { caseId: 'hypav3-abort-during-summary' },
    'HYPA-V3-STOP': { caseId: 'hypav3-abort-during-summary', control: 'HYPA-V3-STOP-JS' },
    'HYPA-V3-WINDOW-JS': { caseId: 'hypav3-under-limit', historyWindow: true },
    'HYPA-V3-WINDOW-NATIVE': { caseId: 'hypav3-under-limit', historyWindow: true, control: 'HYPA-V3-WINDOW-JS' },
}
const embeddingMemoryScenarios = {
    'HANURAI-JS': { native: false, outcome: 'completed' },
    'HANURAI-NATIVE': { native: true, outcome: 'completed', control: 'HANURAI-JS' },
    'HANURAI-FAILURE': { native: true, outcome: 'failed' },
    'HANURAI-STOP': { native: true, outcome: 'cancelled' },
    'HYPA-V2-JS': { native: false, outcome: 'completed', caseId: 'hypav2-remote-embedding' },
    'HYPA-V2-NATIVE': { native: true, outcome: 'completed', caseId: 'hypav2-remote-embedding', control: 'HYPA-V2-JS' },
    'HYPA-V2-STOP': { native: true, outcome: 'cancelled', caseId: 'hypav2-remote-embedding' },
    'HYPA-V3-SIMILARITY-JS': { native: false, outcome: 'completed', caseId: 'hypav3-remote-similarity-picks-middle' },
    'HYPA-V3-SIMILARITY-NATIVE': { native: true, outcome: 'completed', caseId: 'hypav3-remote-similarity-picks-middle', control: 'HYPA-V3-SIMILARITY-JS' },
    'HYPA-V3-SIMILARITY-STOP': { native: true, outcome: 'cancelled', caseId: 'hypav3-remote-similarity-picks-middle' },
    'LEGACY-HYPA-JS': { native: false, outcome: 'completed', caseId: 'legacy-hypa-ranked-stored-resume' },
    'LEGACY-HYPA-NATIVE': { native: true, outcome: 'completed', caseId: 'legacy-hypa-ranked-stored-resume', control: 'LEGACY-HYPA-JS' },
}
const rerollScenarios = ['REROLL-JS', 'REROLL-NATIVE', 'REROLL-STOP']
const compatibleContinueScenarios = ['CONTINUE-CUSTOM-JS', 'CONTINUE-CUSTOM-NATIVE', 'CONTINUE-CUSTOM-STOP']
export const isCompatibleContinueScenario = name => compatibleContinueScenarios.includes(name)
const continueScenarios = ['CONTINUE-JS', 'CONTINUE-NATIVE', 'CONTINUE-WINDOW-JS', 'CONTINUE-WINDOW-NATIVE',
    'CONTINUE-STOP', 'CONTINUE-STREAM-JS', 'CONTINUE-STREAM-NATIVE', 'UNSUPPORTED-CONTINUE', ...compatibleContinueScenarios]
const streamedContinue = name => name.startsWith('CONTINUE-STREAM-') || name === 'UNSUPPORTED-CONTINUE'
const autoContinueScenarios = ['AUTO-CONTINUE-JS', 'AUTO-CONTINUE-NATIVE', 'AUTO-CONTINUE-STOP']
const windowedContinue = name => name.startsWith('CONTINUE-WINDOW-')
const continueSeedRows = name => windowedContinue(name)
    ? [...continueFixture.hiddenPrefix, ...continueFixture.messages] : continueFixture.messages
export const isEmbeddingMemoryScenario = name => Object.hasOwn(embeddingMemoryScenarios, name)
export const miniLmUnavailableScenario = 'HYPA-V3-MINILM-UNAVAILABLE'
export const memoryControlFor = name => memoryScenarios[name]?.control ?? embeddingMemoryScenarios[name]?.control

const viewportBudget = 64
const noPromotionHistoryRows = 96
export const poScenario = 'PO-FILE-NATIVE'
// An `editinput` regex script rewrites the composer text, so the input stage runs before the native Send.
export const inputScenario = 'INPUT-EDITINPUT'
const inputScript = { comment: '', type: 'editinput', in: 'composer', out: 'native composer', flag: 'g', ableFlag: true }
const inputTrigger = { comment: '', type: 'input', conditions: [], effect: [
    { type: 'setvar', var: 'stage', operator: '=', value: 'ready' },
] }
// The plugin's suffix reads the trigger's variable through CBS and passes through the regex script.
const inputSuffix = ' [plugin composer {{getvar::stage}}]'
const inputPlugin = pluginFixture(false, `await Risuai.addRisuScriptHandler('editinput', text => text + '${inputSuffix}');`)
const processedInput = 'Synthetic native composer question. [plugin native composer ready]'
export const duplicateChatScenario = 'DUPLICATE-CHAT-NATIVE'
const duplicateSourceId = 'duplicate-source'
const duplicateSourceName = 'Synthetic inactive source'
const duplicateRowCount = 513
export const allChatsExportScenario = 'EXPORT-ALL-CHATS'
export const singleChatExportScenario = 'EXPORT-SINGLE-CHAT-JSON'
export const singleChatTxtScenario = 'EXPORT-SINGLE-CHAT-TXT'
export const chatExportScenarios = [allChatsExportScenario, singleChatExportScenario, singleChatTxtScenario]
const txtActivePersona = { id: 'synthetic-txt-active-persona', name: 'Synthetic speaker 🧪' }
const txtUnresolvedMessage = { role: 'char', saying: 'synthetic-missing-speaker', data: 'Unresolved speaker.\r\nRaw line.' }
const singleChatTxtBytes = Buffer.from(
    '--Synthetic; all chats.\nSynthetic greeting.\n\n--Synthetic speaker 🧪\nfirst body 🧭\n\n'
    + '--Synthetic; all chats.\nsecond body\n\n--Unknown Character\nUnresolved speaker.\r\nRaw line.',
)
export const allChatsImportScenario = 'IMPORT-ALL-CHATS'
export const singleChatImportScenario = 'IMPORT-SINGLE-CHAT-JSON'
export const chatImportScenarios = [allChatsImportScenario, singleChatImportScenario]
export const scenarios = ['SUCC', 'SUCC-UNHELD', 'MULTISEND-NATIVE', poScenario, inputScenario, duplicateChatScenario, ...chatExportScenarios, ...chatImportScenarios,
    directOpenRouterReserve, directNanoGptReserve, directDeepSeekReserve, directRerollReserve, ...Object.keys(directGeminiReserveModels), ...rerollScenarios, 'REROLL-AUTO-CONTINUE', ...continueScenarios, ...autoContinueScenarios, coldModuleScenario, 'NATIVE-NO-PROMOTION', 'JS', 'JS-HISTORY', 'NATIVE-HISTORY', 'UNSUPPORTED', 'LORE', 'MODULE', 'LORE-MODULE',
    ...Object.keys(triggerScenarios), ...Object.keys(responseScenarios), ...Object.keys(streamScenarios), ...pluginOracleScenarios, ...providerScenarios, ...Object.keys(pluginRoundTripScenarios), ...openAiScenarios, ...Object.keys(anthropicScenarios), ...Object.keys(memoryScenarios), ...Object.keys(embeddingMemoryScenarios), miniLmUnavailableScenario, 'PERR-HTTP', 'PERR-A', 'PERR-JSON', 'PERR-NUMBER', 'CANB', 'CANA', 'CANA-BODY', 'NAV', 'EDIT', 'LOST-HOLD', 'LOST-COMMIT', 'DUP-SEND', 'DUP-RESTART', ...Object.keys(nativeGateCases)]
export const uncovered = [
    'Native gate observations cover only the selected buffered synthetic route, not all cancellation or streaming edges',
    'PERR: additional request/transform failures beyond HTTP, policy-A array coercion, malformed JSON, numeric content and a streamed error line',
    'L31: complete processing-engine inventory and native stage classifications',
]

export async function until(read, accepts, label, timeoutMs = 45_000) {
    const end = Date.now() + timeoutMs
    for (;;) {
        const value = await read()
        if (accepts(value)) return value
        if (Date.now() >= end) throw new Error(`ollama-ui:timeout:${label}`)
        await delay(50)
    }
}

const loreCaseId = 'lore-global-local-state'
const moduleCaseId = 'module-selected-order'
const loreAssignments = ['__internal_ka_global', '__internal_da_local']
const moduleAssignments = ['__internal_ka_selected-b', '__internal_ka_selected-a', '__internal_ka_selected-c']

export function qualifyLoreOracle(oracle, source = fixtureSource, caseId = loreCaseId) {
    assert.ok(caseId === loreCaseId || caseId === moduleCaseId, 'Qualified lore/module oracle case')
    const assignments = caseId === moduleCaseId ? moduleAssignments : loreAssignments
    const fixtures = JSON.parse(source)
    assert.equal(oracle.schema, 1, 'Lore oracle schema')
    assert.equal(oracle.fixtureSha256, sha256(source), 'Lore oracle fixture hash')
    assert.deepEqual(oracle.cases.map(entry => entry.id), fixtures.cases.map(entry => entry.id), 'Lore oracle complete case identities')
    const sourceCase = fixtures.cases.find(entry => entry.id === caseId)
    const matches = oracle.cases.filter(entry => entry.id === caseId)
    assert.ok(sourceCase?.observeLore && matches.length === 1, 'One observed lore oracle case')
    const expected = matches[0]
    assert.equal(expected.output.text, sourceCase.expectedOutput, 'Lore oracle output')
    assert.deepEqual(JSON.parse(expected.body).messages, expected.prepared.messages, 'Lore oracle request messages')
    for (const field of ['requestScriptstate', 'storedScriptstate']) {
        const state = expected.loreObservation?.[field]
        assert.ok(state && !Array.isArray(state) && typeof state === 'object', `Lore oracle ${field}`)
        for (const name of assignments) assert.equal(state['$' + name], 'true', `Lore oracle completed ${name}`)
        if (caseId === moduleCaseId) assert.deepEqual(Object.keys(state).sort(), ['preserve', ...assignments.map(name => '$' + name)].sort(),
            'Module oracle has exactly the selected module writes')
        assert.equal(state.preserve, fixtures.conversation.scriptstate.preserve, 'Lore oracle preserves unrelated state')
    }
    assert.deepEqual(expected.loreObservation.assignments, assignments.map(name => ({ name, value: 'true' })),
        'Lore oracle ordered keep/dont assignments')
    const database = expected.database
    assert.equal(database.characters[0].chaId, characterId, 'Lore oracle character')
    assert.equal(database.characters[0].chats[0].id, conversationId, 'Lore oracle conversation')
    const messages = database.characters[0].chats[0].message
    assert.equal(messages.length, 3, 'Lore composer fixture history')
    assert.equal(messages.at(-1).role, 'user', 'Lore composer submits the last user row')
    return { expected: structuredClone(expected), responseContent: sourceCase.responseContent,
        input: messages.at(-1).data, fixtureSha256: oracle.fixtureSha256, caseId }
}

function readReviewedOracle(label, noun, input = 'RISUNEST_OLLAMA_PREPARATION_ORACLE') {
    const path = process.env[input]
    assert.ok(path, `${label} scenarios require ${input}`)
    const expectedHash = process.env[input + '_SHA256']
    assert.match(expectedHash ?? '', /^[0-9a-f]{64}$/, `${label} scenarios require the reviewed oracle SHA-256`)
    const source = readFileSync(path, 'utf8')
    const oracleSha256 = sha256(source)
    assert.equal(oracleSha256, expectedHash, `Reviewed ${noun} oracle artifact hash`)
    return { oracle: JSON.parse(source), oracleSha256 }
}

function loadLoreOracle(caseId = loreCaseId) {
    const { oracle, oracleSha256 } = readReviewedOracle('LORE', 'lore')
    return { ...qualifyLoreOracle(oracle, fixtureSource, caseId), oracleSha256 }
}

const isRecord = value => value !== null && typeof value === 'object' && !Array.isArray(value)

/** Qualifies one start trigger row of the real TS Send oracle against the current fixture before any seed. */
export function qualifyTriggerOracle(oracle, source = fixtureSource, name) {
    const scenario = triggerScenarios[name]
    assert.ok(scenario, 'Qualified trigger oracle scenario')
    const fixtures = JSON.parse(source)
    assert.equal(oracle.schema, 1, 'Trigger oracle schema')
    assert.equal(oracle.fixtureSha256, sha256(source), 'Trigger oracle fixture hash')
    assert.deepEqual(oracle.cases.map(entry => entry.id), fixtures.cases.map(entry => entry.id), 'Trigger oracle complete case identities')
    assert.deepEqual(oracle.effects.map(entry => entry.id), fixtures.effects.map(entry => entry.id), 'Trigger oracle complete effect identities')
    // A stopping trigger is an effect row: it sends nothing, so it has no request or output to record.
    const stops = name === 'TRIGGER-STOP'
    const sourceCase = (stops ? fixtures.effects : fixtures.cases).find(entry => entry.id === scenario.caseId)
    const matches = (stops ? oracle.effects : oracle.cases).filter(entry => entry.id === scenario.caseId)
    assert.ok(sourceCase?.observeTriggers === true && matches.length === 1, 'One observed trigger oracle row')
    // The refusal is the one the fixture row names, which the Rust route tests also require.
    assert.equal(sourceCase.decline === undefined, scenario.native, 'Trigger oracle row runs natively or names its refusal')
    if (!scenario.native) assert.match(sourceCase.decline, /^[a-z][a-z.-]*$/, 'Trigger oracle refusal name')
    const expected = structuredClone(matches[0])
    const observation = expected.triggerObservation
    assert.ok(isRecord(observation) && observation.jsonUnsafe === undefined, 'Trigger oracle JSON-safe observation')
    assert.ok(isRecord(observation.storedScriptstate), 'Trigger oracle storedScriptstate')
    assert.equal(typeof observation.storedNote, 'string', 'Trigger oracle storedNote')
    const conversation = expected.database.characters[0].chats[0]
    assert.equal(expected.database.characters[0].chaId, characterId, 'Trigger oracle character')
    assert.equal(conversation.id, conversationId, 'Trigger oracle conversation')
    if (scenario.unchanged) {
        assert.deepEqual(observation.requestScriptstate, conversation.scriptstate, 'Deselected module leaves the request variables unchanged')
        assert.deepEqual(observation.storedScriptstate, conversation.scriptstate, 'Deselected module leaves the stored variables unchanged')
    } else {
        assert.notDeepEqual(observation.storedScriptstate, conversation.scriptstate, 'Trigger oracle records the start trigger writes')
    }
    if (scenario.units?.includes('note')) assert.notEqual(observation.storedNote, conversation.note, 'Trigger oracle records the author note write')
    if (name === 'LUA-REQUEST') {
        assert.equal(observation.requestScriptstate?.$requestLength, '10', 'The Lua listener writes its request length before dispatch')
        assert.equal(observation.storedScriptstate.$requestLength, '10', 'The Lua listener variable survives settlement')
        const prompt = JSON.parse(expected.body).messages
        assert.equal(prompt.length, 10)
        assert.equal(prompt.at(-1).content, 'Synthetic author note. [lua request]', 'The Lua listener appends its text once')
    }
    if (name === 'TRIGGER-MODULE-START') {
        const variables = { ...conversation.scriptstate, $moduleRan: 'yes' }
        assert.deepEqual(observation.requestScriptstate, variables, 'Selected declarative module writes the expected request variables')
        assert.deepEqual(observation.storedScriptstate, variables, 'Selected declarative module writes the expected stored variables')
    }
    if (name === 'LUA-MODULE-START' || name === 'LUA-MODULE-REQUEST') {
        const variables = name === 'LUA-MODULE-START'
            ? { ...conversation.scriptstate, $moduleLua: sourceCase.expectedOutput }
            : { ...conversation.scriptstate, $briefCount: '3', $requestModule: sourceCase.expectedOutput }
        assert.deepEqual(observation.requestScriptstate, variables, 'Selected Lua module writes the expected request variables')
        assert.deepEqual(observation.storedScriptstate, variables, 'Selected Lua module writes the expected stored variables')
    }
    if (name === 'LUA-MODULE-REQUEST' || name === 'LUA-MODULE-DESELECTED') {
        const suffix = scenario.unchanged ? '' : ' [selected module request] 3: selected scene / as Synthetic character / for Synthetic user / Synthetic persona.'
        assert.equal(JSON.parse(expected.body).messages.at(-1).content, conversation.note + suffix,
            'Selecting the Lua request module appends its text once')
    }
    const identity = { expected, caseId: scenario.caseId, scenario: name, fixtureSha256: oracle.fixtureSha256,
        decline: sourceCase.decline ?? null, units: scenario.units ?? [], lua: scenario.lua === true, unchanged: scenario.unchanged === true }
    if (stops) {
        assert.deepEqual([expected.outcome, expected.requests, expected.body, expected.error], ['stop', 0, null, null],
            'Trigger oracle stop row sends no request')
        assert.equal(observation.requestScriptstate, null, 'Trigger oracle stop row has no request variables')
        // The scenario seeds the ordinary synthetic history; the stored variables depend only on this starting map.
        assert.deepEqual(conversation.scriptstate, fixtures.conversation.scriptstate, 'Trigger oracle stop row starts from the base variables')
        return { ...identity, triggerscript: structuredClone(sourceCase.character.triggerscript) }
    }
    assert.ok(isRecord(observation.requestScriptstate), 'Trigger oracle requestScriptstate')
    assert.equal(expected.output.text, sourceCase.expectedOutput, 'Trigger oracle output')
    assert.deepEqual(JSON.parse(expected.body).messages, expected.prepared.messages, 'Trigger oracle request messages')
    assert.ok(Array.isArray(observation.storedMessages) && observation.storedMessages.length === 3, 'Trigger oracle stored history')
    assert.equal(conversation.message.length, 3, 'Trigger composer fixture history')
    assert.equal(conversation.message.at(-1).role, 'user', 'Trigger composer submits the last user row')
    return { ...identity, responseContent: sourceCase.responseContent, input: conversation.message.at(-1).data }
}

function loadTriggerOracle(name) {
    const { oracle, oracleSha256 } = readReviewedOracle(name, 'trigger')
    return { ...qualifyTriggerOracle(oracle, fixtureSource, name), oracleSha256 }
}

export function qualifyResponseOracle(oracle, name) {
    const caseId = responseScenarios[name]
    assert.ok(caseId, 'Known buffered response witness')
    assert.equal(oracle.schema, 1, 'Response oracle schema')
    assert.equal(oracle.complete, true, 'Real TypeScript response capture completed')
    assert.deepEqual(oracle.faultLedger, [], 'Real TypeScript response capture has no faults')
    assert.equal(oracle.sourceHashes[responseFixturePath], sha256(responseFixture), 'Response oracle fixture hash')
    const outputTrigger = name === 'RESP-OUTPUT-TRIGGER'
    const luaOutput = name === 'RESP-LUA-OUTPUT'
    const luaTrigger = name === 'RESP-LUA-TRIGGER'
    const moduleOutput = moduleOutputModes[name]
    const supplemental = outputTrigger || luaOutput || luaTrigger || moduleOutput
    if (supplemental) assert.equal(oracle.sourceHashes[outputTriggerPath], sha256(outputTriggerFixture), 'Supplemental response oracle fixture hash')
    const fixture = (supplemental ? JSON.parse(outputTriggerFixture) : outputData).cases.find(entry => entry.id === caseId)
    const cases = oracle.cases.filter(entry => entry.id === caseId)
    assert.ok(fixture?.oracleScope === 'owner-output' && fixture.route === 'success'
        && typeof fixture.content === 'string' && cases.length === 1, 'One captured buffered success case')
    const { observations, events } = cases[0]
    assert.equal(observations.request.count, 1, 'Real TypeScript Send issued one request')
    const reply = observations.afterExplicitFlush.messages.at(-1)
    if (luaTrigger) assert.ok(reply.role === 'char' && typeof reply.data === 'string' && reply.data.length > 0,
        'Captured TypeScript Send committed the buffered reply')
    else assert.deepEqual({ role: reply.role, text: reply.data }, { role: 'char', text: fixture.output },
        'Captured TypeScript reply matches the reviewed exact fixture output')
    if (supplemental) {
        const { characters: [character], botPresets: [preset], ...root } = observations.database
        const { chats: [conversation], ...card } = character
        const messages = conversation.message
        assert.deepEqual([messages.at(-1)?.role, messages.at(-1)?.data], ['user', input],
            'The captured last user row is submitted by the real composer')
        const scriptstate = observations.scriptstate
        assert.deepEqual(scriptstate.before, fixture.conversation.scriptstate, 'The send starts with the captured variables')
        const beforeProviderReply = outputTrigger ? { ...scriptstate.before, $requestComparison: 'left < right' } : scriptstate.before
        assert.deepEqual(observations.beforeProviderReply, { messages, scriptstate: beforeProviderReply },
            'Only request-time effects are durable while the provider reply is held')
        if (outputTrigger) {
            const marker = ' [mixed lua request]'
            const requestMessages = observations.request.body.messages
            assert.deepEqual(requestMessages.filter(message => message.content.includes(marker)), [requestMessages.at(-1)])
            assert.equal(requestMessages.at(-1).content, fixture.root.authorNotePresets[0].text + marker)
            assert.deepEqual(scriptstate.after, { ...beforeProviderReply, $parsedFlag: 'yes', $triggerSaw: 'bright',
                $triggerNote: fixture.root.authorNotePresets[0].text, $triggerComparison: beforeProviderReply.$requestComparison },
                'The trigger read the parsed reply, linked author note, and listener value')
        } else if (luaOutput) {
            const parsed = events.find(event => event.stage === 'current-chat:return')?.value.at(-1)?.data
            assert.equal(parsed, 'Parsed from Lua.', 'Current-chat parser sees the regex rewrite of the Lua text')
            assert.deepEqual(scriptstate.after, { ...beforeProviderReply, $luaSeed: fixture.content.trim(),
                $luaIndex: String(messages.length), $luaLength: String(messages.length), $luaSaw: 'user: ' + input,
                $luaParsed: 'yes', $luaTriggerSaw: parsed, $luaTriggerContext: 'user: ' + input },
                'The listener sees the trimmed seed and pre-append history, and the trigger sees its effects')
        }
        const originalOlderRows = messages.slice(0, -1)
        const storedRows = observations.afterExplicitFlush.messages
        let olderRows = originalOlderRows
        let postParserLua = null
        let rewrittenRow = null
        if (luaTrigger) {
            const { editedChatId, error } = fixture.postParserLua
            postParserLua = observations.postParserLua
            assert.ok(fixture.historyWindow && error, 'Post-parser UI case exercises a window and a nonfatal handler error')
            const parsed = events.find(event => event.stage === 'current-chat:return')?.value.at(-1)?.data
            assert.equal(parsed, 'Parsed post-output reply.')
            const earlierIndex = messages.length - 2
            assert.deepEqual(postParserLua, { parsed, absoluteIndex: messages.length, earlierIndex, notice: { kind: 'error' } })
            assert.equal(messages[earlierIndex].chatId, editedChatId)
            const notices = events.filter(event => event.stage === 'lua:notice')
            assert.ok(notices.length === 1 && notices[0].value.type === 'error' && notices[0].value.msg.startsWith('Lua (output)\n')
                && notices[0].value.msg.includes(error), 'Actual TypeScript reports the post-parser handler error once')
            const luaText = 'Lua changed ' + parsed
            assert.deepEqual(scriptstate.after, { ...beforeProviderReply, $postParsed: 'yes', $postBefore: parsed,
                $luaIndex: String(messages.length), $luaSaw: parsed, $luaBefore: parsed, $postAfter: luaText, $luaLater: luaText },
                'The later Lua handler sees both the earlier write and following declarative effect')
            assert.equal(reply.data, 'After Lua: ' + luaText, 'The final declarative effect reads the Lua-edited reply')
            olderRows = originalOlderRows.map((row, index) => index === earlierIndex
                ? { ...row, data: 'Earlier row rewritten by onOutput.' } : row)
            postParserLua = { ...postParserLua, editedChatId }
            rewrittenRow = olderRows[earlierIndex]
        } else if (moduleOutput) {
            assert.equal(fixture.moduleOutput, moduleOutput, 'The stock case uses the reviewed module selection')
            assert.equal(Boolean(fixture.historyWindow), false, 'Selected module output uses ordinary complete history')
            assert.deepEqual(root.enabledModules, fixture.root.enabledModules, 'The app is seeded with the captured module selection')
            assert.deepEqual(root.modules, fixture.root.modules, 'The app is seeded with the captured modules')
            if (moduleOutput === 'trigger') {
                const earlierIndex = originalOlderRows.findIndex(row => row.chatId === 'message-b')
                assert.ok(earlierIndex >= 0, 'The selected output trigger has an earlier row to edit')
                olderRows = originalOlderRows.map((row, index) => index === earlierIndex
                    ? { ...row, data: 'Earlier row rewritten by the selected module.' } : row)
                rewrittenRow = olderRows[earlierIndex]
            }
        }
        assert.deepEqual(storedRows.slice(0, -1), [...olderRows, messages.at(-1)],
            'Earlier history matches the selected output effects')
        return { caseId, content: fixture.content, storedReply: reply.data, scriptstate, scriptstateBeforeProviderReply: beforeProviderReply,
            seed: { root, character: card, conversation, preset, messages },
            olderRows, requestBody: observations.request.body, ...(postParserLua ? { postParserLua } : {}),
            ...(moduleOutput ? { moduleOutput } : {}), ...(rewrittenRow ? { rewrittenRow } : {}) }
    }
    let scriptstate = null
    if (name === 'RESP-BRACES') {
        assert.ok(fixture.content.includes('{{ name }}') && fixture.content.includes('{{user}}')
            && reply.data.includes('{{ name }}') && reply.data !== fixture.content, 'Braces exercise literal and served CBS')
    } else {
        scriptstate = observations.scriptstate
        assert.deepEqual(scriptstate.before, fixture.conversation.scriptstate, 'The variable witness starts at the oracle value')
        assert.ok(typeof scriptstate.before.$mood === 'string' && typeof scriptstate.after.$mood === 'string'
            && scriptstate.before.$mood !== scriptstate.after.$mood, 'Real TypeScript response changes the displayed variable')
    }
    return { caseId, content: fixture.content, storedReply: reply.data, scriptstate }
}

function loadResponseOracle(name) {
    const { oracle, oracleSha256 } = readReviewedOracle(name, 'response', 'RISUNEST_OLLAMA_OWNER_RESPONSE_ORACLE')
    return { ...qualifyResponseOracle(oracle, name), oracleSha256 }
}

async function verifyResponseVariables(driver, expected, showMood = true) {
    // The display rule reads active renderer state. Persistent storage alone cannot prove adoption.
    if (showMood) await driver.shown(moodRowId, moodPrefix + expected.$mood, { exactBody: true })
    assert.deepEqual((await driver.conversation()).scriptstate, expected, 'Full stored response variable map')
}

export function verifyLoreRequest(requests, lore, moduleText = null, label = 'Lore', { compareMembers = false } = {}) {
    assert.equal(requests.length, 1, `${label} sends exactly one fixture request`)
    const request = requests[0]
    assert.equal(request.method, 'POST')
    assert.equal(request.url, '/api/chat')
    if (compareMembers) {
        // Lua's JSON member order is not stable. Compare all members and the order of the messages.
        assert.deepEqual(request.json, JSON.parse(lore.expected.body), `${label} request members match real TS Send`)
    } else if (moduleText === null) assert.equal(request.text, lore.expected.body, `${label} request bytes match real TS Send`)
    else {
        assert.equal(request.json.model, JSON.parse(lore.expected.body).model)
        assert.equal(request.json.stream, false)
        assert.ok(request.json.messages.some(message => message.content.includes(moduleText)), 'Selected module reaches the JS request')
    }
}

export function verifyLoreModuleRows(rows, beforeRows, lore, label = 'Module fallback') {
    assert.equal(rows.length, beforeRows.length + 2, `${label} persists one composer row and one output`)
    assert.deepEqual(rows.slice(0, beforeRows.length), beforeRows, `${label} preserves exact ordered pre-Send rows`)
    const composer = rows[beforeRows.length]
    assert.equal(composer.role, 'user')
    assert.equal(composer.data, lore.input)
    assert.equal(rows.filter(value => value.data === lore.input).length, 1, `${label} has one composer submission`)
    const output = rows.at(-1)
    assert.equal(output.role, 'char')
    assert.equal(output.data, lore.expected.output.text)
    assert.equal(rows.filter(value => value.data === lore.expected.output.text).length, 1, `${label} has one persisted output`)
    return output
}

export function verifyLoreState(conversation, lore, phase) {
    const field = phase === 'issued' ? 'requestScriptstate' : 'storedScriptstate'
    assert.deepEqual(conversation.scriptstate, lore.expected.loreObservation[field], `Lore ${phase} full stored variable map`)
}

export function verifyLoreReceipts(proof, issuedProof) {
    verifyIssued(issuedProof)
    assert.ok(issuedProof.affectedUnitKeys.includes(JSON.stringify(['conversation', characterId, conversationId, 'scriptstate'])),
        'Lore pre-dispatch proof includes stored variable effects')
    assert.deepEqual(proof.receipts.effects, issuedProof.receipts.effects, 'Lore effect receipt identities survive completion')
}

/** The whole stored variable map and the stored author note at each phase; the note is written before dispatch. */
export function verifyTriggerState(conversation, trigger, phase) {
    const observation = trigger.expected.triggerObservation
    assert.deepEqual(conversation.scriptstate, observation[phase === 'issued' ? 'requestScriptstate' : 'storedScriptstate'],
        `Trigger ${phase} full stored variable map`)
    assert.equal(conversation.note, observation.storedNote, `Trigger ${phase} stored author note`)
}

const conversationUnit = unit => JSON.stringify(['conversation', characterId, conversationId, unit])

export function verifyTriggerReceipts(proof, issuedProof, units) {
    verifyIssued(issuedProof)
    assert.ok(units.length > 0, 'Trigger receipts name their conversation units')
    for (const unit of units) {
        assert.ok(issuedProof.affectedUnitKeys.includes(conversationUnit(unit)), `Trigger pre-dispatch proof includes the conversation ${unit} unit`)
    }
    assert.deepEqual(proof.receipts.effects, issuedProof.receipts.effects, 'Trigger effect receipt identities survive completion')
}

/** Earlier rows as the TS Send stored them (a trigger may edit them), one composer row and one output row. */
export function verifyTriggerRows(rows, trigger, label = 'Trigger Send') {
    const stored = trigger.expected.triggerObservation.storedMessages
    assert.equal(rows.length, stored.length + 1, `${label} persists one composer row and one output`)
    assert.deepEqual(rows.slice(0, stored.length - 1), stored.slice(0, -1), `${label} stores the earlier rows TS stored`)
    const composer = rows.at(-2)
    assert.deepEqual([composer.role, composer.data], ['user', trigger.input], `${label} stores the composer row`)
    assert.equal(rows.filter(value => value.data === trigger.input).length, 1, `${label} has one composer submission`)
    const output = rows.at(-1)
    assert.deepEqual([output.role, output.data], ['char', trigger.expected.output.text], `${label} stores the TS output`)
    return output
}

/** A JS Send that ran the start trigger itself. */
export function verifyJsStartTrigger(snapshot) {
    assert.ok(snapshot.counts['triggers.mode']['must-be-native'] > 0, 'The JS route ran the start trigger')
}

/** A native Send its start trigger stopped ends Cancelled before dispatch, without an output, cancel reason or error, reports
 * the stop, and its terminal proof names the stored trigger writes. */
export function verifyTriggerStopOutcome(status, proof, units) {
    assert.deepEqual([status.phase, status.dispatch, status.output, status.pendingCommit, status.cancelDecision, status.failure,
        status.preparationError], ['cancelled', 'none', 'none', false, null, null, null],
        'A stopped native Send ends Cancelled without dispatch, output, cancel reason or error')
    // A cancellation accepted before execution ends with the same fields; only the stop reports `stopped`.
    assert.equal(status.stopped, true, 'A stopped native Send reports the stop')
    assert.deepEqual([proof.at, proof.ticket], [status.phase, status.ticket], 'A stopped native Send terminal proof')
    assert.deepEqual([proof.receipts.output, proof.outputMessageId, proof.failedWithOutput], [null, null, false],
        'A stopped native Send attaches no output')
    assert.ok(units.length > 0 && proof.receipts.effects.length > 0, 'A stopped native Send keeps its trigger write receipts')
    for (const unit of units) {
        assert.ok(proof.affectedUnitKeys.includes(conversationUnit(unit)), `A stopped native Send stores the conversation ${unit} unit`)
    }
}

function triggerStopMemory(conversation) {
    return Object.fromEntries(['lastMemory', 'supaMemoryData']
        .filter(key => Object.hasOwn(conversation, key)).map(key => [key, conversation[key]]))
}

export function verifyTriggerStopMemory(conversation, before, phase) {
    const memory = triggerStopMemory(conversation)
    assert.deepEqual(memory, triggerStopMemory(before), `A stopped Send preserves stored Memory at ${phase}`)
    return memory
}

export function verifyTriggerStopRows(rows, beforeRows, text = input) {
    assert.equal(rows.length, beforeRows.length + 1, 'A stopped Send keeps only the composer row')
    assert.deepEqual(rows.slice(0, beforeRows.length), beforeRows, 'A stopped Send preserves exact ordered earlier rows')
    assert.deepEqual([rows.at(-1).role, rows.at(-1).data], ['user', text], 'A stopped Send stores the composer row')
}

export class UiDriver {
    constructor(page, manifest, diagnostic = () => {}) { this.page = page; this.manifest = manifest; this.diagnostic = diagnostic }
    evaluate(expression) { return this.page.evaluate(expression) }
    invoke(command, args = {}) {
        return this.evaluate(`globalThis.__risunestOllamaUi.witness.inspect(${q(command)}, ${q(args)})`)
    }
    rootFields(...fields) { return this.invoke('pds_read_root_selection', { selection: { fields }, lease: null }) }
    async seed(origin, enabled, unsupported, historyLimit = false, lore = null, triggerscript = null, historyRows = 2, plugin = null, historyCharacters = 0, responseVariables = null, seedFixture = null, rootOverrides = {}, customscript = null) {
        this.diagnostic({ event: 'seed-started' })
        await this.invoke('native_startup_status')
        this.diagnostic({ event: 'native-startup-ready' })
        const opened = await this.invoke('pds_open')
        assert.equal(opened.revision, 0, 'Only a fresh store can be seeded')
        this.diagnostic({ event: 'fresh-store-confirmed' })
        const base = structuredClone(seedFixture ?? fixtureData)
        if (customscript) base.character.customscript = structuredClone(customscript)
        if (triggerscript) base.character.triggerscript = structuredClone(triggerscript)
        if (responseVariables) {
            base.conversation.scriptstate = structuredClone(responseVariables)
            base.character.customscript = [{
                comment: '', type: 'editdisplay', in: '^Synthetic earlier answer[.]$', out: moodPrefix + '{{getvar::mood}}',
            }]
        }
        if (lore) {
            const database = structuredClone(lore.expected.database)
            base.preset = database.botPresets[0]
            base.character = database.characters[0]
            base.conversation = base.character.chats[0]
            base.root = database
            delete base.root.botPresets
            delete base.root.characters
            if (lore.module) {
                base.root.modules = [structuredClone(lore.module)]
                base.root.enabledModules = [lore.module.id]
            }
        }
        // An output rule nested deeper than the native parser goes requires the JS route even when this reply contains no matching block.
        if (unsupported) base.character.customscript = [{ comment: '', type: 'editoutput', in: unsupportedPattern, out: '', flag: 'g', ableFlag: true }]
        const root = { ...base.root, ...(lore ? {} : base.preset),
            botPresetsId: base.preset.id, selectedPersona: lore ? base.root.selectedPersona : base.root.personas[0].id,
            characterOrder: [base.character.chaId],
            language: 'en', theme: '', didFirstSetup: true, ollamaURL: origin,
            risunestChatEditPopup: false, showMenuChatList: true, requestRetrys: seedFixture?.root.requestRetrys ?? 0,
            ...rootOverrides,
        }
        if (plugin) root.plugins = [plugin]
        delete root.id
        delete root.name
        const character = { ...base.character, chats: base.initialChats ?? [
            { ...base.conversation, message: lore ? base.conversation.message.slice(0, -1)
                : seedFixture ? base.initialMessages ?? base.messages.slice(0, -1)
                : historyCharacters ? Array.from({ length: historyRows }, (_, index) => {
                    const text = `Synthetic history turn ${index}: Plain text for the same local comparison. `
                    return {
                        role: index % 2 ? 'char' : 'user',
                        data: text.repeat(Math.ceil(historyCharacters / text.length)).slice(0, historyCharacters),
                        chatId: 'history-' + index,
                    }
                }) : [
                ...Array.from({ length: historyRows - 2 }, (_, index) => ({
                    role: index % 2 ? 'char' : 'user', data: 'Synthetic history row ' + index, chatId: 'history-' + index,
                })),
                { role: 'user', data: 'Synthetic earlier question.', chatId: 'message-a' },
                { role: 'char', data: 'Synthetic earlier answer.', chatId: 'message-b' },
            ] },
            { ...base.conversation, id: 'conversation-other', name: 'Synthetic other',
                message: seedFixture?.duplicateHistory ? base.messages.slice(0, -1)
                    : [{ role: 'user', data: otherText, chatId: 'message-other' }] },
        ] }
        const seededHistoryBytes = historyCharacters ? Buffer.byteLength(q(character.chats[0].message)) : null
        const { stagingId } = await this.invoke('pds_replace_begin')
        if (seededHistoryBytes !== null) {
            assert.ok(Buffer.byteLength(q({ stagingId, characters: [character] })) < 4 * 1024 * 1024,
                'Measurement fixture fits one staged request')
        }
        await this.invoke('pds_replace_put_root', { stagingId, root })
        await this.invoke('pds_replace_put_presets', { stagingId, presets: [base.preset] })
        await this.invoke('pds_replace_add_characters', { stagingId, characters: [character] })
        await this.invoke('pds_replace_commit', { stagingId, expectedRevision: 0 })
        this.diagnostic({ event: 'synthetic-seed-committed' })
        await this.invoke('pds_set_device_setting', { key: 'risuNestNativeOllamaGeneration', value: String(enabled) })
        this.diagnostic({ event: 'native-route-setting-saved' })
        if (historyLimit) {
            await this.invoke('pds_set_device_setting', { key: 'risuNestDeviceSettings', value: JSON.stringify({
                schema: 'risunest.device-settings/v1', performanceProfile: 'normal',
                androidKeepAliveDuringGeneration: true, nativeFileLogEnabled: true,
                generationHistoryLimitEnabled: true, generationHistoryLimitMultiplier: 2,
                messageSendKey: 'enter', pluginOutputCurrentChatOnly: false,
            }) })
        }
        await this.invoke('pds_set_device_setting', { key: 'risuNestDefaultPluginsAttempted', value: JSON.stringify(['provider-manager', 'yumi-translator']) })
        return seededHistoryBytes
    }
    async captureStartupTimeout() {
        try {
            const dom = await this.evaluate(`(() => {
                const visible = element => element.getClientRects().length > 0
                const selectors = ['[data-char-id="character"]', '[data-char-id]', 'textarea.text-input-area',
                    '.button-icon-send', '.z-modal', '[role="alert"]', '[aria-busy="true"]', '.animate-spin', '[class*="loading"]', '[class*="error"]']
                const counts = Object.fromEntries(selectors.map(selector => [selector, document.querySelectorAll(selector).length]))
                const summaries = selector => [...document.querySelectorAll(selector)].filter(visible).slice(0, 8).map(element => ({
                    tag: element.tagName, role: element.getAttribute('role'),
                    text: element.textContent.replace(/\\s+/g, ' ').trim().slice(0, 384),
                }))
                return { readyState: document.readyState, totalElements: document.querySelectorAll('*').length,
                    counts, visibleModals: summaries('.z-modal'), visibleAlerts: summaries('[role="alert"]'),
                    visibleLoading: summaries('[aria-busy="true"], .animate-spin, [class*="loading"]'),
                    visibleErrors: summaries('[class*="error"]'),
                    structure: [...document.body.querySelectorAll('*')].slice(0, 80).map(element => ({
                        tag: element.tagName, id: element.id.slice(0, 80),
                        classes: [...element.classList].slice(0, 6).map(value => value.slice(0, 64)), visible: visible(element),
                    })) }
            })()`)
            this.diagnostic({ event: 'product-sidebar-timeout', dom })
        } catch (error) {
            this.diagnostic({ event: 'startup-dom-capture-failed', error: String(error).slice(0, 256) })
        }
    }
    async startApp({ waitForIdle = true, termsPreviouslyAccepted = false, selectedCharacterId = characterId } = {}) {
        const characterButton = `[data-char-id=${q(selectedCharacterId)}]`
        this.diagnostic({ event: 'startup-release-requested' })
        await this.evaluate('globalThis.__risunestOllamaUi.release()')
        this.diagnostic({ event: 'startup-released' })
        try {
            await until(() => this.evaluate(`!!document.querySelector(${q(characterButton)})`),
                Boolean, 'product sidebar')
        } catch (error) {
            if (error?.message === 'ollama-ui:timeout:product sidebar') await this.captureStartupTimeout()
            throw error
        }
        this.diagnostic({ event: 'product-sidebar-ready' })
        const ownTermsAccepted = () => this.evaluate(`globalThis.__TAURI_INTERNALS__
            .invoke('pds_get_device_setting', { key: 'risunest_tos_v1' }).then(value => value === 'true')`)
        const alreadyAccepted = termsPreviouslyAccepted || await ownTermsAccepted()
        this.diagnostic({ event: alreadyAccepted ? 'own-terms-already-accepted' : 'own-terms-required' })
        const ownTerms = `[...document.querySelectorAll('.z-modal')].filter(element =>
            element.getClientRects().length && element.textContent.includes('To use RisuNest, accept')
            && element.textContent.includes('Terms of Use') && element.textContent.includes('Privacy Notice'))`
        if (!alreadyAccepted) {
            this.diagnostic({ event: 'own-terms-dialog-awaited' })
            await until(() => this.evaluate(`(() => {
                const own = ${ownTerms}
                if (own.length !== 1) return false
                const buttons = [...own[0].querySelectorAll('button')].filter(button =>
                    button.getClientRects().length && !button.disabled && button.textContent.trim() === 'Accept')
                if (buttons.length !== 1) return false
                buttons[0].click()
                return true
            })()`), Boolean, 'unique own RisuNest Terms acceptance')
            this.diagnostic({ event: 'own-terms-accept-clicked' })
        }
        await until(async () => {
            if (!termsPreviouslyAccepted && !await ownTermsAccepted()) return false
            return this.evaluate(`(${ownTerms}).length === 0`)
        }, Boolean, 'persisted own RisuNest Terms acceptance')
        this.diagnostic({ event: 'own-terms-persisted-and-absent' })
        await this.click(characterButton)
        this.diagnostic({ event: 'synthetic-character-selected' })
        if (waitForIdle) {
            await this.idle()
            this.diagnostic({ event: 'send-ready' })
        }
    }
    async click(selector) {
        await until(() => this.evaluate(`(() => {
            const items = [...document.querySelectorAll(${q(selector)})].filter(e => e.getClientRects().length && !e.disabled)
            if (items.length !== 1) return false
            items[0].scrollIntoView({block:'center'})
            items[0].click()
            return true
        })()`), Boolean, 'unique enabled control')
    }
    async fill(selector, text) {
        await until(() => this.evaluate(`(() => {
            const items = [...document.querySelectorAll(${q(selector)})].filter(e => e.getClientRects().length && !e.disabled)
            if (items.length !== 1) return false
            const element = items[0]
            element.focus()
            const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set
            setter.call(element, ${q(text)})
            element.dispatchEvent(new Event('input', {bubbles:true}))
            element.dispatchEvent(new Event('change', {bubbles:true}))
            return true
        })()`), Boolean, 'editable textarea')
    }
    idle() {
        return until(() => this.evaluate(`!!document.querySelector('textarea.text-input-area') &&
            !!document.querySelector('.button-icon-send:not(:disabled)') &&
            !document.querySelector('button[aria-labelledby="cancel"]')`), Boolean, 'Send ready')
    }
    async begin(options = {}) {
        assert.equal(await this.evaluate('globalThis.__risunestExecutionProfile.identity'), this.manifest.identity)
        await this.evaluate(`globalThis.__risunestExecutionProfile.begin(${q(this.manifest.identity)});
            globalThis.__risunestOllamaUi.witness.begin(${q(options)})`)
    }
    profile(end = false) {
        return this.evaluate(`globalThis.__risunestExecutionProfile.${end ? 'end' : 'snapshot'}(${q(this.manifest.identity)})`)
    }
    witness() { return this.evaluate('globalThis.__risunestOllamaUi.witness.snapshot()') }
    arm(barrier) { return this.evaluate(`globalThis.__risunestOllamaUi.witness.arm(${q(barrier)})`) }
    barrier(name) { return until(() => this.witness(), value => value.blocked === name, name) }
    resume() { return this.evaluate('globalThis.__risunestOllamaUi.witness.resume()') }
    async send(double = false, text = input) {
        await this.fill('textarea.text-input-area', text)
        if (!double) return this.click('.button-icon-send')
        await this.evaluate(`(() => {
            const button = document.querySelector('.button-icon-send')
            if (!button || button.disabled) throw new Error('ollama-ui:Send-unavailable')
            button.click(); button.click()
        })()`)
    }
    reroll(id) { return this.click(row(id) + ' .button-icon-reroll') }
    selectCandidate(id, direction) {
        return this.click(row(id) + (direction < 0 ? ' .button-icon-unreroll' : ' button[title="Next response"]'))
    }
    candidatePage(id, page) {
        return until(() => this.evaluate(`document.querySelector(${q(row(id) + ' [aria-label="Response candidates"]')})?.textContent.trim()`),
            value => value === page, 'visible response candidate page')
    }
    async continueResponse() {
        assert.equal(await this.evaluate("document.querySelector('textarea.text-input-area')?.value"), '',
            'Continue starts with an empty composer')
        await this.click('.button-icon-send + button')
        await until(() => this.evaluate(`(() => {
            const item = [...document.querySelectorAll('span')].find(span => span.textContent === 'Continue Response')?.parentElement
            if (!item || !item.getClientRects().length || item.classList.contains('text-textcolor2')) return false
            item.click()
            return true
        })()`), Boolean, 'Continue Response ready')
    }
    stop() { return this.click('button[aria-labelledby="cancel"]') }
    async ticket() {
        const witness = await until(() => this.witness(), value => value.events.some(event =>
            event.command === 'native_generation_reserve_ollama' && event.result?.ticket), 'product reservation')
        return witness.events.find(event => event.command === 'native_generation_reserve_ollama' && event.result?.ticket).result.ticket
    }
    status(ticket) { return this.invoke('native_generation_status', { ticket, waitMs: 0 }) }
    settled(ticket) {
        return until(() => this.status(ticket), value => !['reserved', 'running'].includes(value.phase) && !value.pendingCommit,
            'terminal native status')
    }
    conversation(id = conversationId) {
        return this.invoke('pds_read_conversation', { characterId, conversationId: id, lease: null }).then(result => result.value)
    }
    messages(id = conversationId) { return this.conversation(id).then(value => value.message) }
    async shown(id, text, { exactBody = false } = {}) {
        try {
            await until(() => this.evaluate(`(() => {
                const rows = [...document.querySelectorAll(${q(row(id))})].filter(e => e.getClientRects().length)
                if (rows.length !== 1) return false
                return ${exactBody}
                    ? rows[0].querySelector('.chattext')?.innerText.trim() === ${q(text)}
                    : rows[0].innerText.includes(${q(text)})
            })()`), Boolean, 'visible output row')
        } catch (error) {
            if (error?.message === 'ollama-ui:timeout:visible output row') {
                let evidence = { captureSkipped: 'closed-page' }
                try {
                    if (this.page.isOpen()) {
                        const response = await this.page.send('Runtime.evaluate', { expression: `(() => {
                            const rows = [...document.querySelectorAll(${q(row(id))})]
                            return { matchingRows: rows.length, visibleRows: rows.filter(element => element.getClientRects().length).length,
                                omittedRows: Math.max(0, rows.length - 4), rows: rows.slice(0, 4).map(element => ({
                                    hasLayout: element.getClientRects().length > 0,
                                    text: element.innerText.replace(/\\s+/g, ' ').trim().slice(0, 512),
                                })) }
                        })()`, awaitPromise: false, returnByValue: true }, 3_000)
                        evidence = response.exceptionDetails || !response.result?.value
                            ? { captureFailed: true } : response.result.value
                    }
                } catch { evidence = { captureFailed: true } }
                try { console.log('Visible output row timeout evidence: ' + JSON.stringify(evidence)) } catch {}
            }
            throw error
        }
    }
    errorDialogs() {
        return this.evaluate(`[...document.querySelectorAll('.z-modal h2')].filter(e => e.getClientRects().length
            && e.textContent === 'Error').map(e => e.parentElement.innerText.replace(/\\s+/g, ' ').trim().slice(0, 256))`)
    }
    async error(text, { exact = false } = {}) {
        await until(() => this.evaluate(`[...document.querySelectorAll('.z-modal h2')].some(e =>
            e.getClientRects().length && e.textContent === 'Error' &&
            (${exact} ? e.nextElementSibling?.innerText.trim() === ${q(text)} : e.parentElement.innerText.includes(${q(text)})))`),
        Boolean, 'visible error dialog')
    }
    async captureFailure(fixture) {
        const response = await this.page.send('Runtime.evaluate', { expression: `(() => {
            const evidence = {}
            const scalar = value => typeof value === 'string' ? value.slice(0, 96)
                : typeof value === 'number' && Number.isFinite(value) || typeof value === 'boolean' ? value : null
            try {
                const witness = globalThis.__risunestOllamaUi.witness.snapshot()
                const events = witness.events.length > 32
                    ? [...witness.events.slice(0, 16), ...witness.events.slice(-16)] : witness.events
                evidence.commands = events.map(event => ({
                    command: String(event.command).slice(0, 96), state: String(event.state).slice(0, 32),
                    invocationOrder: scalar(event.invocationOrder), completionOrder: scalar(event.completionOrder),
                    phase: scalar(event.result?.phase ?? event.result?.at), dispatch: scalar(event.result?.dispatch),
                    output: scalar(event.result?.output), checkpoint: scalar(event.result?.checkpoint),
                    unsupported: scalar(event.result?.unsupported), intentKind: scalar(event.intentKind),
                }))
                evidence.omittedCommands = Math.max(0, witness.events.length - 32)
                evidence.pluginCalls = witness.pluginCalls
                evidence.conversationReads = witness.conversationReads
            } catch { evidence.commandCaptureFailed = true }
            try {
                const snapshot = globalThis.__risunestExecutionProfile.snapshot(${q(this.manifest.identity)})
                const ids = ['send.preparation', 'send.history-window', 'request.wrapper', 'request.main', 'request.ollama',
                    'response.application', 'tokenizer.encode', 'tokenizer.explicit', 'tokenizer.chat', 'tokenizer.chats']
                evidence.counters = Object.fromEntries(ids.map(id => {
                    const value = snapshot.counts[id]?.['must-be-native']
                    return [id, Number.isFinite(value) ? value : null]
                }))
            } catch { evidence.counterCaptureFailed = true }
            try {
                const visible = element => element.getClientRects().length > 0
                const available = selector => {
                    const elements = [...document.querySelectorAll(selector)].filter(visible)
                    return { visible: elements.length, enabled: elements.filter(element => !element.disabled).length }
                }
                evidence.dom = { modals: [...document.querySelectorAll('.z-modal')].filter(visible).slice(0, 6).map(element => ({
                    heading: (element.querySelector('h2')?.textContent ?? '').trim().slice(0, 128),
                    message: element.innerText.replace(/\\s+/g, ' ').trim().slice(0, 384),
                })), send: available('.button-icon-send'), cancel: available('button[aria-labelledby="cancel"]') }
            } catch { evidence.domCaptureFailed = true }
            return evidence
        })()`, awaitPromise: false, returnByValue: true }, 3_000)
        if (response.exceptionDetails || !response.result?.value) throw new Error('ollama-ui:failure-capture-unavailable')
        return { ...response.result.value, fixtureRequests: Number.isFinite(fixture?.requestCount) ? fixture.requestCount : null }
    }
    async navigate(name) {
        await this.click('.button-icon-send + button, button[aria-labelledby="cancel"] + button')
        await until(() => this.evaluate(`(() => {
            const spans = [...document.querySelectorAll('span')].filter(e => e.getClientRects().length && e.textContent === 'Chat List')
            if (spans.length !== 1) return false
            spans[0].parentElement.click()
            return true
        })()`), Boolean, 'Chat List menu')
        await until(() => this.evaluate(`(() => {
            const headings = [...document.querySelectorAll('h2')].filter(e => e.getClientRects().length && e.textContent === 'Chat List')
            if (headings.length !== 1) return false
            const panel = headings[0].parentElement.parentElement
            const buttons = [...panel.querySelectorAll('button')].filter(e => e.textContent.trim() === ${q(name)})
            if (buttons.length !== 1) return false
            buttons[0].click()
            return true
        })()`), Boolean, 'conversation selection')
    }
    async openSidebar() {
        if (await this.evaluate(`[...document.querySelectorAll('.rs-sidebar')].some(element => element.getClientRects().length)`)) return
        await this.click('button[aria-label="Menu"], button[aria-label^="Menu,"]')
    }
    async navigateSidebar(name) {
        await this.openSidebar()
        await until(() => this.evaluate(`(() => {
            const choices = [...document.querySelectorAll('button[data-risu-chat-idx]')].filter(button =>
                button.getClientRects().length && !button.disabled
                    && button.querySelector(':scope > span')?.textContent.trim() === ${q(name)})
            if (choices.length !== 1) return false
            choices[0].click()
            return true
        })()`), Boolean, 'sidebar conversation selection')
    }
    async editEarlier() {
        await this.click(`${row('message-a')} .button-icon-edit`)
        await this.fill(`${row('message-a')} textarea`, edited)
        await this.click(`${row('message-a')} .button-icon-edit`)
    }
}

function verifyNativeEvents(witness, { execute = true } = {}) {
    for (const command of ['native_generation_host_init', 'native_generation_reserve_ollama']) {
        assert.ok(witness.events.some(event => event.command === command && event.state === 'resolved'), command)
    }
    const executes = witness.events.filter(event => event.command === 'native_generation_execute')
    assert.equal(executes.length, execute ? 1 : 0, 'Only the real product Send issues execute')
    if (execute) assert.equal(executes[0].state, 'resolved')
}
const sameTicket = (actual, expected) => actual?.epoch === expected.epoch && actual?.sequence === expected.sequence
const executes = witness => witness.events.filter(event => event.command === 'native_generation_execute')

export function verifyTerminalWitness(witness, ticket, phase, { requireStatus = true } = {}) {
    if (requireStatus) assert.ok(witness.events.some(event => event.command === 'native_generation_status'
        && event.state === 'resolved' && sameTicket(event.result?.ticket, ticket)
        && event.result.phase === phase), 'Real product observes this ticket terminal status')
    assert.ok(witness.events.some(event => event.command === 'native_generation_proof'
        && event.state === 'resolved' && sameTicket(event.result?.ticket, ticket)
        && event.result.at === phase), 'Real product receives this ticket terminal adoption proof')
}

/** The real product executed the stopped Send once, received it Cancelled from that execute without cancelling it, and
 * adopted its terminal proof. */
export function verifyTriggerStopWitness(witness, ticket) {
    verifyNativeEvents(witness)
    const [execute] = executes(witness)
    assert.ok(sameTicket(execute.result?.ticket, ticket) && execute.result.phase === 'cancelled',
        'The real product receives the stopped Send as Cancelled from execute')
    assert.ok(!witness.events.some(event => event.command === 'native_generation_cancel'), 'The real product never cancels a stopped Send')
    verifyTerminalWitness(witness, ticket, 'cancelled', { requireStatus: false })
}

export function verifyRecoveryWitness(before, recovered, ticket, phase, { committed = false, beforeRows, recoveredRows } = {}) {
    verifyNativeEvents(before)
    assert.equal(executes(recovered).length, 0, 'Recovery never executes generation')
    assert.equal(executes(before).length + executes(recovered).length, 1, 'One execute across renderer loss')
    if (committed) {
        // The pre-loss proof is withheld from its caller. Startup loads the committed projection directly.
        assert.ok(recovered.events.some(event => event.command === 'native_generation_active'
            && event.state === 'resolved' && Array.isArray(event.result)
            && !event.result.some(record => sameTicket(record.ticket, ticket))), 'Startup observes the committed ticket is inactive')
        assert.ok(Array.isArray(beforeRows) && Array.isArray(recoveredRows), 'Committed snapshot rows are captured')
        assert.deepEqual(recoveredRows, beforeRows, 'Full ordered rows survive committed snapshot initialization')
        return 'committed snapshot initialization'
    }
    verifyTerminalWitness(recovered, ticket, phase)
    return 'active-ticket recovery'
}

function verifyRestartProfile(snapshot, manifest, sendSnapshot) {
    assert.equal(snapshot.counts['send.entry']['allowed-webview'], 0, 'Restart never enters Send')
    assertNoJsProcessing(sendSnapshot, manifest)
    for (const counts of Object.values(snapshot.counts)) {
        assert.ok(Object.values(counts).every(value => Number.isSafeInteger(value) && value >= 0), 'Valid restart counts')
    }
    // Keep the restart identity and combine only actual counts from the original Send and restart.
    const combined = structuredClone(snapshot)
    for (const [id, counts] of Object.entries(sendSnapshot.counts)) {
        for (const [engine, value] of Object.entries(counts)) combined.counts[id][engine] += value
    }
    assertNoJsProcessing(combined, manifest)
}

export async function verifyRestart(driver, manifest, sendSnapshot, checkRows, startupOptions) {
    await driver.begin()
    await driver.startApp(startupOptions)
    await checkRows(driver)
    const snapshot = await driver.profile(true)
    verifyRestartProfile(snapshot, manifest, sendSnapshot)
    const witness = await driver.witness()
    assert.equal(executes(witness).length, 0, 'Restart never executes generation')
    return { snapshot, witness }
}

/** An owner that commits during the product's Issued adoption still completes, without a renderer cancellation. */
export function verifyUnheldCompletion(witness, status) {
    const cancels = witness.events.filter(event => event.command === 'native_generation_cancel')
    assert.equal(cancels.length, 0, `The product cancelled an unheld native completion (${cancels.map(event =>
        `${event.state} ${event.result?.phase}/${event.result?.cancelDecision}`).join(', ')})`)
    assert.equal(status.phase, 'completed', 'An unheld native reply completes')
}

function verifyIssued(proof, { requireLastMemory = true } = {}) {
    assert.equal(proof.at, 'issued')
    assert.equal(proof.receipts.output, null)
    assert.equal(proof.outputMessageId, null)
    assert.ok(proof.receipts.effects.length > 0, 'Verified pre-dispatch effect receipts')
    for (const key of [['root', 'statics'], ['character', characterId, 'lastInteraction']]) {
        assert.ok(proof.affectedUnitKeys.includes(JSON.stringify(key)))
    }
    if (requireLastMemory) assert.ok(proof.affectedUnitKeys.includes(conversationUnit('lastMemory')))
}
export function verifyJsControl(snapshot, manifest, { historyLimit = false, requestOllama = true, appliesResponse = true } = {}) {
    // Reuse all observer identity/shape checks with a copy whose processing entries are zero.
    const zero = structuredClone(snapshot)
    for (const counts of Object.values(zero.counts)) {
        assert.ok(Object.values(counts).every(value => Number.isSafeInteger(value) && value >= 0), 'Valid JS control counts')
        counts['must-be-native'] = 0; counts['web-only'] = 0
    }
    assertNoJsProcessing(zero, manifest)
    const counterIds = ['send.preparation', 'send.history-window', 'request.wrapper', 'request.main', 'request.ollama',
        'response.application', 'tokenizer.encode', 'tokenizer.explicit', 'tokenizer.chat', 'tokenizer.chats']
    console.log('JS control counters: ' + JSON.stringify(Object.fromEntries(
        counterIds.map(id => [id, snapshot.counts[id]['must-be-native']]))))
    if (historyLimit) assert.ok(snapshot.counts['send.history-window']['must-be-native'] > 0, 'JS history-window positive control')
    else assert.equal(snapshot.counts['send.history-window']['must-be-native'], 0, 'JS fixture leaves generation history limit disabled')
    for (const id of ['send.preparation', 'request.wrapper', 'request.main']) {
        assert.ok(snapshot.counts[id]['must-be-native'] > 0, `JS positive control: ${id}`)
    }
    assert.equal(snapshot.counts['response.application']['must-be-native'] > 0, appliesResponse, 'JS response application')
    if (!requestOllama) assert.equal(snapshot.counts['request.ollama']['must-be-native'], 0, 'This Custom API Send never uses the Ollama request')
    else assert.ok(snapshot.counts['request.ollama']['must-be-native'] > 0, 'JS positive control: request.ollama')
    assert.ok(['tokenizer.encode', 'tokenizer.explicit', 'tokenizer.chat', 'tokenizer.chats']
        .some(id => snapshot.counts[id]['must-be-native'] > 0), 'JS tokenizer positive control')
}

const isJsControl = name => name === 'JS' || name === 'JS-HISTORY'
const hasHistoryLimit = name => name === 'JS-HISTORY' || name === 'NATIVE-HISTORY'

const witnessHistoryRows = 80
function historyWitnessFixture() {
    const seed = structuredClone(fixtureData)
    // All transformed turns fit the provider context, but the window budget measures the original text.
    seed.character.customscript = [{ type: 'editprocess', in: '^History turn ([0-9]+): .+$', out: 'History turn $1.' }]
    seed.messages = Array.from({ length: witnessHistoryRows }, (_, index) => ({
        role: index % 2 ? 'char' : 'user', chatId: 'history-' + index,
        data: `History turn ${index}: ` + 'a b c d '.repeat(64),
    }))
    seed.messages.push({ role: 'user', chatId: 'composer', data: input })
    return seed
}

export function verifyHistorySuffix(messages) {
    const turns = messages.flatMap(message => [...message.content.matchAll(/History turn (\d+)\./g)].map(match => Number(match[1])))
    assert.ok(turns.length > 0 && turns.length < witnessHistoryRows, 'Provider receives a nonempty history suffix and omits the oldest turn')
    assert.deepEqual(turns, Array.from({ length: turns.length }, (_, index) => witnessHistoryRows - turns.length + index),
        'Provider history is the contiguous recent suffix in order')
    return turns[0]
}

export const historyComparisonProfile = Object.freeze({
    rows: 1000, charactersPerRow: 4000, maxContext: fixtureData.preset.maxContext, historyLimit: false, model: 'ollama-hosted',
})

export function seedHistoryComparison(driver, native, origin, historyLimit) {
    return driver.seed(origin, native, false, historyLimit, null, null,
        historyComparisonProfile.rows, null, historyComparisonProfile.charactersPerRow)
}

export async function openHistoryComparison(driver) {
    await driver.evaluate('globalThis.__risunestOllamaUi.witness.begin()')
    await driver.startApp()
    await until(() => driver.witness(), value => value.conversationReads.maxWindowRows > 0, 'opened windowed history')
    const { conversationReads } = await driver.evaluate('globalThis.__risunestOllamaUi.witness.end()')
    assert.equal(conversationReads.complete, 0, 'Conversation opens without a full WebView read')
    assert.ok(conversationReads.maxWindowRows <= viewportBudget, 'Opening history reads fit within a viewport page')
    return conversationReads
}

export async function runHistoryComparison({ name, driver, fixture, manifest, native, historyLimit = false, measure, restart, historyOracle }) {
    const before = measure ? null : await driver.messages()
    const initialCount = before?.length ?? historyComparisonProfile.rows
    fixture.setReply({ content: reply })
    await driver.begin()
    let outcome
    if (measure) {
        await driver.fill('textarea.text-input-area', input)
        outcome = await measure(reply)
    } else await driver.send()
    const { outputId, ...measurement } = outcome ?? {}
    // Reading the full stored conversation here is deliberately outside memory and latency observation.
    await driver.idle()
    await fixture.waitForRequests(1)
    assert.equal(fixture.requestCount, 1)
    const [request] = fixture.requests
    assert.equal(request.method, 'POST')
    assert.equal(request.url, '/api/chat')
    assert.equal(request.json.stream, false)
    assert.ok(request.json.messages.some(message => message.role === 'user' && message.content === input),
        'The real provider request carries the composer input')
    const rows = await until(() => driver.messages(), stored => stored.at(-1)?.role === 'char'
        && stored.at(-1)?.data === reply && (!outputId || stored.at(-1).chatId === outputId), 'history reply persisted')
    assert.equal(rows.length, initialCount + 2)
    assert.deepEqual([rows.at(-2).role, rows.at(-2).data], ['user', input])
    const output = rows.at(-1)
    if (before) {
        assert.equal(before.length, witnessHistoryRows)
        assert.deepEqual(rows.slice(0, initialCount), before, 'History Send preserves all earlier rows in order')
        await driver.shown(output.chatId, reply, { exactBody: true })
    }

    const witness = await driver.witness()
    const snapshot = await driver.profile(true)
    if (native) {
        verifyNativeEvents(witness)
        const reservations = witness.events.filter(event => event.command === 'native_generation_reserve_ollama')
        assert.equal(reservations.length, 1, 'One native reservation')
        const [reservation] = reservations
        assert.ok(reservation.result?.ticket, 'The native Send was admitted')
        assert.equal(reservation.intentKind, 'ordinary')
        assert.equal(reservation.historyWindowMultiplier, historyLimit ? 2 : null)
        verifyTerminalWitness(witness, reservation.result.ticket, 'completed')
        assertNoJsProcessing(snapshot, manifest)
    } else {
        assert.equal(witness.events.length, 0, 'The TypeScript control runs no native generation command')
        verifyJsControl(snapshot, manifest, { historyLimit })
    }
    if (native || historyLimit) {
        assert.equal(witness.conversationReads.complete, 0, 'Send never promotes the conversation in the WebView')
        assert.ok(witness.conversationReads.maxWindowRows <= viewportBudget, 'WebView reads fit within a viewport page')
    }
    const firstHistoryTurn = before ? verifyHistorySuffix(request.json.messages) : null
    const requestHash = sha256(request.text)
    if (historyOracle) assert.equal(requestHash, historyOracle.requestHash, 'Native request bytes match the real TypeScript Send')
    let restartEvidence
    if (restart) {
        const next = await restart(driver)
        restartEvidence = native
            ? await verifyRestart(next, manifest, snapshot, async current => {
                assert.deepEqual(await current.messages(), rows, 'Native history rows survive process restart')
                await current.shown(output.chatId, reply, { exactBody: true })
            })
            : await verifyJsRestart(next, manifest, snapshot, rows, output)
        assert.equal(fixture.requestCount, 1, 'History restart never redispatches')
    }
    return {
        name, passed: true, route: native ? 'native' : 'typescript', requests: fixture.requestCount,
        storedRows: rows.length, requestBytes: Buffer.byteLength(request.text), requestHash, firstHistoryTurn,
        ...(before ? { request: request.json, output: { role: output.role, text: output.data }, witness, snapshot, restartEvidence } : {}),
        conversationReads: witness.conversationReads, ...measurement,
    }
}

function openAiSetup(name, origin) {
    const folder = '../../fixtures/rust-core/native-generation/openai-compatible/'
    const corpus = JSON.parse(readFileSync(new URL(folder + 'owner-response.cases.json', import.meta.url), 'utf8'))
    const seed = corpus.base
    const caseId = name === 'OPENAI-HTTP' ? 'retries-2-failing' : name === 'OPENAI-CANCEL' ? 'cancel-held' : 'reply-text'
    const entry = corpus.cases.find(value => value.id === caseId)
    assert.ok(entry, 'OpenAI fixture case exists')
    const baseUrl = new URL(origin)
    assert.equal(baseUrl.origin, origin)
    assert.equal(baseUrl.protocol, 'http:')
    assert.equal(baseUrl.hostname, '127.0.0.1')
    assert.ok(baseUrl.port, 'Use only the owned loopback fixture')
    seed.preset.forceReplaceUrl = 'risu::' + origin + CHAT_COMPLETIONS_PATH
    seed.preset.customAPIFormat = 0
    Object.assign(seed.root, entry.root, {
        useStreaming: isOpenAiStreamScenario(name),
        ...(isOpenAiStreamScenario(name) ? { streamingDisplayOptimizationMode: 'off' } : {}),
        usePlainFetch: false,
        additionalParams: [['header::X-Synthetic-Header', openAiHeaderValue], ['nested.option', 'json::{"sample":true}']],
    })
    if (isClaudeCounterScenario(name)) {
        seed.root.customTokenizer = 'claude'
        const claude = JSON.parse(readFileSync(new URL('../../fixtures/rust-core/native-generation/anthropic/send.cases.json', import.meta.url), 'utf8'))
        const { oldQuestion, repetitions } = claude.cases.find(value => value.id === 'claude-token-budget').history
        seed.messages.at(-1).data = 'Claude counter: ' + oldQuestion.repeat(repetitions).trimEnd()
    }
    const expected = JSON.parse(readFileSync(new URL(folder + 'owner-response.expected.json', import.meta.url), 'utf8'))
        .cases.find(value => value.id === caseId).result
    return {
        seed, entry, expected, origin, input: seed.messages.at(-1).data,
        model: seed.preset.customProxyRequestModel, key: seed.preset.proxyKey,
    }
}

const readAnthropicFixture = file => JSON.parse(readFileSync(
    new URL('../../fixtures/rust-core/native-generation/anthropic/' + file, import.meta.url), 'utf8'))

function anthropicSetup(name, origin) {
    const read = readAnthropicFixture
    const address = new URL(origin)
    assert.equal(address.origin, origin)
    assert.equal(address.protocol, 'http:')
    assert.equal(address.hostname, '127.0.0.1')
    assert.ok(address.port, 'Use only the owned loopback fixture')

    const scenario = anthropicScenarios[name]
    const { base: seed, cases } = read('send.cases.json')
    const proxy = cases.find(value => value.id === 'reverse-proxy-autofill')
    const sendCase = scenario.sendCase && cases.find(value => value.id === scenario.sendCase)
    const ownerCase = scenario.ownerCase && read('owner-response.cases.json').cases.find(value => value.id === scenario.ownerCase)
    if (scenario.sendCase) assert.ok(sendCase, 'Anthropic Send fixture case exists')
    if (scenario.ownerCase) assert.ok(ownerCase, 'Anthropic owner fixture case exists')
    const success = read('send.expected.json').cases.find(value => value.id === proxy.id).result
    const owner = ownerCase && read('owner-response.expected.json').cases.find(value => value.id === ownerCase.id).result
    const key = 'synthetic-anthropic-proxy-key'
    Object.assign(seed.preset, proxy.preset, sendCase?.preset, {
        forceReplaceUrl: proxy.preset.forceReplaceUrl.replace('{origin}', origin), proxyKey: key,
    })
    const streaming = Boolean(scenario.streaming)
    const additionalParams = [['header::X-Synthetic-Header', anthropicHeaderValue], ['metadata', 'json::{"user_id":"synthetic"}']]
    const thinking = sendCase?.id === 'budget-thinking' ? { type: 'enabled', budget_tokens: sendCase.preset.thinkingTokens } : null
    if (thinking) additionalParams.push(['thinking', 'json::' + q(thinking)])
    Object.assign(seed.root, ownerCase?.root, sendCase?.root, {
        useStreaming: streaming, usePlainFetch: false, customTokenizer: 'claude', additionalParams,
        ...(streaming ? { streamingDisplayOptimizationMode: 'off', streamingThoughtMode: 'recent' } : {}),
    })
    const expectedReply = success.stored.outputs[0]
    return {
        seed, ownerCase, owner, origin, streaming, refusal: scenario.refusal, path: proxy.expectPath,
        input: seed.messages.at(-1).data, model: seed.preset.customProxyRequestModel, key, expectedReply, thinking,
    }
}

function windowedHypaFixture(seed, observation) {
    const rawTurn = 'a b c d '.repeat(64).trimEnd()
    const prefix = Array.from({ length: 1536 }, (_, index) => ({
        role: index % 2 ? 'char' : 'user', chatId: 'covered-hypa-' + index,
        data: 'Covered Hypa turn ' + index + ': ' + rawTurn,
    }))
    const suffix = seed.messages.map((row, index) => ({ ...row, data: 'Kept Hypa turn ' + (index + 1) + ': ' + rawTurn }))
    const boundaryMemo = prefix.at(-1).chatId
    const summaries = [
        { text: 'The old lantern was found.', chatMemos: [prefix[0].chatId], isImportant: true, tags: [] },
        { text: 'The traveller reached the bridge.', chatMemos: [prefix.at(-2).chatId, boundaryMemo], isImportant: false, tags: [] },
    ]
    const orphan = { text: 'This summary has no living memo.', chatMemos: ['missing-hypa-memo'], isImportant: false, tags: [] }
    seed.messages = [...prefix, ...suffix]
    // The raw suffix hits the window budget before the boundary, while the processed suffix fits the provider context.
    seed.character.customscript = [{ type: 'editprocess', in: '^Kept Hypa turn ([0-9]+): .+$', out: 'Kept Hypa turn $1.' }]
    seed.preset.maxContext = 320
    seed.conversation.hypaV3Data = { summaries: [...summaries, orphan] }
    observation.before.hypaV3Data.value = seed.conversation.hypaV3Data
    observation.afterReloadStored.hypaV3Data.value = {
        summaries,
        metrics: { lastImportantSummaries: [0], lastRecentSummaries: [1], lastSimilarSummaries: [], lastRandomSummaries: [] },
    }
    return {
        boundaryMemo, boundaryIndex: prefix.length - 1,
        prompt: [
            { role: 'system', content: '<Previous Conversation><Past Events Summary>\n'
                + summaries.map(summary => summary.text).join('\n\n') + '\n</Past Events Summary></Previous Conversation>' },
            ...suffix.map((row, index) => ({ role: row.role === 'char' ? 'assistant' : 'user', content: 'Kept Hypa turn ' + (index + 1) + '.' })),
            { role: 'user', content: input },
        ],
    }
}

function memorySetup({ caseId, historyWindow }, origin) {
    const read = name => readFileSync(new URL('../../fixtures/rust-core/memory/' + name, import.meta.url), 'utf8')
    const source = read('send.cases.json')
    const corpus = JSON.parse(source)
    const expected = JSON.parse(read('send.expected.json'))
    assert.equal(expected.fixtureSha256, sha256(source), 'Memory TypeScript oracle fixture hash')
    const entry = corpus.cases.find(entry => entry.id === caseId)
    const observation = expected.cases.find(captured => captured.id === caseId).result
    assert.equal(entry.nativeDecline, null)
    assert.deepEqual(entry.steps.map(step => step.phase), observation.trace.map(step => step.phase))
    const embeddings = entry.steps.some(step => step.phase === 'embedding')
    const seed = corpus.base
    Object.assign(seed.root, entry.root)
    Object.assign(seed.preset, entry.preset)
    Object.assign(seed.conversation, entry.conversation)
    // The real composer adds a turn. Keep enough context after the captured first batch to send the primary request.
    if (caseId === 'hypav3-summary-success') seed.preset.maxContext = 290
    const window = historyWindow ? windowedHypaFixture(seed, observation) : null
    let composer = input
    if (embeddings) {
        const endpoint = new URL(origin)
        assert.ok(endpoint.protocol === 'http:' && endpoint.hostname === '127.0.0.1' && endpoint.origin === origin,
            'Memory witnesses use only the owned loopback origin')
        if (entry.mode === 'hypav2') {
            const embedding = observation.trace.find(step => step.phase === 'embedding')
            seed.root.hypaCustomSettings = { key: seed.root.supaMemoryKey, model: JSON.parse(embedding.body).model }
            seed.root.hypaModel = 'custom'
        }
        seed.root.hypaCustomSettings.url = origin + '/v1'
        seed.duplicateHistory = entry.mode === 'hanurai'
        // Submit the captured last turn so the live run preserves the exact auxiliary input.
        composer = seed.messages.at(-1).data
    } else seed.messages.push({ role: 'user', data: input })
    return { seed, entry, observation, composer, window, fixtureSha256: expected.fixtureSha256 }
}

export async function startScenario(driver, name, origin) {
    assert.ok(scenarios.includes(name))
    if (name === unsupportedRunScenario) return startUnsupportedRun(driver, origin)
    if (name === miniLmUnavailableScenario) {
        driver.memory = memorySetup({ caseId: 'hypav3-remote-similarity-picks-middle' }, origin)
        const { seed } = driver.memory
        seed.root.hypaModel = 'MiniLM'
        delete seed.root.hypaCustomSettings
        await driver.seed(origin, true, false, false, null, null, 2, null, 0, null, seed)
        await driver.startApp()
        return
    }
    if (name === 'ANTHROPIC-DEFAULT-RESERVE') {
        const { prebuiltPresets: { OAI2 } } = await import('../../../src/ts/process/templates/templates.ts')
        assert.equal(OAI2.aiModel, 'claude-sonnet-4-6')
        assert.ok(OAI2.promptTemplate.some(card => card.text?.includes('{{prefill_supported}}')))
        const { base: seed } = readAnthropicFixture('send.cases.json')
        seed.preset = { ...OAI2, id: seed.preset.id }
        driver.directPresetId = seed.preset.id
        await driver.evaluate('globalThis.__risunestOllamaUi.witness.restrictToReservation()')
        await driver.seed(origin, true, false, false, null, null, 2, null, 0, null, seed)
        // Keep the startup gate closed: this case only uses reserve, status and cancellation.
        return
    }
    if (Object.hasOwn(directReservationModels, name)) {
        const { base: seed } = JSON.parse(readFileSync(new URL(
            '../../fixtures/rust-core/native-generation/openai-compatible/owner-response.cases.json', import.meta.url), 'utf8'))
        const aiModel = directReservationModels[name]
        const credential = Object.hasOwn(directGeminiReserveModels, name)
            ? { google: { accessToken: 'synthetic-gemini-reserve-key' } }
            : name === directOpenRouterReserve ? { openrouterKey: 'synthetic-openrouter-reserve-key' }
                : name === directNanoGptReserve ? { nanogptKey: 'synthetic-nanogpt-reserve-key' }
                    : name === directDeepSeekReserve ? { OaiCompAPIKeys: { deepseek: 'synthetic-deepseek-reserve-key' } }
                        : { openAIKey: 'synthetic-openai-reserve-key' }
        Object.assign(seed.root, { aiModel, useStreaming: true, ...credential })
        seed.preset.aiModel = aiModel
        if (name === directRerollReserve) {
            const rows = rerollFixture.messages
            const startIndex = rows.findIndex(row => row.chatId === 'reroll-original')
            assert.ok(startIndex > 0)
            seed.root.useStreaming = false
            seed.preset.useStreaming = false
            seed.initialMessages = rows.slice(0, startIndex)
            seed.conversation.rerollRecovery = {
                attemptId: 'synthetic-direct-stock-reroll', phase: 'generating', startIndex,
                anchorId: rows[startIndex - 1].chatId, original: rows.slice(startIndex), responseCount: 1, outputs: {},
            }
        }
        if (name === directOpenRouterReserve) seed.preset.openrouterRequestModel = 'openrouter/auto'
        if (name === directDeepSeekReserve) seed.preset.deepseekThinkingType = 'off'
        if (name === directNanoGptReserve) Object.assign(seed.root, {
            nanogptRequestModel: 'openai/gpt-4o-mini', nanogptRequestModelName: 'Synthetic NanoGPT model',
            nanogptUseSubscriptionEndpoint: false,
        })
        delete seed.preset.forceReplaceUrl
        delete seed.preset.proxyKey
        delete seed.preset.customProxyRequestModel
        driver.directPresetId = seed.preset.id
        await driver.evaluate('globalThis.__risunestOllamaUi.witness.restrictToReservation()')
        await driver.seed(origin, true, false, false, null, null, 2, null, 0, null, seed)
        return
    }
    if (isEmbeddingMemoryScenario(name)) {
        const { native, caseId = 'hanurai-remote-embedding' } = embeddingMemoryScenarios[name]
        driver.memory = memorySetup({ caseId }, origin)
        await driver.seed(origin, native, false, false, null, null, 2, null, 0, null, driver.memory.seed)
    } else if (Object.hasOwn(memoryScenarios, name)) {
        driver.memory = memorySetup(memoryScenarios[name])
        await driver.seed(origin, Boolean(memoryControlFor(name)), false, Boolean(driver.memory.window), null, null, 2, null, 0, null, driver.memory.seed)
        if (driver.memory.window) {
            driver.memory.openingReads = await openHistoryComparison(driver)
            return
        }
    } else if (isAnthropicScenario(name)) {
        driver.anthropic = anthropicSetup(name, origin)
        await driver.seed(origin, !['ANTHROPIC-JS', 'ANTHROPIC-STREAM-JS'].includes(name), false, false, null, null, 2, null, 0, null, driver.anthropic.seed)
    } else if (isOpenAiScenario(name)) {
        driver.openAi = openAiSetup(name, origin)
        await driver.seed(origin, !isOpenAiJs(name), false, false, null, null, 2, null, 0, null, driver.openAi.seed)
        if (isClaudeCounterScenario(name)) {
            await driver.evaluate('globalThis.__risunestOllamaUi.witness.blockTokenizeBatch()')
        }
    } else if (Object.hasOwn(triggerScenarios, name)) {
        driver.trigger = loadTriggerOracle(name)
        // The stop row is an effect row with its own history; its trigger is seeded over the ordinary synthetic history.
        if (driver.trigger.triggerscript) await driver.seed(origin, true, false, false, null, driver.trigger.triggerscript)
        else await driver.seed(origin, true, false, false, driver.trigger)
    } else if (name === 'LORE' || name === 'MODULE' || name === 'LORE-MODULE') {
        driver.lore = loadLoreOracle(name === 'MODULE' ? moduleCaseId : loreCaseId)
        if (name === 'LORE-MODULE') {
            const entry = fixtureData.cases.find(value => value.id === 'lore-inactive-nonempty')
            const module = entry?.root?.modules?.find(value => value.id === 'unselected-lore-module')
            assert.ok(module?.lorebook?.length === 1, 'Selected-module control fixture')
            driver.lore.module = { ...structuredClone(module), customModuleToggle: 'synthetic=Synthetic module caption=caption' }
        }
        await driver.seed(origin, true, false, false, driver.lore)
    } else if (Object.hasOwn(responseScenarios, name)) {
        driver.response = loadResponseOracle(name)
        const { seed, scriptstate, postParserLua } = driver.response
        await driver.seed(origin, true, false, Boolean(postParserLua), null, null, 2, null, 0, seed ? null : scriptstate?.before, seed)
    } else if (pluginOracleScenarios.includes(name)) {
        await driver.seed(origin, name !== 'PLUGIN-JS', false, false, null, null, 2, pluginFixture(name === 'PLUGIN-EDITOUTPUT'))
    } else if (providerScenarios.includes(name) || Object.hasOwn(pluginRoundTripScenarios, name)) {
        const provider = providerScenarios.includes(name)
        const plugin = provider ? pluginProviderFixture(name) : pluginRoundTripFixture(name)
        let seed = null
        if (provider) {
            seed = structuredClone(fixtureData)
            seed.preset.aiModel = name === 'PLUG-PROV' ? 'custom' : 'pluginmodel:::' + providerName
            seed.preset.currentPluginProvider = providerName
            seed.root.requestRetrys = name === 'PLUG-PROV-FAIL' ? 1 : 0
            seed.root.useStreaming = !name.includes('STREAM')
        }
        if (name === 'PLUG-AFTER') {
            const source = readFileSync(new URL('../../fixtures/rust-core/provider/ollama-plugin.expected.json', import.meta.url), 'utf8')
            driver.pluginAfter = JSON.parse(source).cases.find(row => row.id === 'after-chain').result
            driver.pluginAfterOracleSha256 = sha256(source)
            seed = { ...fixtureData, character: { ...fixtureData.character,
                customscript: driver.pluginAfter.database.characters[0].customscript } }
        }
        await driver.seed(origin, true, false, false, null, null, 2, plugin, 0, null, seed)
        const codeHash = sha256(plugin.script)
        // These grants belong to this exact synthetic script in its fresh agent profile.
        const permissions = provider ? ['provider'] : name === 'PLUG-REPL' ? ['replacer', 'db'] : ['replacer']
        for (const permission of permissions) {
            await driver.invoke('pds_write_plugin_permission', { codeHash, permission, granted: true })
            await driver.invoke('pds_write_plugin_permission_grant', { pluginName: plugin.name, permission, lastGrantAt: Date.now() })
        }
    } else if (Object.hasOwn(streamScenarios, name)) {
        driver.streamOracle = loadStreamOracle(name)
        const { rules } = driver.streamOracle.captured
        const seed = rules.length ? { ...fixtureData, character: { ...fixtureData.character, customscript: rules } } : null
        await driver.seed(origin, true, false, false, null, null, name === 'STREAM-SUCC' ? noPromotionHistoryRows : 2,
            null, 0, null, seed, { useStreaming: true, streamingDisplayOptimizationMode: 'off' })
        if (name === 'STREAM-SUCC') {
            driver.streamOpeningReads = await openHistoryComparison(driver)
            return
        }
    } else if (name === 'REROLL-AUTO-CONTINUE') {
        await driver.seed(origin, true, false, true, null, null, 0, null, 0, null,
            { ...fixtureData, initialMessages: rerollAutoContinueRows() }, rerollAutoContinueSettings)
    } else if (rerollScenarios.includes(name)) {
        await driver.seed(origin, name !== 'REROLL-JS', false, true, null, null, 0, null, 0, null,
            { ...fixtureData, initialMessages: rerollFixture.messages })
    } else if (continueScenarios.includes(name)) {
        const compatible = isCompatibleContinueScenario(name)
        const settings = compatible ? openAiSetup(name, origin) : null
        const seed = settings?.seed ?? fixtureData
        if (compatible) {
            driver.openAi = settings
            seed.preset.promptTemplate = [
                { type: 'postEverything' },
                { type: 'chat', rangeStart: 0, rangeEnd: 'end' },
            ]
        }
        await driver.seed(origin, !name.endsWith('-JS'), name === 'UNSUPPORTED-CONTINUE', windowedContinue(name), null, null, 0, null, 0, null,
            { ...seed, initialMessages: continueSeedRows(name) },
            { useSayNothing: false, useStreaming: streamedContinue(name), streamingDisplayOptimizationMode: 'off',
                ...(compatible ? { autoContinueChat: false, autoContinueMinTokens: 0 } : {}) })
    } else if (autoContinueScenarios.includes(name)) {
        await driver.seed(origin, name !== 'AUTO-CONTINUE-JS', false, false, null, null, 0, null, 0, null,
            { ...fixtureData, initialMessages: autoContinueFixture.messages }, autoContinueFixture.settings)
    } else if (name === duplicateChatScenario) {
        const folder = { id: 'duplicate-folder', name: 'Synthetic source folder', folded: false }
        const messages = Array.from({ length: duplicateRowCount }, (_, index) => ({
            role: index % 2 ? 'char' : 'user', chatId: 'duplicate-row-' + index, data: 'Synthetic source line ' + index,
            ...(index === 256 ? { futureMessage: { preserve: 'page boundary 🧭' } } : {}),
        }))
        const baseChat = { ...fixtureData.conversation, isStreaming: false }
        const seed = { ...fixtureData, character: { ...fixtureData.character, chatFolders: [folder] }, initialChats: [
            { ...baseChat, message: [{ role: 'user', data: 'Original selected chat.', chatId: 'duplicate-active' }] },
            { ...baseChat, id: duplicateSourceId, name: duplicateSourceName, folderId: folder.id,
                bindedPersona: fixtureData.root.personas[0].id, promptPresetId: fixtureData.preset.id, message: messages },
            { ...baseChat, id: 'existing-duplicate', name: duplicateSourceName + ' (Copy)', message: [] },
        ] }
        await driver.seed(origin, false, false, true, null, null, 0, null, 0, null, seed)
    } else if (chatImportScenarios.includes(name)) {
        driver.allChatsGolden = JSON.parse(readFileSync(
            new URL('../../../src/ts/storage/tests/fixtures/allChatsExportGolden.json', import.meta.url), 'utf8'))
        const seed = { ...fixtureData, initialChats: [
            { ...fixtureData.conversation, isStreaming: false, message: [
                { role: 'user', data: 'Synthetic original question.', chatId: 'message-a' },
                { role: 'char', data: 'Synthetic original answer.', chatId: 'message-b' },
            ] },
            { ...fixtureData.conversation, id: 'conversation-other', name: 'Synthetic other',
                message: [{ role: 'user', data: otherText, chatId: 'message-other' }] },
        ], character: { ...fixtureData.character, chatFolders: [
            { id: driver.allChatsGolden.exported.folders[0].id, name: 'Synthetic existing folder', folded: false },
        ] } }
        await driver.seed(origin, false, false, false, null, null, 2, null, 0, null, seed)
        await driver.startApp()
        return
    } else if (chatExportScenarios.includes(name)) {
        driver.allChatsGolden = JSON.parse(readFileSync(
            new URL('../../../src/ts/storage/tests/fixtures/allChatsExportGolden.json', import.meta.url), 'utf8'))
        const { authorNotePresets, characters: [character] } = driver.allChatsGolden.database
        if (name !== allChatsExportScenario) {
            // The target row is visible without persisting a folder edit before export.
            character.chatFolders[0].folded = false
        }
        const root = { ...fixtureData.root, authorNotePresets }
        if (name === singleChatTxtScenario) {
            root.username = 'Synthetic unbound username'
            root.personas = [...root.personas, { ...root.personas[0], ...txtActivePersona }]
            character.chats[character.chatPage].bindedPersona = txtActivePersona.id
            character.chats[0].message.push(txtUnresolvedMessage)
        }
        const seed = { ...fixtureData, root,
            character: { ...fixtureData.character, ...character }, initialChats: character.chats }
        await driver.seed(origin, false, false, false, null, null, 0, null, 0, null, seed)
        await driver.startApp({ selectedCharacterId: character.chaId })
        return
    } else if (name === coldModuleScenario) {
        await driver.seed(origin, false, false)
        const value = (await driver.rootFields('modules')).fields
        assert.deepEqual(value.modules ?? [], [], 'The fresh synthetic profile contains no module')
        await driver.begin({ captureOpenedModule: true })
    } else if (name === inputScenario) {
        await driver.seed(origin, true, false, false, null, [inputTrigger], 2, inputPlugin, 0, null, null, {}, [inputScript])
    } else if (name === 'NATIVE-NO-PROMOTION') {
        await driver.seed(origin, true, false, false, null, null, noPromotionHistoryRows)
    } else if (hasHistoryLimit(name)) {
        await driver.seed(origin, !isJsControl(name), false, true, null, null, 2, null, 0, null, historyWitnessFixture())
    } else await driver.seed(origin, !isJsControl(name), name === 'UNSUPPORTED')
    await driver.startApp()
}

/** The seeded trigger must still be refused, or the case would silently run the native route. */
export function verifyUnsupportedReservation(witness, refusal = unsupportedRefusal, label = 'UNSUPPORTED') {
    const reservations = witness.events.filter(event => event.command === 'native_generation_reserve_ollama')
    const outcome = reservations[0]?.state !== 'resolved' ? `a ${reservations[0]?.state ?? 'missing'} reservation`
        : reservations[0].result?.ticket ? 'a reserved ticket' : `refusal ${reservations[0].result?.unsupported}`
    assert.ok(reservations.length === 1 && reservations[0].state === 'resolved'
        && reservations[0].result?.unsupported === refusal && reservations[0].result?.ticket == null,
        `Stale ${label} trigger: expected refusal ${refusal}, observed ${outcome}; seed a refusal the route still has`)
}

export async function verifyJsRestart(driver, manifest, sendSnapshot, rows, output,
    { historyLimit = true, requestOllama = true, showOutput = current => current.shown(output.chatId, output.data, { exactBody: true }) } = {}) {
    verifyJsControl(sendSnapshot, manifest, { historyLimit, requestOllama })
    await driver.begin()
    await driver.startApp()
    assert.deepEqual(await driver.messages(), rows, 'JS history rows survive actual app restart')
    await showOutput(driver)
    const snapshot = await driver.profile(true)
    assert.equal(snapshot.counts['send.entry']['allowed-webview'], 0, 'JS restart never enters Send')
    for (const counts of Object.values(snapshot.counts)) {
        assert.ok(Object.values(counts).every(value => Number.isSafeInteger(value) && value >= 0), 'Valid JS restart counts')
        assert.equal(counts['must-be-native'], 0, 'JS restart performs no generation processing')
        assert.equal(counts['web-only'], 0, 'JS restart performs no web-only processing')
    }
    // Preserve the restart identity and validate the actual Send and restart observations together.
    const combined = structuredClone(snapshot)
    for (const [id, counts] of Object.entries(sendSnapshot.counts)) {
        for (const [engine, value] of Object.entries(counts)) combined.counts[id][engine] += value
    }
    verifyJsControl(combined, manifest, { historyLimit, requestOllama })
    const witness = await driver.witness()
    assert.ok(witness.events.length > 0, 'JS restart observes an empty native active scan')
    assert.ok(witness.events.every(event => event.command === 'native_generation_active'
        && event.state === 'resolved' && Array.isArray(event.result) && event.result.length === 0),
        'JS restart permits only empty native active scans')
    return { snapshot, witness, rowsVerified: true }
}

const wireCases = ['CANA-BODY', 'PERR-JSON', 'PERR-NUMBER']

export async function cancelHeldBody(driver, fixture, ticket) {
    await fixture.waitForBodyStart(1)
    const bodyStart = { bodyStartedCount: fixture.bodyStartedCount, heldCount: fixture.heldCount }
    assert.deepEqual(bodyStart, { bodyStartedCount: 1, heldCount: 1 }, 'A nonempty partial body is held before Stop')
    await driver.stop()
    const status = await driver.settled(ticket)
    assert.equal(status.phase, 'cancelled', 'Body cancellation settles before release')
    assert.equal(status.cancelDecision, 'user')
    assert.equal(status.dispatch, 'issued')
    assert.equal(status.checkpoint, '0')
    assert.equal(status.output, 'none')
    await until(() => fixture.abortedCount, count => count === 1, 'cancelled body connection closed')
    fixture.release()
    return { bodyStart, status, abortedCount: fixture.abortedCount }
}

export function verifyWireFailure(name, status) {
    const expected = name === 'PERR-JSON' ? ['decode', 'syntax', 'buffered-json'] : ['type', 'indexOf', 'transform']
    assert.ok(['PERR-JSON', 'PERR-NUMBER'].includes(name))
    const failure = status.failure
    assert.deepEqual([failure?.category, failure?.field, failure?.stage], expected, 'Native response failure category, field and stage')
    assert.equal(typeof failure.sdkMessage, 'string')
    assert.ok(failure.sdkMessage.trim().length > 0, 'Native response failure has a visible error')
    return failure.sdkMessage
}

export function verifyWireProof(name, status, proof, issuedProof) {
    assert.ok(wireCases.includes(name))
    assert.equal(status.phase, name === 'CANA-BODY' ? 'cancelled' : 'failed')
    assert.equal(status.dispatch, 'issued')
    assert.equal(status.checkpoint, '0')
    assert.equal(status.output, 'none')
    if (name === 'CANA-BODY') assert.equal(status.cancelDecision, 'user')
    assert.equal(proof.at, status.phase)
    assert.deepEqual(proof.ticket, status.ticket)
    assert.equal(proof.receipts.output, null)
    assert.equal(proof.outputMessageId, null)
    assert.equal(proof.failedWithOutput, false)
    assert.deepEqual(proof.receipts.effects, issuedProof.receipts.effects, 'Pre-dispatch effects survive the wire failure or cancellation')
}

async function runLoreScenario({ name, driver, fixture, manifest, restart }) {
    const lore = driver.lore
    assert.ok(lore, 'Lore startup qualified the real TS oracle')
    fixture.setReply({ content: lore.responseContent })
    if (name !== 'LORE-MODULE') fixture.hold()
    const beforeRows = name === 'LORE-MODULE' || name === 'MODULE' ? await driver.messages() : null
    await driver.begin()
    await driver.send(false, lore.input)
    const oracleIdentity = { fixtureSha256: lore.fixtureSha256, oracleSha256: lore.oracleSha256, caseId: lore.caseId }
    if (name === 'LORE-MODULE') {
        const refused = await until(() => driver.witness(), value => value.events.some(event =>
            event.command === 'native_generation_reserve_ollama' && event.state !== 'pending'), 'selected module reservation outcome')
        verifyUnsupportedReservation(refused, 'modules', name)
        await fixture.waitForRequests(1)
        await driver.idle()
        const witness = await driver.witness()
        verifyUnsupportedReservation(witness, 'modules', name)
        verifyNativeEvents(witness, { execute: false })
        assert.ok(!witness.events.some(event => ['native_generation_capture_witness', 'native_generation_proof'].includes(event.command)),
            'A selected module has no native preparation witness or proof')
        const snapshot = await driver.profile(true)
        verifyJsControl(snapshot, manifest)
        verifyLoreRequest(fixture.requests, lore, lore.module.lorebook[0].content)
        const stored = await driver.conversation()
        verifyLoreState(stored, lore, 'terminal')
        const output = verifyLoreModuleRows(stored.message, beforeRows, lore)
        await driver.shown(output.chatId, output.data)
        return { name, passed: true, oracleIdentity, witness, snapshot, requests: fixture.requestCount,
            storedScriptstate: stored.scriptstate, beforeRows, rows: stored.message, output }
    }
    const ticket = await driver.ticket()
    await fixture.waitForRequests(1)
    await until(() => driver.status(ticket), value => value.dispatch === 'issued', 'Lore Issued')
    const issuedProof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
    verifyIssued(issuedProof)
    await until(() => driver.witness(), hasStatusAfterIssuedProof, 'Lore product Issued adoption')
    const issuedConversation = await driver.conversation()
    verifyLoreState(issuedConversation, lore, 'issued')
    verifyLoreRequest(fixture.requests, lore)
    assertNoJsProcessing(await driver.profile(), manifest)
    fixture.release()
    const status = await driver.settled(ticket)
    assert.equal(status.phase, 'completed')
    assert.equal(status.output, 'committed')
    await driver.idle()
    assert.deepEqual(await driver.errorDialogs(), [], 'Lore native Send shows no error dialog')
    const witness = await driver.witness()
    verifyNativeEvents(witness)
    verifyTerminalWitness(witness, ticket, 'completed')
    const snapshot = await driver.profile(true)
    assertNoJsProcessing(snapshot, manifest)
    const proof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
    verifyLoreReceipts(proof, issuedProof)
    assert.ok(proof.receipts.output)
    assert.equal(proof.outputMessageId, status.messageId)
    assert.equal(proof.failedWithOutput, false)
    const terminal = await driver.conversation()
    verifyLoreState(terminal, lore, 'terminal')
    if (name === 'MODULE') verifyLoreModuleRows(terminal.message, beforeRows, lore, 'Native module Send')
    assert.deepEqual(terminal.message.slice(0, -1), issuedConversation.message, 'Lore output preserves all submitted rows')
    assert.equal(terminal.message.filter(value => value.data === lore.input).length, 1, 'One lore composer submission')
    assert.equal(terminal.message.at(-1).chatId, status.messageId)
    assert.equal(terminal.message.at(-1).data, lore.expected.output.text)
    await driver.shown(status.messageId, lore.expected.output.text)
    let restartedConversation
    const restartEvidence = await verifyRestart(await restart(driver), manifest, snapshot, async current => {
        restartedConversation = await current.conversation()
        assert.deepEqual(restartedConversation.message, terminal.message, 'Lore ordered rows survive actual restart')
        verifyLoreState(restartedConversation, lore, 'restart')
        await current.shown(status.messageId, lore.expected.output.text)
    })
    assert.equal(fixture.requestCount, 1, 'Lore restart never redispatches')
    return { name, passed: true, oracleIdentity, ticket, status, issuedProof, proof, witness, snapshot,
        requests: fixture.requestCount, restartEvidence, restartVerified: true,
        storedMaps: { issued: issuedConversation.scriptstate, terminal: terminal.scriptstate, restart: restartedConversation.scriptstate },
        request: fixture.requests[0].json,
        moduleRows: name === 'MODULE' ? { beforeSend: beforeRows, issued: issuedConversation.message,
            terminal: terminal.message, restart: restartedConversation.message } : null }
}

// Waits for stored data to reach an expected shape, then returns the last read so a strict assertion reports any difference.
async function settledRead(read, accepts, label) {
    try { return await until(read, accepts, label) }
    catch (error) {
        if (error?.message !== `ollama-ui:timeout:${label}`) throw error
        return read()
    }
}

const reservationOutcome = (driver, label) => until(() => driver.witness(), value => value.events.some(event =>
    event.command === 'native_generation_reserve_ollama' && event.state !== 'pending'), label)

function verifyRefusedWitness(witness, refusal, name) {
    verifyUnsupportedReservation(witness, refusal, name)
    verifyNativeEvents(witness, { execute: false })
    assert.ok(!witness.events.some(event => ['native_generation_capture_witness', 'native_generation_proof'].includes(event.command)),
        'A refused reservation has no native preparation witness or proof')
}

async function runTriggerScenario({ name, driver, fixture, manifest, restart }) {
    const trigger = driver.trigger
    assert.ok(trigger?.scenario === name, 'Trigger startup qualified the real TS oracle')
    const oracleIdentity = { fixtureSha256: trigger.fixtureSha256, oracleSha256: trigger.oracleSha256, caseId: trigger.caseId }
    const observation = trigger.expected.triggerObservation
    if (name === 'TRIGGER-STOP') {
        fixture.setReply({ content: reply })
        const before = await driver.conversation()
        const beforeRows = before.message
        const beforeMemory = triggerStopMemory(before)
        await driver.begin()
        await driver.send()
        const ticket = await driver.ticket()
        const status = await driver.settled(ticket)
        await driver.idle()
        const stored = await settledRead(() => driver.conversation(), value => value.message.length === beforeRows.length + 1
            && isDeepStrictEqual(value.scriptstate, observation.storedScriptstate), 'native stopping trigger stored state')
        const snapshot = await driver.profile(true)
        assertNoJsProcessing(snapshot, manifest)
        // The owner ends the Send before any dispatch; the fixture confirms no late request reached it.
        await delay(2_000)
        assert.equal(fixture.requestCount, 0, 'A stopping start trigger sends no provider request')
        assert.deepEqual(await driver.errorDialogs(), [], 'A stopping start trigger shows no error dialog')
        const witness = await driver.witness()
        verifyTriggerStopWitness(witness, ticket)
        const proof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
        verifyTriggerStopOutcome(status, proof, trigger.units)
        const terminal = await driver.conversation()
        verifyTriggerState(terminal, trigger, 'terminal')
        verifyTriggerStopRows(terminal.message, beforeRows)
        const terminalMemory = verifyTriggerStopMemory(terminal, before, 'settlement')
        const composer = terminal.message.at(-1)
        await driver.shown(composer.chatId, input)
        let restartedConversation
        const restartEvidence = await verifyRestart(await restart(driver), manifest, snapshot, async current => {
            restartedConversation = await current.conversation()
            assert.deepEqual(restartedConversation.message, terminal.message, 'Stopped Send rows survive actual restart')
            verifyTriggerState(restartedConversation, trigger, 'restart')
            verifyTriggerStopMemory(restartedConversation, before, 'restart')
            await current.shown(composer.chatId, input)
        })
        assert.equal(fixture.requestCount, 0, 'A stopped Send restart never dispatches')
        return { name, passed: true, oracleIdentity, ticket, status, proof, witness, snapshot, requests: fixture.requestCount,
            restartEvidence, restartVerified: true, beforeRows, rows: terminal.message, settledRows: stored.message.length,
            storedMaps: { terminal: terminal.scriptstate, restart: restartedConversation.scriptstate },
            storedNotes: { terminal: terminal.note, restart: restartedConversation.note },
            storedMemory: { before: beforeMemory, terminal: terminalMemory, restart: triggerStopMemory(restartedConversation) } }
    }
    fixture.setReply({ content: trigger.responseContent })
    if (name === 'TRIGGER-DECLINE') {
        await driver.begin()
        await driver.send(false, trigger.input)
        verifyUnsupportedReservation(await reservationOutcome(driver, 'trigger refusal reservation outcome'), trigger.decline, name)
        await fixture.waitForRequests(1)
        await driver.idle()
        const witness = await driver.witness()
        verifyRefusedWitness(witness, trigger.decline, name)
        const snapshot = await driver.profile(true)
        verifyJsControl(snapshot, manifest)
        verifyJsStartTrigger(snapshot)
        verifyLoreRequest(fixture.requests, trigger, null, 'Trigger fallback')
        const stored = await settledRead(() => driver.conversation(), value => value.message.at(-1)?.data === trigger.expected.output.text
            && isDeepStrictEqual(value.scriptstate, observation.storedScriptstate), 'JS trigger fallback stored state')
        verifyTriggerState(stored, trigger, 'terminal')
        const output = verifyTriggerRows(stored.message, trigger, 'Trigger fallback')
        await driver.shown(output.chatId, output.data)
        assert.equal(fixture.requestCount, 1, 'The JS route sends once')
        return { name, passed: true, oracleIdentity, witness, snapshot, requests: fixture.requestCount,
            storedScriptstate: stored.scriptstate, storedNote: stored.note, rows: stored.message, output, request: fixture.requests[0].json }
    }
    const beforeReservation = trigger.lua || trigger.unchanged ? await driver.conversation() : null
    fixture.hold()
    await driver.begin()
    if (trigger.lua) await driver.arm('before-execute')
    await driver.send(false, trigger.input)
    const ticket = await driver.ticket()
    if (trigger.lua) {
        await driver.barrier('before-execute')
        const reserved = await driver.status(ticket)
        assert.deepEqual([reserved.phase, reserved.dispatch, reserved.output], ['reserved', 'none', 'none'])
        assert.equal(fixture.requestCount, 0, 'A reserved Lua Send never dispatches before execute')
        const stored = await driver.conversation()
        assert.deepEqual(stored.message.slice(0, -1), beforeReservation.message, 'Reservation preserves the earlier rows')
        assert.deepEqual([stored.message.at(-1).role, stored.message.at(-1).data], ['user', trigger.input])
        assert.deepEqual(stored.scriptstate, beforeReservation.scriptstate, 'Reservation does not apply any Lua variable writes')
        assert.equal(stored.note, beforeReservation.note, 'Reservation does not replace the author note')
        await driver.resume()
    }
    await fixture.waitForRequests(1)
    await until(() => driver.status(ticket), value => value.dispatch === 'issued', 'Trigger Issued')
    const issuedProof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
    verifyIssued(issuedProof)
    await until(() => driver.witness(), hasStatusAfterIssuedProof, 'Trigger product Issued adoption')
    const issuedConversation = await driver.conversation()
    verifyTriggerState(issuedConversation, trigger, 'issued')
    if (trigger.unchanged) {
        assert.deepEqual(issuedConversation.scriptstate, beforeReservation.scriptstate,
            'Deselected module preserves the stored variables through preparation')
    }
    verifyLoreRequest(fixture.requests, trigger, null, 'Trigger', { compareMembers: trigger.lua })
    assertNoJsProcessing(await driver.profile(), manifest)
    fixture.release()
    const status = await driver.settled(ticket)
    assert.equal(status.phase, 'completed')
    assert.equal(status.output, 'committed')
    await driver.idle()
    assert.deepEqual(await driver.errorDialogs(), [], 'Trigger native Send shows no error dialog')
    const witness = await driver.witness()
    verifyNativeEvents(witness)
    verifyTerminalWitness(witness, ticket, 'completed')
    const snapshot = await driver.profile(true)
    assertNoJsProcessing(snapshot, manifest)
    const proof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
    if (trigger.unchanged) {
        assert.deepEqual(proof.receipts.effects, issuedProof.receipts.effects, 'Preparation receipt identities survive completion')
    } else verifyTriggerReceipts(proof, issuedProof, trigger.units)
    assert.ok(proof.receipts.output)
    assert.equal(proof.outputMessageId, status.messageId)
    assert.equal(proof.failedWithOutput, false)
    const terminal = await driver.conversation()
    verifyTriggerState(terminal, trigger, 'terminal')
    const output = verifyTriggerRows(terminal.message, trigger)
    assert.deepEqual(terminal.message.slice(0, -1), issuedConversation.message, 'Trigger output preserves all submitted rows')
    assert.equal(output.chatId, status.messageId)
    await driver.shown(status.messageId, trigger.expected.output.text, { exactBody: trigger.lua })
    let restartedConversation
    const restartEvidence = await verifyRestart(await restart(driver), manifest, snapshot, async current => {
        restartedConversation = await current.conversation()
        assert.deepEqual(restartedConversation.message, terminal.message, 'Trigger ordered rows survive actual restart')
        verifyTriggerState(restartedConversation, trigger, 'restart')
        await current.shown(status.messageId, trigger.expected.output.text, { exactBody: trigger.lua })
    })
    assert.equal(fixture.requestCount, 1, 'Trigger restart never redispatches')
    return { name, passed: true, oracleIdentity, ticket, status, issuedProof, proof, witness, snapshot,
        requests: fixture.requestCount, restartEvidence, restartVerified: true,
        storedMaps: { issued: issuedConversation.scriptstate, terminal: terminal.scriptstate, restart: restartedConversation.scriptstate },
        storedNotes: { issued: issuedConversation.note, terminal: terminal.note, restart: restartedConversation.note },
        request: fixture.requests[0].json }
}

async function waitForSyntheticPlugin(driver, expected = {}, provider = false) {
    const registrations = { settled: true, button: true, setting: true, editProcess: 0, editOutput: 0, editDisplay: 0,
        replacerBeforeRequest: 0, replacerAfterRequest: 0, chatOutput: 0, bodyIntercepters: 0, editInput: 0, ...expected }
    const plugin = await until(() => driver.evaluate('globalThis.__risunestOllamaPluginWitness?.()'),
        value => value?.settled && value.button && value.setting
            && (!provider || (value.provider?.registered && value.provider.name === providerName))
            && Object.entries(expected).every(([key, count]) => value[key] === count), 'synthetic plugin registrations')
    if (provider) registrations.provider = plugin.provider
    assert.deepEqual(plugin, registrations, 'Only the synthetic plugin hooks are active')
    return plugin
}

async function runPluginScenario({ name, driver, fixture, manifest, pluginOracle }) {
    const editOutput = name === 'PLUGIN-EDITOUTPUT'
    // A buffered reply runs its `editoutput` handlers through the native plugin host.
    const native = name === 'PLUGIN-NATIVE' || editOutput
    const plugin = await waitForSyntheticPlugin(driver, { editOutput: Number(editOutput) })
    const before = await driver.messages()
    const outputText = editOutput ? reply + pluginSuffix : reply
    fixture.setReply({ content: reply })
    if (native) fixture.hold()
    await driver.begin()
    await driver.send()
    await fixture.waitForRequests(1)
    if (native) {
        await until(() => driver.witness(), hasStatusAfterIssuedProof, 'plugin run Issued adoption')
        await fixture.release()
    }
    await driver.idle()
    const stored = await until(() => driver.messages(), rows => rows.at(-1)?.data === outputText, 'plugin run persisted output')
    const output = stored.at(-1)
    const composer = stored.at(-2)
    assert.deepEqual(stored.slice(0, -2), before, 'Stored history is preserved')
    assert.equal(composer.role, 'user')
    assert.equal(composer.data, input)
    assert.equal(output.role, 'char')
    assert.ok(composer.chatId && output.chatId && composer.chatId !== output.chatId, 'New rows have distinct IDs')
    assert.equal(output.generationInfo.generationId, output.chatId)
    await driver.shown(output.chatId, outputText)
    const witness = await driver.witness()
    const snapshot = await driver.profile(true)
    assert.deepEqual(witness.generationEnds, [{
        characterId, conversationId, reroll: false, status: 'completed', messageIds: [output.chatId],
    }])
    assert.equal(fixture.requestCount, 1)
    if (native) {
        const ticket = await driver.ticket()
        verifyNativeEvents(witness)
        verifyTerminalWitness(witness, ticket, 'completed')
        assertNoJsProcessing(snapshot, manifest)
        if (editOutput) {
            assert.equal(witness.pluginCalls.count, 1, 'One call serves the entire editoutput chain')
            const [call] = witness.pluginCalls.delivered
            assert.deepEqual({ kind: call.kind, mode: call.mode }, { kind: 'script', mode: 'editoutput' })
        }
    } else {
        verifyJsControl(snapshot, manifest)
        assert.deepEqual(witness.events, [], 'Opt-out uses no native generation commands')
    }
    // Match generated IDs to their actual rows above, then compare the two independent sends with route timings normalized.
    const normalizedRows = structuredClone(stored)
    normalizedRows.at(-2).chatId = 'composer'
    normalizedRows.at(-2).time = typeof composer.time
    normalizedRows.at(-1).chatId = 'output'
    normalizedRows.at(-1).time = typeof output.time
    normalizedRows.at(-1).generationInfo.generationId = 'output'
    const timing = normalizedRows.at(-1).generationInfo.stageTiming
    normalizedRows.at(-1).generationInfo.stageTiming = Object.fromEntries(Object.entries(timing).map(([stage, value]) =>
        [stage, stage === 'stage2' ? value : typeof value]))
    const observation = { rows: normalizedRows, generationEnds: witness.generationEnds.map(event => ({ ...event, messageIds: ['output'] })) }
    if (native) {
        // The handler's suffix is the only difference from the TypeScript send without it.
        const expected = structuredClone(pluginOracle)
        expected.rows.at(-1).data = outputText
        assert.deepEqual(observation, expected, 'Real TypeScript and native plugin sends persist the same rows and event')
    }
    return { name, passed: true, witness, snapshot, plugin, observation, requests: fixture.requestCount }
}

function verifyReplacerDelivery(witness, kind = 'replacerBeforeRequest') {
    verifyNativeEvents(witness)
    assert.equal(witness.pluginCalls.count, 1, 'One call serves the entire native replacer chain')
    const [call] = witness.pluginCalls.delivered
    assert.match(call.id, /^[1-9][0-9]*$/)
    assert.deepEqual({ kind: call.kind, mode: call.mode }, { kind, mode: 'model' })
}

async function runPluginProvider({ name, driver, fixture, manifest }) {
    const plugin = await waitForSyntheticPlugin(driver, {}, true)
    const observation = () => driver.evaluate('globalThis.__risunestOllamaPluginRoundTrip()')
    const stream = name.includes('STREAM')
    const stop = name.endsWith('STOP')
    const failed = name === 'PLUG-PROV-FAIL'
    const entries = failed ? 2 : 1
    const before = await driver.messages()
    await driver.begin()
    await driver.send()
    const ticket = await driver.ticket()
    await until(observation, value => value?.entries >= entries, 'synthetic provider reached')
    if (stop) {
        if (stream) {
            const issued = await until(() => driver.status(ticket), value => value.streaming, 'plugin stream opened')
            assert.equal(issued.phase, 'running')
            await shownProviderStream(driver, `[data-native-live-reply="${issued.messageId}"] .chattext`, providerPartial, { live: true })
            await until(() => driver.witness(), value => receivedStreamPartial(value, ticket, providerPartial), 'visible plugin delta')
        } else {
            const running = await driver.status(ticket)
            assert.deepEqual([running.phase, running.streaming], ['running', false])
        }
        await driver.stop()
        await until(observation, value => value?.aborted && (!stream || value.cancelled), 'plugin receives Stop')
    }
    const status = await driver.settled(ticket)
    const committed = !failed && (!stop || stream)
    assert.deepEqual([status.phase, status.output, status.cancelDecision],
        [failed ? 'failed' : stop ? 'cancelled' : 'completed', committed ? 'committed' : 'none', stop ? 'user' : null])
    if (failed) {
        assert.equal(status.failure.sdkMessage, 'Synthetic failure 2')
        await driver.error('Synthetic failure 2', { exact: true })
    }
    await driver.idle()
    const rows = await driver.messages()
    assert.deepEqual(rows.slice(0, before.length), before)
    assert.equal(rows.length, before.length + (committed ? 2 : 1))
    assert.deepEqual([rows[before.length].role, rows[before.length].data], ['user', input])
    if (committed) {
        const text = stop ? providerPartial : reply
        const output = rows.at(-1)
        assert.deepEqual([output.role, output.data, output.chatId], ['char', text, status.messageId])
        await driver.shown(output.chatId, text, { exactBody: true })
    }
    const observed = await observation()
    assert.deepEqual(observed, { entries, mode: 'v3', maxTokens: fixtureData.preset.maxResponse, composer: input,
        ...(stop && { aborted: true }), ...(stop && stream && { cancelled: true }) })
    assert.equal(fixture.requestCount, 0, 'Plugin models issue no HTTP request')
    const snapshot = await driver.profile(true)
    const witness = await driver.witness()
    assertNoJsProcessing(snapshot, manifest)
    verifyNativeEvents(witness)
    verifyTerminalWitness(witness, ticket, status.phase)
    assert.equal(witness.pluginCalls.count, entries)
    assert.deepEqual(witness.pluginCalls.delivered.map(call => call.kind), Array(entries).fill('provider'))
    return { name, passed: true, plugin, status, observation: observed, requests: fixture.requestCount, snapshot, witness }
}

async function runPluginAfterRequest({ name, driver, fixture, manifest }) {
    const plugin = await waitForSyntheticPlugin(driver, { replacerAfterRequest: 2, chatOutput: 1 })
    const observation = () => driver.evaluate('globalThis.__risunestOllamaPluginRoundTrip()')
    const expected = driver.pluginAfter
    const before = await driver.messages()
    const composer = fixtureData.messages.at(-1).data
    fixture.setReply({ content: expected.afterPrompt })
    fixture.hold()

    await driver.begin()
    await driver.send(false, composer)
    const ticket = await driver.ticket()
    await fixture.waitForRequests(1)
    await until(() => driver.witness(), hasStatusAfterIssuedProof, 'afterRequest waits for the issued provider response')
    assert.equal(await observation(), null)
    fixture.release()

    const status = await driver.settled(ticket)
    assert.equal(status.phase, 'completed')
    assert.equal(status.output, 'committed')
    await driver.idle()
    const stored = await driver.messages()
    assert.deepEqual(stored.slice(0, before.length), before)
    assert.equal(stored.length, before.length + 2)
    const result = stored.at(-1)
    assert.deepEqual({ role: result.role, data: result.data, id: result.chatId },
        { role: 'char', data: expected.reply, id: status.messageId })
    await driver.shown(result.chatId, expected.reply, { exactBody: true })
    const observed = await until(observation, value => value?.listenerCalls >= 1, 'the output listener reads the processed reply')
    assert.deepEqual(observed, { afterSeen: expected.afterSeen, listenerCalls: 1,
        output: { characterId, conversationId, messageIndex: stored.length - 1, messageId: result.chatId, text: expected.reply } })
    assert.equal(fixture.requestCount, 1)
    assert.equal(fixture.requests[0].json.stream, false)

    const snapshot = await driver.profile(true)
    const witness = await driver.witness()
    assertNoJsProcessing(snapshot, manifest)
    verifyReplacerDelivery(witness, 'replacerAfterRequest')
    verifyTerminalWitness(witness, ticket, 'completed')
    return { name, passed: true, plugin, status, requests: fixture.requestCount, observation: observed,
        oracleSha256: driver.pluginAfterOracleSha256, snapshot, witness }
}

async function runPluginRoundTrip({ name, driver, fixture, manifest, crash, heap }) {
    const plugin = await waitForSyntheticPlugin(driver, { replacerBeforeRequest: 2, chatOutput: 1 })
    const observation = current => current.evaluate('globalThis.__risunestOllamaPluginRoundTrip()')
    assert.equal(await observation(driver), null, 'Fresh plugin storage')
    const before = await driver.messages()
    const success = name === 'PLUG-REPL'
    fixture.setReply({ content: reply })
    if (success) fixture.hold()

    await driver.begin()
    await heap?.start()
    await driver.send()
    const ticket = await driver.ticket()
    const started = await until(() => observation(driver), value => value?.entries >= 1, 'real plugin callback entered')
    assert.equal(started.entries, 1)
    assert.equal(started.listenerCalls, undefined, 'The listener waits for adopted output')

    let beforeLoss = null
    let beforeLossWitness = null
    if (success) {
        await fixture.waitForRequests(1)
        await until(() => driver.witness(), hasStatusAfterIssuedProof, 'native Issued proof adopted before returning to the fixture')
        const [request] = fixture.requests
        assert.equal(request.method, 'POST')
        assert.equal(request.url, '/api/chat')
        assert.deepEqual(request.json.messages.filter(message => message.role === 'user' && message.content.includes(input)),
            [{ role: 'user', content: input + ' [first] [second]' }], 'Provider receives both replacements in registration order')
        assert.deepEqual(await observation(driver), { entries: 1, database: { characterId, conversationId, composer: input } },
            'The replacer reads the actual stored composer row through the public DB API')
        fixture.release()
    } else {
        assert.equal(fixture.requestCount, 0, 'The provider is untouched while the hook fails or waits')
        if (name !== 'PLUG-REPL-THROW') {
            const { phase, dispatch } = await driver.status(ticket)
            assert.deepEqual({ phase, dispatch }, { phase: 'running', dispatch: 'issued' }, 'The delivered hook is still pending')
        }
        if (name === 'PLUG-REPL-STOP') await driver.stop()
        if (name === 'PLUG-REPL-RELOAD') {
            beforeLoss = await driver.profile(true)
            assertNoJsProcessing(beforeLoss, manifest)
            beforeLossWitness = await driver.witness()
            verifyReplacerDelivery(beforeLossWitness)
            driver = await crash(driver)
            await driver.begin()
            await driver.startApp()
            await waitForSyntheticPlugin(driver, { replacerBeforeRequest: 2, chatOutput: 1 })
        }
    }

    const status = await driver.settled(ticket)
    const stopped = name === 'PLUG-REPL-STOP'
    const phase = success ? 'completed' : stopped ? 'cancelled' : 'failed'
    assert.equal(status.phase, phase)
    assert.equal(status.output, success ? 'committed' : 'none')
    if (stopped) assert.equal(status.cancelDecision, 'user')
    if (phase === 'failed') {
        const thrown = name === 'PLUG-REPL-THROW'
        const text = thrown ? replacerFailure : replacerLost
        const { category, stage, field, sdkMessage } = status.failure
        assert.deepEqual({ category, stage, field, sdkMessage },
            { category: 'plugin', stage: 'replacer-before', field: thrown ? 'thrown' : 'lost', sdkMessage: text })
        await driver.error(text, { exact: true })
    }

    await driver.idle()
    const stored = await driver.messages()
    assert.equal(stored.length, before.length + (success ? 2 : 1))
    assert.deepEqual(stored.slice(0, before.length), before, 'Synthetic history is preserved')
    assert.deepEqual({ role: stored[before.length].role, data: stored[before.length].data }, { role: 'user', data: input })
    const expectedObservation = { entries: 1 }
    if (success) {
        const result = stored.at(-1)
        assert.deepEqual({ role: result.role, data: result.data, id: result.chatId },
            { role: 'char', data: reply, id: status.messageId })
        await driver.shown(result.chatId, reply, { exactBody: true })
        await heap?.stop()
        await until(() => observation(driver), value => value?.listenerCalls >= 1, 'public output listener received adopted reply')
        Object.assign(expectedObservation, { database: { characterId, conversationId, composer: input }, listenerCalls: 1,
            output: { characterId, conversationId, messageIndex: stored.length - 1, messageId: result.chatId, text: reply } })
    }
    const after = await observation(driver)
    assert.deepEqual(after, expectedObservation, 'Plugin callbacks observe only this Send and its adopted reply')
    assert.equal(fixture.requestCount, Number(success), 'The native route never replays the provider request')

    const snapshot = await driver.profile(true)
    const witness = await driver.witness()
    if (beforeLossWitness) {
        verifyRestartProfile(snapshot, manifest, beforeLoss)
        assert.ok(!witness.events.some(event =>
            ['native_generation_reserve_ollama', 'native_generation_execute'].includes(event.command)),
        'Restored document never reserves or executes generation again')
        assert.equal(witness.pluginCalls.count, 0, 'Restored document never receives the delivered call again')
        assert.ok(witness.events.some(event => event.command === 'native_generation_active'
            && event.result?.some(active => sameTicket(active.ticket, ticket))), 'Restored document follows the same ticket')
    } else {
        assertNoJsProcessing(snapshot, manifest)
        verifyReplacerDelivery(witness)
    }
    verifyTerminalWitness(witness, ticket, phase)
    return { name, passed: true, plugin, status, requests: fixture.requestCount, observation: after,
        beforeLoss, beforeLossWitness, snapshot, witness }
}

export function captureOpenAiWire(request, { input, model, key, origin, streaming }) {
    assert.ok(key.length > 0)
    assert.ok(!request.path.includes(key) && !request.text.includes(key)
        && request.rawHeaders.every(([name, value]) =>
            !name.includes(key) && (name.toLowerCase() === 'authorization' || !value.includes(key))),
    'OpenAI bearer stays in the Authorization header')
    assert.deepEqual({ origin: request.origin, method: request.method, path: request.path },
        { origin: 'primary', method: 'POST', path: CHAT_COMPLETIONS_PATH }, 'Owned OpenAI chat completions request')
    const observed = { model: request.json.model, stream: request.json.stream }
    const expected = { model, stream: streaming }
    if (input !== undefined) {
        observed.composer = request.json.messages.at(-1)
        expected.composer = { role: 'user', content: input }
    }
    assert.deepEqual(observed, expected, 'OpenAI request carries the selected model, mode and composer')
    assert.deepEqual(request.json.nested, { option: { sample: true } }, 'OpenAI JSON parameter reaches the provider')
    const headerCount = name => request.rawHeaders.filter(([header]) => header.toLowerCase() === name).length
    assert.equal(headerCount('host'), 1, 'OpenAI sends one Host header')
    assert.equal(request.headers.host, new URL(origin).host, 'OpenAI sets the owned fixture authority')
    assert.equal(headerCount('authorization'), 1, 'OpenAI sends one Authorization header')
    assert.ok(request.headers.authorization === 'Bearer ' + key, 'OpenAI sends the configured synthetic bearer')
    assert.equal(request.headers['content-type'], 'application/json')
    assert.equal(request.headers['x-proxy-risu'], 'RisuAI')
    assert.equal(request.headers[openAiHeader], openAiHeaderValue)
    const { host, authorization, ...headers } = request.headers
    return { method: request.method, path: request.path, headers, body: request.text }
}

async function runOpenAiScenario({ name, driver, fixture, manifest, restart, openAiOracle }) {
    const settings = driver.openAi
    const native = !isOpenAiJs(name)
    const failure = name === 'OPENAI-HTTP'
    const cancel = name === 'OPENAI-CANCEL'
    const before = await driver.messages()
    const expectedReply = settings.expected.stored.output?.text
    fixture.setReply(settings.entry.defaultReply ?? { kind: 'error', status: 418, message: 'Unexpected OpenAI request.' })
    fixture.script(settings.entry.replies)
    if (cancel) fixture.holdBody(32)
    else if (native && !failure) fixture.hold()

    await driver.begin()
    await driver.send(false, settings.input)
    let status = null
    let bodyCancellation = null
    const ticket = native ? await driver.ticket() : null
    if (ticket && !failure) {
        await fixture.waitForRequests(1)
        await until(() => driver.witness(), hasStatusAfterIssuedProof, 'OpenAI Issued proof adopted')
        if (cancel) bodyCancellation = await cancelHeldBody(driver, fixture, ticket)
        else fixture.release()
    }
    if (ticket) {
        status = await driver.settled(ticket)
        assert.equal(status.phase, failure ? 'failed' : cancel ? 'cancelled' : 'completed')
        assert.equal(status.output, failure || cancel ? 'none' : 'committed')
        if (failure) {
            const [expected] = settings.expected.alerts
            const { category, httpStatus, prefix, sdkMessage } = status.failure
            assert.deepEqual({ category, httpStatus, prefix, sdkMessage }, {
                category: 'http', httpStatus: settings.entry.replies.at(-1).status, prefix: expected.prefix, sdkMessage: expected.rest,
            })
            await driver.error(expected.prefixText + expected.rest, { exact: true })
        }
    }

    await driver.idle()
    if (cancel) assert.deepEqual(await driver.errorDialogs(), [], 'OpenAI Stop ends without an error dialog')
    assert.equal(fixture.requestCount, settings.expected.requests.count)
    assert.equal(fixture.scriptLength, 0, 'Every scripted attempt is consumed')
    const requests = fixture.requests.map(request => captureOpenAiWire(request, { ...settings, streaming: false }))
    assert.ok(requests.every(request => isDeepStrictEqual(request, requests[0])), 'Retries send the same body and transport headers')
    const witness = await driver.witness()
    const snapshot = await driver.profile(true)
    if (ticket) {
        verifyNativeEvents(witness)
        verifyTerminalWitness(witness, ticket, status.phase)
        assertNoJsProcessing(snapshot, manifest)
    } else {
        verifyJsControl(snapshot, manifest, { requestOllama: false })
        assert.deepEqual(witness.events, [], 'OpenAI opt-out uses no native generation commands')
    }

    const hasOutput = !failure && !cancel
    const rows = await until(() => driver.messages(), value => value.length === before.length + (hasOutput ? 2 : 1),
        'OpenAI composer and reply persisted')
    assert.deepEqual(rows.slice(0, before.length), before, 'OpenAI Send keeps existing history')
    assert.deepEqual({ role: rows[before.length].role, data: rows[before.length].data }, { role: 'user', data: settings.input })
    const observation = { wire: requests[0], output: null }
    let restartEvidence = null
    if (hasOutput) {
        const output = rows.at(-1)
        assert.deepEqual({ role: output.role, text: output.data }, { role: 'char', text: expectedReply })
        await driver.shown(output.chatId, expectedReply, { exactBody: true })
        observation.output = { role: output.role, text: output.data, model: output.generationInfo.model }
        if (isClaudeCounterScenario(name)) {
            const count = output.generationInfo.inputTokens
            assert.ok(Number.isSafeInteger(count) && count > 0, 'Send stores a Claude input token count')
            observation.output.inputTokens = count
        }
        if (native) {
            assert.equal(output.chatId, status.messageId)
            assert.deepEqual(observation, openAiOracle, 'Native and real TypeScript Send agree on wire bytes, transport headers and reply')
            const restarted = await restart(driver)
            restartEvidence = await verifyRestart(restarted, manifest, snapshot, async current => {
                assert.deepEqual(await current.messages(), rows, 'OpenAI Send rows survive process restart')
                await current.shown(output.chatId, expectedReply, { exactBody: true })
            })
            assert.equal(fixture.requestCount, 1, 'OpenAI restart never redispatches')
        }
    }
    return { name, passed: true, requests: fixture.requestCount, status, observation, witness, snapshot,
        bodyCancellation, restartEvidence, restartVerified: restartEvidence !== null }
}

function runOpenAiStreamScenario({ name, driver, fixture, manifest, restart, openAiOracle, checkpoint }) {
    const settings = driver.openAi
    const partial = 'Synthetic reply'
    const expectedReply = 'Synthetic reply café.'
    const delta = content => 'data: ' + q({ choices: [{ index: 0, delta: { content } }] }) + '\n\n'
    const firstFrames = delta(partial)
    const remainder = delta(expectedReply.slice(partial.length)) + 'data: [DONE]\n\n'
    return runHeldProviderStream({ name, driver, fixture, manifest, restart, checkpoint, settings,
        native: !isOpenAiJs(name), stop: name === 'OPENAI-STREAM-STOP', oracle: openAiOracle,
        captureWire: captureOpenAiWire, firstFrames, remainder, partial, expectedReply, contentType: 'text/event-stream' })
}

function runAnthropicStreamScenario({ name, driver, fixture, manifest, restart, anthropicOracle, checkpoint }) {
    const settings = driver.anthropic
    const firstText = 'Synthetic reply'
    const remainderText = ' café.'
    const thought = 'Synthetic split thought.'
    const frame = (type, fields) => 'event: ' + type + '\ndata: ' + q({ type, ...fields }) + '\n\n'
    const delta = (index, fields) => frame('content_block_delta', { index, delta: fields })
    const firstFrames = frame('content_block_start', { index: 0, content_block: { type: 'thinking', thinking: '' } })
        + delta(0, { type: 'thinking_delta', thinking: 'Synthetic split ' })
        + delta(0, { type: 'thinking_delta', thinking: 'thought.' })
        + frame('content_block_stop', { index: 0 })
        + frame('content_block_start', { index: 1, content_block: { type: 'text', text: '' } })
        + delta(1, { type: 'text_delta', text: firstText })
    const remainder = delta(1, { type: 'text_delta', text: remainderText })
        + frame('content_block_stop', { index: 1 }) + frame('message_stop', {})
    const partial = '<Thoughts>\n' + thought + '</Thoughts>\n\n' + firstText
    return runHeldProviderStream({ name, driver, fixture, manifest, restart, checkpoint, settings,
        native: name !== 'ANTHROPIC-STREAM-JS', stop: name === 'ANTHROPIC-STREAM-STOP', oracle: anthropicOracle,
        captureWire: captureAnthropicWire, firstFrames, remainder, partial, expectedReply: partial + remainderText,
        // Messages accepts a successful byte stream by status even when a proxy labels it as text.
        contentType: 'text/plain' })
}

async function shownProviderStream(driver, selector, expected, { live = false } = {}) {
    const thoughts = /^<Thoughts>\n([\s\S]*?)<\/Thoughts>\s*([\s\S]*)$/.exec(expected)
    await until(() => driver.evaluate(`[...document.querySelectorAll(${q(selector)})].some(element => {
        if (!element.getClientRects().length) return false
        if (!${q(thoughts !== null)}) return element.innerText.trim() === ${q(expected)}
        const copy = element.cloneNode(true)
        const live = ${q(live)}
        const thoughtSelector = live ? '[data-streaming-thought-preview]' : 'details[data-risu-thought]'
        const blocks = [...copy.querySelectorAll(thoughtSelector)]
        if (blocks.length !== 1) return false
        const [thought] = blocks
        if (live && !element.querySelector(thoughtSelector)?.getClientRects().length) return false
        if (!live) thought.querySelector('summary')?.remove()
        const thinking = (live ? thought.querySelector('.x-risu-streaming-thought-text') : thought)?.textContent.trim()
        thought.remove()
        return thinking === ${q(thoughts?.[1].trim())} && copy.textContent.trim() === ${q(thoughts?.[2])}
    })`), Boolean, 'visible provider stream reply')
}

function receivedStreamPartial(witness, ticket, expected) {
    const texts = new Map([[null, '']])
    for (const event of streamReads(witness, ticket)) {
        if (event.state !== 'resolved' || event.result.closed) continue
        const previous = texts.get(event.streamRequest.have)
        if (previous === undefined) continue
        const { keep, append, sequence } = event.result
        const text = previous.slice(0, keep) + append
        texts.set(sequence, text)
        if (text === expected && /^[1-9][0-9]*$/.test(sequence)) return true
    }
    return false
}

async function runHeldProviderStream({ name, driver, fixture, manifest, restart, checkpoint, settings,
    native, stop, oracle, captureWire, firstFrames, remainder, partial, expectedReply, contentType }) {
    fixture.setReply({ kind: 'text', status: 200, contentType, body: firstFrames + remainder })
    fixture.holdBody(Buffer.byteLength(firstFrames))

    const before = await driver.messages()
    await driver.begin()
    await driver.send(false, settings.input)
    const ticket = native ? await driver.ticket() : null
    await fixture.waitForRequests(1)
    await fixture.waitForBodyStart()
    assert.equal(fixture.requestCount, 1)
    const wire = captureWire(fixture.requests[0], { ...settings, streaming: true })
    if (native) {
        assert.deepEqual(wire, oracle?.wire, 'Native stream matches the real TypeScript request')
        const issued = await until(() => driver.status(ticket), value => value.dispatch === 'issued', 'provider stream Issued')
        assert.deepEqual([issued.phase, issued.streaming, issued.output], ['running', true, 'none'])
        verifyIssued(await driver.invoke('native_generation_proof', { ticket, normalization: null }))
        await shownProviderStream(driver, `[data-native-live-reply="${issued.messageId}"] .chattext`, partial, { live: true })
        await until(() => driver.witness(), value => receivedStreamPartial(value, ticket, partial),
            'product receives the full held partial through its native cursor')
        assert.equal(partial, oracle?.partial, 'The first native preview matches the real TypeScript preview')
        if (stop) await until(() => checkpoint(ticket), value => value?.text === partial, 'durable provider stream checkpoint')
    } else await shownProviderStream(driver, '[data-chat-id] .chattext', partial, { live: true })

    assert.equal(fixture.heldCount, 1, 'The partial reply appears before the provider releases the rest')
    if (stop) {
        await driver.stop()
        await until(() => fixture.abortedCount, count => count === 1, 'Stop closes the held SSE body')
        assert.equal(fixture.heldCount, 0)
    } else fixture.release()

    const status = ticket ? await driver.settled(ticket) : null
    if (status) {
        assert.deepEqual([status.phase, status.cancelDecision, status.output],
            [stop ? 'cancelled' : 'completed', stop ? 'user' : null, 'committed'])
    }
    await driver.idle()
    assert.deepEqual(await driver.errorDialogs(), [], 'The stream settles without an error dialog')
    const stored = stop ? partial : expectedReply
    const rows = await until(() => driver.messages(), value => value.length === before.length + 2 &&
        value.at(-1)?.data === stored, 'streamed reply persisted')
    assert.deepEqual(rows.slice(0, before.length), before, 'Stream preserves earlier history')
    assert.deepEqual(rows.slice(-2).map(({ role, data }) => [role, data]), [['user', settings.input], ['char', stored]])
    const output = rows.at(-1)
    const showStored = current => shownProviderStream(current, row(output.chatId) + ' .chattext', stored)
    await showStored(driver)
    assert.equal(await driver.evaluate(`document.querySelectorAll(${q(liveReplyRow)}).length`), 0,
        'The settled reply retires the transient row')
    const witness = await driver.witness()
    const snapshot = await driver.profile(true)
    const observation = { wire, partial, output: { role: output.role, text: output.data, model: output.generationInfo.model } }
    let proof = null
    let restartEvidence
    if (native) {
        assert.equal(output.chatId, status.messageId)
        if (!stop) assert.deepEqual(observation.output, oracle.output, 'Native and TypeScript settle the same full reply')
        verifyNativeEvents(witness)
        verifyTerminalWitness(witness, ticket, status.phase)
        assertNoJsProcessing(snapshot, manifest)
        proof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
        assert.equal(proof.outputMessageId, output.chatId)
        assert.equal(proof.receipts.output.outputHash, sha256(stored))
        restartEvidence = await verifyRestart(await restart(driver), manifest, snapshot, async current => {
            assert.deepEqual(await current.messages(), rows, 'Exact streamed history survives process restart')
            await showStored(current)
        })
    } else {
        assert.deepEqual(witness.events, [], 'Streaming opt-out uses no native generation commands')
        restartEvidence = await verifyJsRestart(await restart(driver), manifest, snapshot, rows, output,
            { historyLimit: false, requestOllama: false, showOutput: showStored })
    }
    assert.equal(fixture.requestCount, 1, 'Streaming and reopen issue exactly one POST')
    return { name, passed: true, requests: fixture.requestCount, ticket, status, proof, observation, witness, snapshot,
        restartEvidence, restartVerified: true }
}

async function runDirectReservation({ name, driver, fixture, manifest }) {
    const reroll = name === directRerollReserve
    const before = reroll ? await driver.conversation() : await driver.messages()
    if (reroll) {
        assert.equal(before.rerollRecovery?.phase, 'generating')
        assert.deepEqual([...before.message, ...before.rerollRecovery.original], rerollFixture.messages)
    }
    await driver.begin()
    const result = await driver.evaluate(`(async () => {
        const { invoke } = globalThis.__risunestOllamaUi.witness
        const [expectedRevision, libraryIdentity, binding] = await Promise.all([
            invoke('pds_read_revision', {}),
            invoke('pds_read_library_identity', {}),
            invoke('pds_lww_binding_state', {}),
        ])
        await invoke('native_generation_host_init', { userAgent: navigator.userAgent })
        const reservation = await invoke('native_generation_reserve_ollama', { request: {
            characterId: ${q(characterId)}, conversationId: ${q(conversationId)}, expectedRevision,
            libraryIdentity, bindingAuthority: binding.targetAuthority, effectivePresetId: ${q(driver.directPresetId)},
            intent: { kind: 'ordinary' },
        } })
        if (!reservation.ticket) return { reservation }
        const { ticket } = reservation
        let initial
        let cancelled
        try {
            initial = await invoke('native_generation_status', { ticket, waitMs: 0 })
        } finally {
            cancelled = await invoke('native_generation_cancel', { ticket, reason: 'lifecycle' })
        }
        return { reservation, initial, cancelled }
    })()`)
    assert.ok(result.reservation.ticket, name + ' reserves: ' + (result.reservation.unsupported ?? 'no ticket'))
    assert.deepEqual([result.initial.phase, result.initial.dispatch, result.initial.output], ['reserved', 'none', 'none'])
    assert.deepEqual([result.cancelled.phase, result.cancelled.dispatch, result.cancelled.output], ['cancelled', 'none', 'none'])
    assert.deepEqual(reroll ? await driver.conversation() : await driver.messages(), before,
        'Unclaimed direct reservation leaves the stored chat untouched')
    assert.equal(fixture.requestCount, 0)
    const witness = await driver.witness()
    verifyNativeEvents(witness, { execute: false })
    const snapshot = await driver.profile(true)
    const idleCounts = Object.fromEntries(manifest.entries.map(({ id }) => [id,
        { 'must-be-native': 0, 'allowed-webview': 0, 'web-only': 0 }]))
    assert.deepEqual(snapshot.counts, idleCounts, 'Reserve-only case never enters the WebView Send path')
    return { name, passed: true, requests: 0, status: result.cancelled, witness, snapshot }
}

function captureAnthropicWire(request, settings) {
    const { input, key, model, origin, path, streaming } = settings
    assert.ok(key && !request.path.includes(key) && !request.text.includes(key), 'Proxy key stays out of the path and body')
    assert.deepEqual({ origin: request.origin, method: request.method, path: request.path },
        { origin: 'primary', method: 'POST', path }, 'Owned proxy URL uses the AN3 autofill rule')
    assert.deepEqual({ model: request.json.model, stream: request.json.stream, composer: request.json.messages.at(-1) },
        { model, stream: streaming, composer: { role: 'user', content: input } }, 'Custom API sends the Anthropic string message shape')
    assert.deepEqual(request.json.metadata, { user_id: 'synthetic' }, 'Anthropic JSON parameter reaches the provider')
    if (settings.thinking) assert.deepEqual(request.json.thinking, settings.thinking, 'Anthropic request carries the configured thinking budget')
    const values = {
        host: new URL(origin).host, 'content-type': 'application/json', 'x-api-key': key,
        'anthropic-version': '2023-06-01', accept: 'application/json', [anthropicHeader]: anthropicHeaderValue,
    }
    for (const [name, expected] of Object.entries(values)) {
        const actual = request.rawHeaders.filter(([header]) => header.toLowerCase() === name).map(([, value]) => value)
        assert.ok(actual.length === 1 && actual[0] === expected, 'Exactly one expected ' + name + ' header')
    }
    assert.ok(request.rawHeaders.every(([name, value]) =>
        !name.includes(key) && (name.toLowerCase() === 'x-api-key' || !value.includes(key))), 'Proxy key stays in x-api-key')
    const { host, 'x-api-key': credential, ...headers } = request.headers
    return { method: request.method, path: request.path, headers, body: request.text }
}

async function runAnthropicScenario({ name, driver, fixture, manifest, restart, anthropicOracle }) {
    const settings = driver.anthropic
    const { owner, ownerCase, expectedReply, refusal } = settings
    const native = name !== 'ANTHROPIC-JS' && !refusal
    const cancel = ownerCase?.action === 'stop-held'
    const failure = ownerCase && !cancel
    const expectedRequests = owner?.requests.count ?? 1
    const before = await driver.messages()
    if (failure) {
        fixture.setReply({ kind: 'text', status: 418, body: 'Unexpected extra Anthropic request.' })
        fixture.script(ownerCase.repeatReply ? Array(expectedRequests).fill(ownerCase.replies[0]) : ownerCase.replies)
    } else if (cancel) fixture.holdBody(32)
    else if (native) fixture.hold()

    await driver.begin()
    await driver.send(false, settings.input)
    const ticket = native ? await driver.ticket() : null
    let bodyCancellation = null
    let status = null
    if (ticket && !failure) {
        await fixture.waitForRequests(1)
        await until(() => driver.witness(), hasStatusAfterIssuedProof, 'Anthropic Issued proof adopted')
        if (cancel) bodyCancellation = await cancelHeldBody(driver, fixture, ticket)
        else fixture.release()
    }
    if (ticket) {
        status = await driver.settled(ticket)
        const phase = failure ? 'failed' : cancel ? 'cancelled' : 'completed'
        assert.equal(status.phase, phase)
        assert.equal(status.output, phase === 'completed' ? 'committed' : 'none')
        if (failure) {
            const reply = ownerCase.replies.at(-1)
            const invalid = reply.kind === 'text'
            const text = invalid ? 'HTTP ' + reply.status + ' returned invalid JSON' : owner.alerts[0].text
            const { category, httpStatus, prefix, sdkMessage } = status.failure
            assert.deepEqual({ category, httpStatus, prefix, sdkMessage },
                { category: invalid ? 'decode' : 'http', httpStatus: reply.status, prefix: undefined, sdkMessage: text })
            await driver.error(text, { exact: true })
        }
    }

    await driver.idle()
    if (cancel) assert.deepEqual(await driver.errorDialogs(), [], 'Anthropic Stop ends without an error dialog')
    assert.equal(fixture.requestCount, expectedRequests)
    assert.equal(fixture.scriptLength, 0, 'Every scripted attempt is consumed')
    const requests = fixture.requests.map(request => captureAnthropicWire(request, settings))
    assert.ok(requests.every(request => isDeepStrictEqual(request, requests[0])), 'Anthropic retries preserve the body and provider headers')
    const witness = await driver.witness()
    const snapshot = await driver.profile(true)
    if (ticket) {
        verifyNativeEvents(witness)
        verifyTerminalWitness(witness, ticket, status.phase)
        assertNoJsProcessing(snapshot, manifest)
    } else {
        verifyJsControl(snapshot, manifest, { requestOllama: false })
        if (refusal) {
            verifyUnsupportedReservation(witness, refusal, name)
            verifyNativeEvents(witness, { execute: false })
            assert.ok(!witness.events.some(event => ['native_generation_capture_witness', 'native_generation_proof'].includes(event.command)))
            assert.equal(witness.pluginCalls.count, 0, 'No native host work precedes the Anthropic fallback')
        } else assert.deepEqual(witness.events, [], 'Anthropic opt-out uses no native generation commands')
    }

    const hasOutput = !failure && !cancel
    const rows = await until(() => driver.messages(), value => value.length === before.length + (hasOutput ? 2 : 1)
        && (!hasOutput || value.at(-1)?.data === expectedReply.text), 'Anthropic composer and reply persisted')
    assert.deepEqual(rows.slice(0, before.length), before, 'Anthropic Send keeps existing history')
    const { role, data } = rows[before.length]
    assert.deepEqual({ role, data }, { role: 'user', data: settings.input })
    const observation = { wire: requests[0], output: null }
    let restartEvidence = null
    if (hasOutput) {
        const output = rows.at(-1)
        observation.output = { role: output.role, text: output.data, model: output.generationInfo.model }
        assert.deepEqual(observation.output,
            { role: 'char', text: expectedReply.text, model: expectedReply.generationInfo.model })
        await driver.shown(output.chatId, expectedReply.text, { exactBody: true })
        if (native) {
            assert.equal(output.chatId, status.messageId)
            assert.deepEqual(observation, anthropicOracle, 'Native and real TypeScript Send agree on Anthropic body, provider headers and reply')
            restartEvidence = await verifyRestart(await restart(driver), manifest, snapshot, async current => {
                assert.deepEqual(await current.messages(), rows, 'Anthropic Send rows survive process restart')
                await current.shown(output.chatId, expectedReply.text, { exactBody: true })
            })
            assert.equal(fixture.requestCount, 1, 'Anthropic restart never redispatches')
        }
    }
    return { name, passed: true, requests: fixture.requestCount, status, observation, witness, snapshot,
        bodyCancellation, restartEvidence, restartVerified: restartEvidence !== null }
}


export function verifyHypaWindowBodyReads({ complete, windowed, maxWindowRows }, historicalRows, native) {
    assert.equal(complete, 0, 'HypaV3 Send never reads the complete conversation in the WebView')
    assert.ok(maxWindowRows <= viewportBudget, 'HypaV3 Send reads at most one viewport page at a time')
    // Count even overlapping pages and the one-row revision check made while saving the composer.
    const bodyRowsUpperBound = windowed * maxWindowRows
    if (native) {
        assert.ok(bodyRowsUpperBound < historicalRows,
            `Native HypaV3 WebView could receive ${bodyRowsUpperBound} body rows from a ${historicalRows}-row conversation`)
    }
    return { historicalRows, bodyRowsUpperBound }
}

async function runMemoryScenario({ name, driver, fixture, manifest, restart, memoryOracle }) {
    const { control, stopSupa } = memoryScenarios[name]
    const native = Boolean(control)
    if (native) assert.ok(memoryOracle, `Run ${control} before ${name}`)
    const { entry, observation, fixtureSha256, window, openingReads } = driver.memory
    const stopped = stopSupa || entry.expected === 'aborted'
    const failed = entry.expected === 'memory-failure'
    const phase = stopped ? 'cancelled' : failed ? 'failed' : 'completed'
    const steps = stopSupa ? entry.steps.slice(0, 1) : entry.steps
    const memoryField = entry.mode === 'supa' ? 'supaMemoryData' : 'hypaV3Data'
    const readMemory = conversation => Object.fromEntries(Object.keys(observation.before).map(field => [field,
        Object.hasOwn(conversation, field) ? { present: true, value: conversation[field] } : { present: false },
    ]))
    const holdReply = step => {
        fixture.setReply({ content: step.content, status: step.status ?? 200, body: step.error ? { error: step.error } : undefined })
        fixture.hold()
    }
    const before = await driver.conversation()
    assert.deepEqual(readMemory(before), observation.before, 'Seeded memory matches the TypeScript fixture')
    holdReply(steps[0])
    await driver.begin()
    await driver.send(false, input)
    if (window && native) {
        const reserved = await reservationOutcome(driver, 'bounded HypaV3 reservation')
        const result = reserved.events.find(event => event.command === 'native_generation_reserve_ollama').result
        assert.ok(result?.ticket, 'Bounded HypaV3 Send was refused as ' + result?.unsupported)
    }
    const ticket = native ? await driver.ticket() : null
    await fixture.waitForRequests(1)
    assert.equal(fixture.heldCount, 1, 'First memory Send reply is held')
    if (!window) assert.deepEqual(readMemory(await driver.conversation()), observation.before, 'Held summary has made no memory commit')
    let issuedProof
    if (native) {
        const preparing = await driver.status(ticket)
        assert.equal(preparing.phase, 'running')
        assert.equal(preparing.dispatch, window ? 'issued' : 'none')
        const reservations = (await driver.witness()).events.filter(event => event.command === 'native_generation_reserve_ollama')
        assert.equal(reservations.length, 1, 'One ordinary reservation')
        assert.equal(reservations[0].intentKind, 'ordinary')
        assert.ok(sameTicket(reservations[0].result?.ticket, ticket))
        assert.equal(reservations[0].historyWindowMultiplier, window ? 2 : null)
    }
    for (const [index, step] of steps.entries()) {
        await fixture.waitForRequests(index + 1)
        assert.equal(fixture.heldCount, 1, `Held ${step.phase} request ${index + 1}`)
        if (stopSupa || step.abort) {
            assert.deepEqual(readMemory(await driver.conversation()), observation.before, 'Pending memory has not committed')
            await driver.stop()
            if (native) {
                await until(() => driver.witness(), value => value.events.some(event => event.command === 'native_generation_cancel'
                    && event.state === 'resolved' && sameTicket(event.result?.ticket, ticket) && event.result.cancelDecision === 'user'
                    && (!stopSupa || event.result.phase === 'running')), 'The real Stop records the user decision')
            }
            if (step.abort) {
                await until(() => fixture.abortedCount, value => value === 1, 'HypaV3 Stop closes the held summary socket')
                assert.equal(fixture.heldCount, 0)
            } else {
                assert.equal(fixture.heldCount, 1, 'SupaMemory Stop leaves the summary reply open')
                fixture.release()
            }
            assert.equal(fixture.requestCount, index + 1)
            break
        }
        if (step.phase === 'main' && native) {
            await until(() => driver.witness(), hasStatusAfterIssuedProof, 'Memory primary Issued proof adopted')
            issuedProof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
            verifyIssued(issuedProof)
            assert.ok(issuedProof.affectedUnitKeys.includes(conversationUnit(memoryField)), 'Issued proof includes the summary')
            assert.deepEqual(readMemory(await driver.conversation()), memoryOracle.memory, 'Summary is durable before the primary reply')
        }
        fixture.release()
        if (steps[index + 1]) holdReply(steps[index + 1])
    }

    const completed = phase === 'completed'
    const status = ticket ? await driver.settled(ticket) : null
    if (native) {
        assert.equal(status.phase, phase)
        assert.equal(status.output, completed ? 'committed' : 'none')
        assert.equal(status.dispatch, completed ? 'issued' : 'none')
        if (failed) assert.equal(status.failure.category, 'memory')
    }
    const alert = failed ? observation.alerts[0] : null
    if (failed) await driver.error(alert, { exact: true })
    await driver.idle()
    if (!failed) assert.deepEqual(await driver.errorDialogs(), [])
    const terminal = await settledRead(() => driver.conversation(), conversation =>
        conversation.message.length === before.message.length + (completed ? 2 : 1)
        && isDeepStrictEqual(readMemory(conversation), observation.afterReloadStored), 'Memory composer, output and summary persisted')
    assert.deepEqual(terminal.message.slice(0, before.message.length), before.message, 'Earlier messages are preserved')
    const composer = terminal.message[before.message.length]
    assert.deepEqual({ role: composer.role, data: composer.data }, { role: 'user', data: input })
    assert.deepEqual(terminal.futureConversation, before.futureConversation)
    const memory = readMemory(terminal)
    assert.deepEqual(memory, observation.afterReloadStored, 'Persisted memory matches the real TypeScript corpus')
    const wire = fixture.requests.map(({ method, url, text }) => ({ method, url, text }))
    assert.equal(wire.length, steps.length)
    assert.ok(wire.every(request => request.method === 'POST' && request.url === '/api/chat'), 'Only the owned Ollama fixture was used')
    for (const [index, step] of steps.entries()) {
        if (step.phase === 'summary') assert.equal(wire[index].text, observation.trace[index].body, 'Ordinary Send summarizes the captured earlier turns')
    }
    if (window) {
        assert.equal(before.message[window.boundaryIndex].chatId, window.boundaryMemo, 'Stored boundary uses the absolute index')
        assert.deepEqual(fixture.requests[0].json.messages, window.prompt, 'One primary request contains the selected summaries and complete bounded suffix')
    }
    assert.equal(fixture.abortedCount, Number(entry.expected === 'aborted'))
    const output = completed ? terminal.message.at(-1) : null
    if (output) {
        assert.deepEqual({ role: output.role, data: output.data }, { role: 'char', data: steps.at(-1).content })
        await driver.shown(output.chatId, output.data, { exactBody: true })
    }
    const savedOutput = output ? { role: output.role, data: output.data, inputTokens: output.generationInfo.inputTokens,
        outputTokens: output.generationInfo.outputTokens } : null
    const result = { wire, memory, output: savedOutput, alert }
    const witness = await driver.witness()
    const snapshot = await driver.profile(true)
    const historyReadBound = window ? verifyHypaWindowBodyReads(witness.conversationReads, before.message.length, native) : null
    if (!native) {
        assert.deepEqual(witness.events, [], 'The TS control uses no native Send commands')
        verifyJsControl(snapshot, manifest, { appliesResponse: completed, historyLimit: Boolean(window) })
        let restartEvidence
        if (window) {
            const reopened = await restart(driver)
            restartEvidence = await verifyJsRestart(reopened, manifest, snapshot, terminal.message, output)
            assert.deepEqual(readMemory(await reopened.conversation()), memory, 'TypeScript HypaV3 memory survives restart')
            assert.equal(fixture.requestCount, 1, 'History restart never redispatches')
        }
        return { name, passed: true, fixtureSha256, observation: result, witness, snapshot,
            ...(window ? { boundaryMemo: window.boundaryMemo, boundaryIndex: window.boundaryIndex, openingReads, historyReadBound, restartEvidence } : {}) }
    }

    verifyNativeEvents(witness)
    verifyTerminalWitness(witness, ticket, phase, { requireStatus: completed })
    assertNoJsProcessing(snapshot, manifest)
    const proof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
    assert.ok(proof.affectedUnitKeys.includes(conversationUnit(memoryField)), 'Terminal proof includes the committed summary')
    if (!completed) {
        assert.equal(proof.outputMessageId, null)
        assert.equal(proof.receipts.output, null)
    } else {
        assert.deepEqual(proof.receipts.effects, issuedProof.receipts.effects)
        assert.equal(proof.outputMessageId, status.messageId)
        assert.equal(output.chatId, status.messageId)
    }
    const expected = stopSupa ? { ...memoryOracle, wire: memoryOracle.wire.slice(0, 1), output: null } : memoryOracle
    assert.deepEqual(result, expected, 'Native and TypeScript ordinary Send agree')
    const restartEvidence = await verifyRestart(await restart(driver), manifest, snapshot, async current => {
        assert.deepEqual(await current.conversation(), terminal, 'Stored memory and messages survive the app restart')
        if (output) await current.shown(output.chatId, output.data, { exactBody: true })
    })
    assert.equal(fixture.requestCount, wire.length, 'Restart issues no duplicate summary or primary request')
    return { name, passed: true, fixtureSha256, ticket, status, issuedProof, proof, wire, memory, output: savedOutput,
        ...(window ? { boundaryMemo: window.boundaryMemo, boundaryIndex: window.boundaryIndex, openingReads, historyReadBound } : {}),
        witness, snapshot, restartEvidence, restartVerified: true }
}

const hanuraiQueryFailure = { error: 'Synthetic Hanurai query failure.' }

async function sendWarmHanurai(driver, text, history) {
    const expected = { index: '1', name: 'Synthetic other', rowIds: history.map(message => message.chatId).sort() }
    const selectedConversation = `(() => {
        const selected = [...document.querySelectorAll('button[data-risu-chat-idx].bg-selected')]
            .filter(button => button.getClientRects().length)
        const rowIds = [...document.querySelectorAll('[data-chat-id]')].filter(row => row.getClientRects().length)
            .map(row => row.getAttribute('data-chat-id')).filter(Boolean).sort()
        return {
            index: selected.length === 1 ? selected[0].getAttribute('data-risu-chat-idx') : null,
            name: selected.length === 1 ? selected[0].querySelector(':scope > span')?.textContent.trim() : null,
            rowIds,
        }
    })()`
    await until(() => driver.evaluate(selectedConversation), value => isDeepStrictEqual(value, expected),
        'Warm conversation selected and original rows shown')
    await driver.fill('textarea.text-input-area', text)
    return until(() => driver.evaluate(`(() => {
        const selection = ${selectedConversation}
        const buttons = [...document.querySelectorAll('.button-icon-send')].filter(button =>
            button.getClientRects().length && !button.disabled)
        if (buttons.length !== 1 || JSON.stringify(selection) !== ${q(q(expected))}) return null
        buttons[0].click()
        return selection
    })()`), Boolean, 'Send submits in the selected warm conversation')
}

async function runEmbeddingMemoryAttempt({ driver, fixture, manifest, settings, native, outcome, warm = false }) {
    const { entry, observation, composer } = settings
    const chatId = warm ? 'conversation-other' : conversationId
    const document = entry.steps.findIndex(step => step.phase === 'embedding')
    const firstQuery = document + 1
    const first = warm ? firstQuery : 0
    const completed = outcome === 'completed'
    const legacyHypa = entry.root?.hypaMemory === true
    const abortsQuery = entry.mode === 'hypav3' && outcome === 'cancelled'
    const stopsAtFirstQuery = outcome === 'failed' || abortsQuery
    const steps = entry.steps.slice(first, stopsAtFirstQuery ? firstQuery + 1 : completed ? undefined : -1)
    const expectedCache = { count: observation.embeddingCache.length, bytes: entry.steps[document].vectors.flat().length * 4 }
    const cache = () => driver.invoke('pds_hypa_embedding_usage')
    const readMemory = chat => Object.fromEntries(Object.keys(observation.before).map(field => [field,
        Object.hasOwn(chat, field) ? { present: true, value: chat[field] } : { present: false },
    ]))
    const holdReply = (step, position) => {
        const fails = outcome === 'failed' && position === firstQuery
        const body = fails ? hanuraiQueryFailure : step.vectors && {
            object: 'list',
            data: step.vectors.map((embedding, index) => ({ object: 'embedding', index, embedding })),
        }
        fixture.setReply({ content: step.content, status: fails ? 503 : 200, body })
        fixture.hold()
    }
    const before = await driver.conversation(chatId)
    if (!warm && entry.mode !== 'hanurai') {
        assert.deepEqual(before.message.map(message => message.chatId), observation.historyTextTokens.slice(0, -1).map(row => row.id))
        const tail = before.message.at(-1)
        await driver.shown(tail.chatId, tail.data, { exactBody: true })
    }
    assert.deepEqual(readMemory(before), observation.before)
    assert.deepEqual(await cache(), warm ? expectedCache : { count: 0, bytes: 0 })
    const offset = fixture.requestCount
    holdReply(steps[0], first)
    await driver.begin()
    const warmSelection = warm ? await sendWarmHanurai(driver, composer, before.message) : null
    if (!warm) await driver.send(false, composer)
    const ticket = native ? await driver.ticket() : null
    for (const [index, step] of steps.entries()) {
        await fixture.waitForRequests(offset + index + 1)
        assert.equal(fixture.heldCount, 1, 'The owned loopback holds the expected reply')
        const position = first + index
        const { method, url, text, headers } = fixture.requests[offset + index]
        assert.equal(method, 'POST')
        assert.equal(url, step.phase === 'embedding' ? '/v1/embeddings' : '/api/chat')
        if (step.phase !== 'main') {
            assert.equal(text, observation.trace[position].body, 'Memory sends the captured auxiliary input')
            assert.deepEqual(readMemory(await driver.conversation(chatId)), observation.trace[position].jsonMemory,
                'Conversation memory stays uncommitted during auxiliary requests')
            if (native) assert.equal((await driver.status(ticket)).dispatch, 'none', 'Auxiliary calls run during preparation')
        }
        if (step.phase === 'embedding') {
            assert.ok(headers.authorization === observation.trace[position].headers
                .find(([name]) => name.toLowerCase() === 'authorization')?.[1],
                'Embedding requests use the captured authorization header')
            assert.equal(headers['content-type'], 'application/json')
        } else assert.ok(headers.authorization === undefined, 'The embedding credential stays out of Ollama requests')
        if (position === firstQuery) {
            assert.deepEqual(await cache(), expectedCache, 'Documents are durable before the first query reply')
            if (outcome === 'cancelled') {
                await driver.stop()
                await until(() => driver.witness(), value => value.events.some(event => event.command === 'native_generation_cancel'
                    && event.state === 'resolved' && sameTicket(event.result?.ticket, ticket) && event.result.cancelDecision === 'user'
                    && (abortsQuery || event.result.phase === 'running')), 'Stop is recorded while the query is held')
                if (abortsQuery) {
                    await until(() => fixture.abortedCount, count => count === 1, 'HypaV3 Stop closes the active query')
                    assert.equal(fixture.heldCount, 0)
                    break
                }
                assert.equal(fixture.heldCount, 1, 'The memory stage finishes its queries after Stop')
            }
        }
        if (step.phase === 'main' && (entry.mode === 'hypav3' || legacyHypa)) {
            const expectedBody = JSON.parse(observation.trace[position].body)
            // The UI submits the captured text as a user, while the canonical last row is an assistant.
            expectedBody.messages.at(-1).role = 'user'
            assert.deepEqual(JSON.parse(text), expectedBody, 'The primary carries the captured ranked memory and composed history')
        }
        if (step.phase === 'main' && native) {
            await until(() => driver.witness(), hasStatusAfterIssuedProof, 'Primary Issued proof adopted')
            const proof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
            verifyIssued(proof, { requireLastMemory: legacyHypa })
            if (entry.mode === 'hypav2') {
                assert.ok(proof.affectedUnitKeys.includes(conversationUnit('hypaV2Data')), 'Issued proof includes the V2 memory')
            } else if (entry.mode === 'hypav3') {
                assert.ok(proof.affectedUnitKeys.includes(conversationUnit('hypaV3Data')), 'Issued proof includes the V3 selection')
            } else if (legacyHypa) {
                assert.ok(proof.affectedUnitKeys.includes(conversationUnit('supaMemoryData')), 'Issued proof includes the legacy Hypa data')
            }
            assert.deepEqual(readMemory(await driver.conversation(chatId)), observation.trace[position].jsonMemory,
                'The primary request sees the captured committed memory')
        }
        fixture.release()
        if (steps[index + 1]) holdReply(steps[index + 1], position + 1)
    }

    const status = native ? await driver.settled(ticket) : null
    if (native) {
        assert.equal(status.phase, outcome)
        assert.equal(status.dispatch, completed ? 'issued' : 'none')
        assert.equal(status.output, completed ? 'committed' : 'none')
        if (outcome === 'failed') assert.equal(status.failure?.category, 'memory')
    }
    if (outcome === 'failed') await driver.error(q(hanuraiQueryFailure), { exact: true })
    await driver.idle()
    if (outcome !== 'failed') assert.deepEqual(await driver.errorDialogs(), [])
    const after = await settledRead(() => driver.conversation(chatId), value =>
        value.message.length === before.message.length + (completed ? 2 : 1), 'Send stores the composer and any primary reply')
    assert.deepEqual(after.message.slice(0, before.message.length), before.message)
    const submitted = after.message[before.message.length]
    assert.deepEqual({ role: submitted.role, data: submitted.data }, { role: 'user', data: composer })
    assert.deepEqual(after.futureConversation, before.futureConversation)
    const memory = readMemory(after)
    assert.deepEqual(memory, stopsAtFirstQuery ? observation.before : observation.afterReloadStored,
        'Persisted conversation memory matches the Send outcome')
    assert.deepEqual(await cache(), expectedCache, 'Queries do not enter the device cache')
    const wire = fixture.requests.slice(offset).map(({ method, url, text }) => ({ method, url, text }))
    assert.equal(wire.length, steps.length, 'Only the expected embedding and primary requests were sent')
    assert.equal(fixture.abortedCount, Number(abortsQuery), 'Only a V3 Stop aborts the held embedding query')
    const row = completed ? after.message.at(-1) : null
    const output = row ? { role: row.role, data: row.data, inputTokens: row.generationInfo.inputTokens,
        outputTokens: row.generationInfo.outputTokens } : null
    if (row) {
        assert.equal(row.data, entry.steps.at(-1).content)
        await driver.shown(row.chatId, row.data, { exactBody: true })
        if (native) assert.equal(row.chatId, status.messageId)
    }
    const witness = await driver.witness()
    const snapshot = await driver.profile(true)
    if (native) {
        verifyNativeEvents(witness)
        verifyTerminalWitness(witness, ticket, outcome, { requireStatus: completed })
        assertNoJsProcessing(snapshot, manifest)
    } else {
        assert.deepEqual(witness.events, [])
        verifyJsControl(snapshot, manifest)
    }
    return { observation: { wire, output, memory }, status, snapshot, witness, cache: expectedCache, conversation: after, warmSelection }
}

async function runUnavailableMiniLm({ name, driver, fixture, manifest, restart }) {
    const { composer } = driver.memory
    const before = await driver.conversation()
    const tail = before.message.at(-1)
    await driver.shown(tail.chatId, tail.data, { exactBody: true })
    await driver.begin()
    await driver.send(false, composer)
    const ticket = await driver.ticket()
    const status = await driver.settled(ticket)
    assert.equal(status.phase, 'failed')
    assert.equal(status.dispatch, 'none')
    assert.equal(status.output, 'none')
    assert.equal(status.failure?.category, 'memory')
    await driver.error('Similarity search failed')
    assert.equal((await driver.errorDialogs()).length, 1)
    const after = await settledRead(() => driver.conversation(), value => value.message.length === before.message.length + 1,
        'Only the composer is stored after MiniLM is unavailable')
    const { message, ...metadata } = after
    const { message: original, ...originalMetadata } = before
    assert.deepEqual(metadata, originalMetadata)
    assert.deepEqual(message.slice(0, -1), original)
    assert.deepEqual({ role: message.at(-1).role, data: message.at(-1).data }, { role: 'user', data: composer })
    const emptyCache = { count: 0, bytes: 0 }
    assert.deepEqual(await driver.invoke('pds_hypa_embedding_usage'), emptyCache)
    const witness = await driver.witness()
    assert.equal(witness.pluginCalls.count, 1, 'The real preparation pump delivers one MiniLM document callback')
    assert.deepEqual(witness.pluginCalls.delivered.map(call => call.kind), ['embed'])
    verifyNativeEvents(witness)
    verifyTerminalWitness(witness, ticket, 'failed', { requireStatus: false })
    const snapshot = await driver.profile(true)
    assertNoJsProcessing(snapshot, manifest)
    const restartEvidence = await verifyRestart(await restart(driver), manifest, snapshot, async current => {
        assert.deepEqual(await current.conversation(), after)
        assert.deepEqual(await current.invoke('pds_hypa_embedding_usage'), emptyCache)
        assert.deepEqual(await current.errorDialogs(), [])
    })
    assert.equal(restartEvidence.witness.pluginCalls.count, 0)
    assert.equal(fixture.requestCount, 0, 'Unavailable MiniLM sends no primary before or after restart')
    return { name, passed: true, status, witness, snapshot, restartEvidence, restoreVerified: true }
}

async function runEmbeddingMemoryScenario({ name, driver, fixture, manifest, restart, memoryOracle }) {
    const { native, outcome, control } = embeddingMemoryScenarios[name]
    if (control) assert.ok(memoryOracle, `Run ${control} before ${name}`)
    const settings = driver.memory
    const cold = await runEmbeddingMemoryAttempt({ driver, fixture, manifest, settings, native, outcome })
    const requests = fixture.requestCount
    const checkRestart = async (current, result, id) => {
        assert.deepEqual(await current.conversation(id), result.conversation)
        assert.deepEqual(await current.invoke('pds_hypa_embedding_usage'), result.cache)
    }
    const reopened = await restart(driver)
    let coldRestart = null
    if (native) coldRestart = await verifyRestart(reopened, manifest, cold.snapshot, current => checkRestart(current, cold, conversationId))
    else {
        await reopened.startApp()
        await checkRestart(reopened, cold, conversationId)
    }
    assert.equal(fixture.requestCount, requests, 'Restart makes no embedding or primary request')
    const { conversation: _coldConversation, ...coldResult } = cold
    if (outcome !== 'completed') return { name, passed: true, cold: coldResult, coldRestart }
    if (settings.entry.mode !== 'hanurai') {
        if (native) assert.deepEqual(cold.observation, memoryOracle, 'Native and TypeScript Hypa Send agree on wire, memory and output')
        return { name, passed: true, observation: cold.observation, cold: coldResult, coldRestart }
    }

    if (native) await reopened.evaluate('globalThis.__risunestOllamaUi.witness.end()')
    assert.deepEqual(await reopened.messages('conversation-other'), cold.conversation.message.slice(0, -2), 'Warm Send starts with the same history')
    await reopened.navigateSidebar('Synthetic other')
    const warm = await runEmbeddingMemoryAttempt({ driver: reopened, fixture, manifest, settings, native, outcome, warm: true })
    assert.deepEqual(await reopened.conversation(conversationId), cold.conversation, 'Warm Send leaves the original cold conversation intact')
    assert.deepEqual(warm.observation, { ...cold.observation, wire: cold.observation.wire.slice(1) },
        'Warm Send repeats the queries and primary over the original history with cached documents')
    const observation = { cold: cold.observation, warm: warm.observation }
    if (native) assert.deepEqual(observation, memoryOracle, 'Native and TypeScript Hanurai send the same requests and store the same outputs')
    const warmRequests = fixture.requestCount
    const warmRestart = native
        ? await verifyRestart(await restart(reopened), manifest, warm.snapshot, async current => {
            await checkRestart(current, warm, 'conversation-other')
            assert.deepEqual(await current.conversation(conversationId), cold.conversation)
        })
        : null
    assert.equal(fixture.requestCount, warmRequests, 'Warm restart never redispatches')
    const { conversation: _warmConversation, ...warmResult } = warm
    return { name, passed: true, observation, cold: coldResult, warm: warmResult, coldRestart, warmRestart }
}

const liveReplyRow = '[data-native-live-reply]'
const liveRows = (driver, id) => driver.evaluate(
    `[...document.querySelectorAll(${q(liveReplyRow)})].filter(e => e.getClientRects().length).map(e => ({
        id: e.getAttribute('data-native-live-reply'), index: Number(e.getAttribute('data-chat-index')),
        text: e.querySelector('.chattext')?.innerText.trim(),
    }))`
).then(rows => {
    if (rows.length) assert.deepEqual(rows.map(row => row.id), [id], 'One visible live row for this generation')
    return rows
})

function streamReads(witness, ticket) {
    return witness.events.filter(event => event.command === 'native_generation_stream'
        && sameTicket(event.streamRequest?.ticket, ticket))
}

async function nativeStreamUpdate(driver, ticket, append, keep, have) {
    const matching = witness => streamReads(witness, ticket).find(event => event.state === 'resolved'
        && (have === undefined || event.streamRequest.have === have)
        && !event.result.closed && event.result.keep === keep && event.result.append === append)
    const result = matching(await until(() => driver.witness(), matching, 'product stream read')).result
    assert.match(result.sequence, /^[1-9][0-9]*$/, 'A delivered text has a positive decimal cursor')
    return result
}

async function changeUnrelatedSetting(driver, ticket) {
    const readRoot = () => driver.rootFields('showMenuChatList')
    const original = await readRoot()
    assert.equal(original.fields.showMenuChatList, true, 'Initial setting is persisted and enabled')
    const clickButtonText = (label, scope) => until(() => driver.evaluate(`(() => {
        const buttons = [...document.querySelectorAll(${q(scope)})].filter(button =>
            button.getClientRects().length && !button.disabled && button.textContent.trim() === ${q(label)})
        if (buttons.length !== 1) return false
        buttons[0].click()
        return true
    })()`), Boolean, label)
    await driver.openSidebar()
    const settingsGear = '.rs-sidebar button:has(svg.lucide-settings)'
    if (!await driver.evaluate(`[...document.querySelectorAll(${q(settingsGear)})].some(button => button.getClientRects().length)`)) {
        await driver.click('.rs-sidebar button:has(svg.lucide-list)')
    }
    await driver.click(settingsGear)
    await clickButtonText('Accessibility', '.rs-setting-cont button')
    await driver.click('label:has(input[alt="Show Menu Chat List"]:checked)')
    const persisted = await until(readRoot, root => root.fields.showMenuChatList === false, 'unrelated setting flushed')
    assert.ok(persisted.revision > original.revision, 'Midstream setting did advance the library revision')
    assert.equal((await driver.status(ticket)).phase, 'running', 'Setting saves while the provider is held')
    await driver.click('.rs-setting-cont-2 > button')
    return persisted.revision
}

async function runStreamKill({ name, driver, fixture, manifest, restart, crashProcess, checkpoint, ticket, issued,
    issuedRevision, issuedRows, issuedProof, first, firstUpdate, caseId, oracleSha256 }) {
    assert.ok(crashProcess && checkpoint, 'Owned process crash and checkpoint readback are available')
    const partial = await until(() => checkpoint(ticket), row => row?.sequence === firstUpdate.sequence
        && row.text === first, 'committed device checkpoint of the visible semantic preview')
    assert.deepEqual(await driver.messages(), issuedRows, 'Checkpoint does not write a library message')
    assert.equal(await driver.invoke('pds_read_revision'), issuedRevision, 'Checkpoint does not advance the library')
    assert.equal((await driver.status(ticket)).phase, 'running')
    assert.deepEqual(fixture.heldStreamSteps, [1], 'The provider still holds the next frame')
    assert.equal(fixture.requestCount, 1)
    const snapshot = await driver.profile(true)
    const witness = await driver.witness()
    verifyNativeEvents(witness)
    assertNoJsProcessing(snapshot, manifest)

    const token = await driver.evaluate('globalThis.__risunestOllamaUi.token')
    const recovered = await crashProcess(token)
    await until(() => fixture.abortedCount, count => count === 1, 'process death drops the held request')
    assert.deepEqual(fixture.heldStreamSteps, [], 'No provider continuation was released')
    let recoveredStatus
    let recoveryProof
    let recoveredRows
    // The first run already verified and persisted terms for this same profile.
    const startupOptions = { termsPreviouslyAccepted: true }
    const recoveryEvidence = await verifyRestart(recovered, manifest, snapshot, async current => {
        await current.shown(issued.messageId, first, { exactBody: true })
        recoveredStatus = await current.settled(ticket)
        assert.deepEqual(
            [recoveredStatus.phase, recoveredStatus.dispatch, recoveredStatus.output, recoveredStatus.cancelDecision],
            ['interrupted', 'uncertain', 'committed', null],
            'An interrupted Send recovers with one reply and no cancellation decision',
        )
        assert.equal(recoveredStatus.messageId, issued.messageId)
        assert.equal(recoveredStatus.checkpoint, '1')
        recoveryProof = await current.invoke('native_generation_proof', { ticket, normalization: null })
        assert.equal(recoveryProof.at, 'interrupted')
        assert.equal(recoveryProof.outputMessageId, issued.messageId)
        assert.ok(recoveryProof.receipts.output)
        recoveredRows = await current.messages()
        assert.equal(recoveredRows.length, issuedRows.length + 1)
        assert.deepEqual(recoveredRows.slice(0, -1), issuedRows, 'The full original history and composer row survive process death')
        assert.deepEqual([recoveredRows.at(-1).role, recoveredRows.at(-1).chatId, recoveredRows.at(-1).data],
            ['char', issued.messageId, first], 'Recovered reply matches the durable semantic preview exactly')
        assert.equal(await checkpoint(ticket), null, 'Settlement clears the device checkpoint')
    }, startupOptions)
    assert.equal(fixture.requestCount, 1, 'Process recovery never redispatches')

    const recoveredToken = await recovered.evaluate('globalThis.__risunestOllamaUi.token')
    const restartEvidence = await verifyRestart(await restart(recoveredToken), manifest, snapshot, async current => {
        await current.shown(issued.messageId, first, { exactBody: true })
        assert.deepEqual(await current.messages(), recoveredRows, 'A second process restart does not duplicate the partial reply')
        assert.equal((await current.settled(ticket)).phase, 'interrupted')
        const proof = await current.invoke('native_generation_proof', { ticket, normalization: null })
        assert.deepEqual(proof.receipts.output, recoveryProof.receipts.output, 'Recovery keeps the original output receipt')
        assert.equal(await checkpoint(ticket), null)
    }, startupOptions)
    assert.equal(fixture.requestCount, 1, 'A second restart never redispatches')
    return { name, passed: true, ticket, issuedRevision, issuedProof, snapshot, witness, partial, recoveryProof,
        oracle: { caseId, oracleSha256 }, status: recoveredStatus, rows: recoveredRows, requests: fixture.requestCount,
        aborted: fixture.abortedCount, processCrashInjected: true, recoveryEvidence, restartEvidence, restartVerified: true }
}

function loadStreamOracle(name) {
    const { oracle, oracleSha256 } = readReviewedOracle(name, 'stream', 'RISUNEST_OLLAMA_STREAM_ORACLE')
    const caseId = streamScenarios[name]
    assert.equal(oracle.schema, 1)
    assert.equal(oracle.complete, true)
    assert.equal(oracle.displayMode, 'off')
    const rowsForCase = oracle.cases.filter(entry => entry.id === caseId)
    const [captured] = rowsForCase
    assert.ok(rowsForCase.length === 1 && captured.steps.length >= 2 && Array.isArray(captured.streamingStates),
        'Complete real TypeScript observation for the selected stream')
    return { captured, caseId, oracleSha256 }
}

async function runStreamScenario({ name, driver, fixture, manifest, restart, crash, crashProcess, checkpoint }) {
    const { captured, caseId, oracleSha256 } = driver.streamOracle
    fixture.setStream(captured.steps.map(step => ({ ...step, hold: true })))

    const beforeRows = await driver.messages()
    const otherBefore = name === 'STREAM-NAV' ? await driver.messages('conversation-other') : null
    await driver.begin()
    await driver.send()
    const ticket = await driver.ticket()
    await fixture.waitForRequests(1)
    const [request] = fixture.requests
    assert.deepEqual([request.method, request.url, request.json?.stream], [captured.request.method, captured.request.path, true])
    assert.equal(request.json.messages.filter(message => message.role === 'user' && message.content === input).length, 1)
    const issued = await until(() => driver.status(ticket), value => value.dispatch === 'issued', 'stream Issued')
    assert.deepEqual([issued.phase, issued.streaming, issued.output], ['running', true, 'none'])
    const issuedProof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
    verifyIssued(issuedProof)
    await until(() => driver.witness(), hasStatusAfterIssuedProof, 'stream renderer adopts Issued')
    const revision = () => driver.invoke('pds_read_revision')
    const issuedRevision = await revision()
    const issuedRows = name === 'STREAM-KILL' ? await driver.messages() : null
    const hold = index => until(() => fixture.heldStreamSteps, steps => steps.length === 1 && steps[0] === index,
        `held stream write ${index}`)
    const shown = text => until(() => liveRows(driver, issued.messageId),
        rows => rows[0]?.text === text, 'visible live reply')
    const latestTexts = []
    const show = async (index, text) => {
        await hold(index)
        fixture.releaseStep(index)
        await hold(index + 1)
        const [row] = await shown(text)
        assert.equal(row.index, beforeRows.length + 1, 'Live reply follows the retained history and composer')
        latestTexts.push(row.text)
    }

    const early = name === 'STREAM-STOP-EARLY'
    const cancelled = early || name === 'STREAM-STOP' || name === 'STREAM-EDIT'
    let beforeLoss
    let beforeWitness
    let settingRevision = null
    let awayReads
    const [first, second] = captured.streamingStates.filter(Boolean)

    await hold(0)
    if (early) {
        assert.equal(captured.stopBefore, 0)
        assert.deepEqual(await liveRows(driver, issued.messageId), [], 'No reply is shown before the first provider frame')
    } else {
        assert.ok(first, 'The oracle provides a nonempty first preview')
        await show(0, first)
        const firstUpdate = await nativeStreamUpdate(driver, ticket, first, 0)
        assert.equal(await revision(), issuedRevision, 'The first live reply leaves the library revision at Issued')
        if (name === 'STREAM-KILL') {
            const rawFirst = captured.steps[0].lines[0].message.content
            assert.notEqual(first, rawFirst, 'The crash fixture exercises a semantic output rewrite')
            assert.deepEqual(issuedRows.slice(0, -1), beforeRows, 'Issued preserves the ordered original history')
            assert.deepEqual([issuedRows.at(-1).role, issuedRows.at(-1).data], ['user', input])
            return runStreamKill({ name, driver, fixture, manifest, restart, crashProcess, checkpoint, ticket, issued,
                issuedRevision, issuedRows, issuedProof, first, firstUpdate, caseId, oracleSha256 })
        } else if (name === 'STREAM-NAV') {
            await driver.navigateSidebar('Synthetic other')
            await driver.shown('message-other', otherText)
            assert.deepEqual(await liveRows(driver, issued.messageId), [])
            awayReads = streamReads(await driver.witness(), ticket).length
            assert.equal((await driver.status(ticket)).phase, 'running', 'Navigation leaves the original owner running')
            fixture.releaseStep(1)
            await hold(2)
        } else if (name === 'STREAM-PERR') {
            assert.equal(typeof captured.outcome.error, 'string')
        } else {
            if (name === 'STREAM-RELOAD') {
                assert.ok(crash, 'Renderer-loss launcher is available')
                beforeLoss = await driver.profile()
                beforeWitness = await driver.witness()
                driver = await crash(driver)
                await driver.begin()
                await driver.startApp({ waitForIdle: false })
                // The first provider write is still the most recent text in the owner.
                await shown(first)
                await nativeStreamUpdate(driver, ticket, first, 0, null)
                const observedActive = (await driver.witness()).events.some(event => event.command === 'native_generation_active'
                    && event.state === 'resolved' && event.result.some(value => sameTicket(value.ticket, ticket) && value.streaming))
                assert.ok(observedActive, 'New document discovers the running stream with its actual active scan')
            }
            if (name === 'STREAM-FLUSH') {
                settingRevision = await changeUnrelatedSetting(driver, ticket)
                await shown(first)
            }
            assert.ok(second, 'The oracle provides a nonempty second preview')
            await show(1, second)
            if (name === 'STREAM-SUCC') {
                assert.notEqual(first, second, 'Two distinct live texts were rendered')
                const next = await nativeStreamUpdate(driver, ticket, second.slice(first.length), first.length, firstUpdate.sequence)
                assert.ok(BigInt(next.sequence) > BigInt(firstUpdate.sequence), 'S4 incremental live read advances the cursor')
                assert.equal(await revision(), issuedRevision, 'The second live reply leaves the library revision at Issued')
            }
        }
    }
    if (cancelled) {
        if (name === 'STREAM-EDIT') await driver.editEarlier()
        else await driver.stop()
        await until(() => fixture.abortedCount, count => count === 1, 'cancel closes the held provider request')
        assert.deepEqual(fixture.heldStreamSteps, [], 'No remaining provider write is held after cancel')
    } else {
        fixture.releaseStep(captured.steps.length - 1)
    }
    const status = await driver.settled(ticket)
    const phase = cancelled ? 'cancelled' : name === 'STREAM-PERR' ? 'failed' : 'completed'
    assert.equal(status.phase, phase)
    assert.equal(status.cancelDecision, cancelled ? name === 'STREAM-EDIT' ? 'edit' : 'user' : null)
    assert.equal(status.output, early ? 'none' : 'committed')
    if (name === 'STREAM-PERR') await driver.error(captured.outcome.error, { exact: true })
    await driver.idle()
    if (name === 'STREAM-NAV') {
        await driver.shown('message-other', otherText)
        assert.deepEqual(await liveRows(driver, issued.messageId), [])
        assert.equal(streamReads(await driver.witness(), ticket).length, awayReads, 'No new stream read starts while away')
        await driver.navigateSidebar('Synthetic conversation')
        assert.deepEqual(await driver.messages('conversation-other'), otherBefore, 'The other conversation retains its rows')
    }
    const expectedOutput = early ? null : captured.storedAtSettlement.text
    if (early) assert.equal(captured.storedAtSettlement, null, 'TypeScript has no Stop-before-text reply at settlement')
    if (!early && (cancelled || name === 'STREAM-PERR')) {
        assert.equal(expectedOutput, latestTexts.at(-1), 'Closing output equals the last text seen on screen')
    }
    if (!early) await driver.shown(status.messageId, expectedOutput, { exactBody: true })
    assert.equal(await driver.evaluate(`document.querySelectorAll(${q(liveReplyRow)}).length`), 0, 'The transient row is retired')
    if (name === 'STREAM-SUCC') {
        assert.equal(status.committedRevision, issuedRevision + 1, 'One generation commit after Issued')
        assert.equal(await revision(), issuedRevision + 1, 'The current library includes exactly that post-Issued commit')
    }
    const witness = await driver.witness()
    if (beforeLoss) {
        verifyRecoveryWitness(beforeWitness, witness, ticket, phase)
    } else {
        verifyNativeEvents(witness)
        verifyTerminalWitness(witness, ticket, phase)
    }
    if (name === 'STREAM-SUCC') {
        assert.equal(witness.conversationReads.complete, 0, 'Windowed streaming never reads the full history')
        assert.ok(witness.conversationReads.maxWindowRows <= viewportBudget, 'Each read stays within one viewport page')
    }
    const snapshot = await driver.profile(true)
    if (beforeLoss) verifyRestartProfile(snapshot, manifest, beforeLoss)
    else assertNoJsProcessing(snapshot, manifest)
    const proof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
    assert.equal(proof.failedWithOutput, phase === 'failed')
    assert.equal(proof.outputMessageId, early ? null : status.messageId)
    assert.equal(Boolean(proof.receipts.output), !early)

    const rows = name === 'STREAM-EDIT'
        ? await until(() => driver.messages(), rows => rows.find(row => row.chatId === 'message-a')?.data === edited, 'held edit persisted')
        : await driver.messages()
    const expectedEarlier = beforeRows.map(row => name === 'STREAM-EDIT' && row.chatId === 'message-a' ? { ...row, data: edited } : row)
    assert.deepEqual(rows.slice(0, beforeRows.length), expectedEarlier, 'Ordered earlier rows are preserved, including the held edit')
    assert.equal(rows.length, beforeRows.length + (early ? 1 : 2), 'Exactly one composer row and only the expected reply')
    assert.deepEqual([rows[beforeRows.length].role, rows[beforeRows.length].data], ['user', input])
    if (!early) assert.deepEqual([rows.at(-1).role, rows.at(-1).chatId, rows.at(-1).data], ['char', status.messageId, expectedOutput])
    if (name === 'STREAM-EDIT') await driver.shown('message-a', edited, { exactBody: true })
    assert.equal(fixture.requestCount, 1, 'Only one streamed provider request')
    const restartEvidence = await verifyRestart(await restart(driver), manifest, beforeLoss ?? snapshot, async current => {
        assert.deepEqual(await current.messages(), rows, 'The exact ordered rows survive process restart')
        if (!early) await current.shown(status.messageId, expectedOutput, { exactBody: true })
        if (name === 'STREAM-EDIT') await current.shown('message-a', edited, { exactBody: true })
        if (otherBefore) assert.deepEqual(await current.messages('conversation-other'), otherBefore)
        if (settingRevision !== null) {
            assert.equal((await current.rootFields('showMenuChatList')).fields.showMenuChatList, false)
        }
    })
    assert.equal(fixture.requestCount, 1, 'Restart does not redispatch the stream')
    return { name, passed: true, status, issuedProof, proof, snapshot, witness, beforeLoss, beforeWitness,
        oracle: { caseId, oracleSha256 }, latestTexts, issuedRevision, settingRevision, awayReads,
        openingReads: driver.streamOpeningReads,
        rows, requests: fixture.requestCount, aborted: fixture.abortedCount, restartEvidence, restartVerified: true }
}

function rerollProjection(conversation, before, index, selectedIndex) {
    assert.equal(conversation.rerollRecovery == null, true, 'The Reroll recovery is cleared after durable projection')
    const rows = conversation.message
    assert.equal(rows.length, before.length, 'Reroll does not add a visible chat row')
    assert.deepEqual(rows.slice(0, index), before.slice(0, index), 'Reroll preserves the full earlier history')
    assert.deepEqual(rows.slice(index + 1), before.slice(index + 1), 'Reroll preserves the trailing comment')
    const original = before[index]
    const carrier = rows[index]
    const { responseVariants: variants, ...projected } = carrier
    assert.equal(variants.groupId, original.chatId)
    assert.equal(variants.candidates.length, 2)
    assert.deepEqual(variants.candidates[0], original.responseVariants.candidates[0], 'The original candidate is stored intact')
    const replacement = variants.candidates[1].messages
    assert.equal(replacement.length, 1)
    assert.deepEqual([replacement[0].role, replacement[0].data], ['char', rerollFixture.reply])
    const selected = variants.candidates[selectedIndex]
    assert.equal(variants.selectedId, selected.id)
    assert.deepEqual(projected, { ...selected.messages[0], chatId: original.chatId }, 'The stored row projects the selected candidate')
    return carrier
}

async function runRerollScenario({ name, driver, fixture, manifest, restart, rerollOracle }) {
    const native = name !== 'REROLL-JS'
    const stop = name === 'REROLL-STOP'
    const phase = stop ? 'cancelled' : 'completed'
    const before = await driver.messages()
    assert.deepEqual(before, rerollFixture.messages, 'The public Reroll targets the exact seeded conversation')
    const index = before.findIndex(row => row.chatId === 'reroll-original')
    const original = before[index]
    const reset = before.findIndex(row => row.disabled === 'allBefore')
    const history = before.slice(0, index)
    assert.ok(reset > 0 && index > 8, 'Neither the prompt nor the response-tail window starts at row zero')

    fixture.setReply({ content: rerollFixture.reply })
    fixture.hold()
    await driver.begin()
    if (native && !stop) await driver.arm('terminal-proof')
    await driver.reroll(original.chatId)
    await fixture.waitForRequests(1)
    const [request] = fixture.requests
    assert.equal(request.method, 'POST')
    assert.equal(request.url, '/api/chat')
    assert.equal(request.json.stream, false)
    assert.deepEqual(request.json.messages.filter(message => message.role !== 'system'), history.slice(reset + 1)
        .map(({ role, data }) => ({ role: role === 'char' ? 'assistant' : role, content: data })),
        'One primary request contains just the visible earlier turns through the Reroll anchor')
    if (name === 'REROLL-NATIVE') {
        assert.ok(rerollOracle?.passed, 'The stock TypeScript Reroll is the reference')
        assert.deepEqual(request.json, rerollOracle.request, 'Native Reroll matches the real TypeScript provider JSON')
    }

    const ticket = native ? await driver.ticket() : null
    if (ticket) await until(() => driver.status(ticket), status => status.dispatch === 'issued', 'native Reroll dispatch')
    const held = await until(() => driver.conversation(), chat => chat.rerollRecovery?.phase === 'generating', 'durable Reroll preparation')
    assert.deepEqual(held.message, history)
    assert.deepEqual(held.rerollRecovery.original, before.slice(index))
    assert.equal(held.rerollRecovery.startIndex, index)
    assert.equal(held.rerollRecovery.anchorId, history.at(-1).chatId)
    assert.deepEqual(held.rerollRecovery.outputs, {})

    if (stop) {
        await driver.stop()
        await until(() => fixture.abortedCount, count => count === 1, 'Stop closes the held Reroll request')
    }
    fixture.release()
    let tracked = null
    if (native && !stop) {
        const adoption = await driver.barrier('terminal-proof')
        try {
            const proof = adoption.events.find(event => event.command === 'native_generation_proof'
                && event.result?.at === 'completed')?.result
            assert.ok(proof?.receipts.output)
            assert.ok(proof.affectedUnitKeys.includes(conversationUnit('rerollRecovery')))
            const committed = await driver.conversation()
            const output = committed.message.at(-1)
            assert.deepEqual(committed.message.slice(0, -1), history)
            assert.equal(output.chatId, proof.outputMessageId)
            assert.equal(output.data, rerollFixture.reply)
            assert.deepEqual(committed.rerollRecovery.original, held.rerollRecovery.original)
            assert.deepEqual(committed.rerollRecovery.firstOutput, { id: output.chatId, offset: 0 })
            assert.deepEqual(committed.rerollRecovery.outputs, { [output.chatId]: output },
                'The native receipt tracks the exact committed reply before candidate projection')
            tracked = { proof, output }
        } finally {
            await driver.resume()
        }
    }
    const status = native ? await driver.settled(ticket) : null
    if (status) {
        assert.equal(status.phase, phase)
        if (stop) {
            assert.equal(status.cancelDecision, 'user')
            assert.equal(status.output, 'none')
        }
    }
    const chat = await until(() => driver.conversation(), value => value.rerollRecovery == null && (stop
        ? value.message[index]?.data === original.data
        : value.message[index]?.data === rerollFixture.reply), 'durable Reroll settlement')
    if (stop) assert.deepEqual(chat.message, before, 'Held Stop restores the original exactly once')
    const carrier = stop ? original : rerollProjection(chat, before, index, 1)
    if (tracked) assert.deepEqual(carrier.responseVariants.candidates[1].messages, [tracked.output])
    await driver.shown(carrier.chatId, carrier.data, { exactBody: true })
    if (!stop) await driver.candidatePage(carrier.chatId, '2/2')
    await driver.idle()
    const witness = await until(() => driver.witness(), value => value.generationEnds.length > 0, 'one public Reroll result')
    assert.deepEqual(witness.generationEnds, [{
        characterId, conversationId, reroll: true, status: stop ? 'aborted' : 'completed',
        messageIds: stop ? [] : [carrier.responseVariants.candidates[1].messages[0].chatId],
    }])
    const snapshot = await driver.profile(true)
    if (native) {
        verifyNativeEvents(witness)
        const reservations = witness.events.filter(event => event.command === 'native_generation_reserve_ollama')
        assert.equal(reservations.length, 1)
        assert.equal(reservations[0].intentKind, 'ordinary')
        assert.ok(reservations[0].historyWindowMultiplier > 0)
        verifyTerminalWitness(witness, ticket, phase)
        const projection = witness.events.find(event => event.command === 'native_generation_finish_reroll'
            && event.state === 'resolved' && event.result?.kind === 'projected')
        if (stop) assert.equal(projection, undefined, 'Stop never commits a candidate')
        else {
            assert.deepEqual(projection?.rerollRequest, { ticket, action: 'commit' })
            assert.ok(projection.result.revision > tracked.proof.revision, 'The candidate has a separate durable revision')
        }
        assertNoJsProcessing(snapshot, manifest)
    } else {
        assert.equal(witness.events.length, 0, 'The TypeScript reference never starts native generation')
        verifyJsControl(snapshot, manifest, { historyLimit: true })
    }
    assert.equal(witness.conversationReads.complete, 0, 'Reroll does not promote the conversation in the WebView')
    assert.equal(fixture.requestCount, 1)

    const current = await restart(driver)
    const restartEvidence = native
        ? await verifyRestart(current, manifest, snapshot, async reopened => {
            assert.deepEqual(await reopened.messages(), chat.message, 'Reroll rows survive process restart')
            assert.equal((await reopened.conversation()).rerollRecovery == null, true)
            await reopened.shown(carrier.chatId, carrier.data, { exactBody: true })
        })
        : await verifyJsRestart(current, manifest, snapshot, chat.message, carrier)
    if (!stop) {
        await current.candidatePage(carrier.chatId, '2/2')
        const pagerCandidates = structuredClone(carrier.responseVariants.candidates)
        // Leaving a candidate snapshots its projected row, whose chat ID is the shared carrier ID.
        pagerCandidates[1].messages[0].chatId = carrier.chatId
        for (const [direction, selectedIndex, page] of [[-1, 0, '1/2'], [1, 1, '2/2']]) {
            await current.selectCandidate(carrier.chatId, direction)
            const selectedId = carrier.responseVariants.candidates[selectedIndex].id
            const selected = await until(() => current.conversation(), value => value.message[index]
                ?.responseVariants?.selectedId === selectedId, 'candidate selection durably stored')
            const projected = rerollProjection(selected, before, index, selectedIndex)
            assert.deepEqual(projected.responseVariants.candidates, pagerCandidates)
            await current.shown(carrier.chatId, projected.data, { exactBody: true })
            await current.candidatePage(carrier.chatId, page)
            assert.equal(fixture.requestCount, 1, 'Selecting either stored candidate issues no POST')
        }
    }
    assert.equal(fixture.requestCount, 1, 'Restart never redispatches Reroll')
    const candidates = stop ? null : carrier.responseVariants.candidates.map(candidate =>
        candidate.messages.map(({ role, data }) => ({ role, data })))
    if (rerollOracle) assert.deepEqual(candidates, rerollOracle.candidates, 'Native and TypeScript store the same candidate texts')
    return { name, passed: true, request: request.json, requests: fixture.requestCount, ticket,
        heldIndex: held.rerollRecovery.startIndex, rows: chat.message, candidates, tracked, status,
        witness, snapshot, restartEvidence, restartVerified: true, aborted: fixture.abortedCount }
}

async function runContinueScenario({ name, driver, fixture, manifest, restart, continueOracle }) {
    const fallback = name === 'UNSUPPORTED-CONTINUE'
    const streaming = streamedContinue(name)
    const compatible = isCompatibleContinueScenario(name)
    const windowed = windowedContinue(name)
    const stop = name === 'CONTINUE-STOP' || name === 'CONTINUE-CUSTOM-STOP'
    const native = name.endsWith('-NATIVE') || stop
    const phase = stop ? 'cancelled' : 'completed'
    const before = await driver.messages()
    assert.deepEqual(before, continueSeedRows(name), 'Continue starts over the exact stored assistant and user rows')
    const original = before.at(-1)
    const content = continueFixture.reply
    const expectedText = stop ? original.data : continueFixture.output

    if (streaming) {
        const line = (text, done) => ({ model: 'synthetic-model', message: { role: 'assistant', content: text }, done })
        fixture.setStream([{ lines: [line(content, false)] }, { lines: [line('', true)], hold: native }])
    } else {
        fixture.setReply(compatible ? { kind: 'completion', content } : { content })
        fixture.hold()
    }
    await driver.begin()
    if (native && !stop) await driver.arm('terminal-proof')
    await driver.continueResponse()
    if (fallback) verifyUnsupportedReservation(await reservationOutcome(driver, 'Continue reservation outcome'), unsupportedRefusal, name)
    await fixture.waitForRequests(1)
    const [request] = fixture.requests
    let wire = null
    if (compatible) {
        wire = captureOpenAiWire(request, { ...driver.openAi, input: undefined, streaming: false })
        const instruction = '[Continue the last response]'
        const messages = request.json.messages
        const instructionIndex = messages.findIndex(message => message.role === 'system' && message.content.includes(instruction))
        assert.ok(instructionIndex >= 0, 'Custom API sends the Continue instruction')
        assert.equal(messages.reduce((count, message) => count + message.content.split(instruction).length - 1, 0), 1)
        assert.ok(messages.slice(instructionIndex + 1).some(message => message.role === 'assistant' && message.content === original.data),
            'The configured template places the Continue instruction before the existing answer')
    } else {
        assert.deepEqual([request.method, request.url, request.json.stream], ['POST', '/api/chat', streaming])
        assert.deepEqual(request.json.messages.filter(message => message.role !== 'system'), [
            ...(windowed ? [] : [{ role: 'assistant', content: fixtureData.character.firstMessage }]),
            ...continueFixture.messages.map(({ role, data }) => ({ role: role === 'char' ? 'assistant' : role, content: data })),
        ], 'The original assistant prefix follows exactly the visible turns in the primary request')
        assert.ok(!request.json.messages.some(message => message.content === '[Continue the last response]'),
            'Ollama Continue sends no extra instruction')
    }
    if (native && (!stop || compatible)) {
        assert.ok(continueOracle?.passed, 'The actual TypeScript Continue is the reference')
        assert.deepEqual(request.json, continueOracle.request, 'Native Continue matches the TypeScript provider JSON')
        if (compatible) assert.deepEqual(wire.headers, continueOracle.wire.headers, 'Custom API provider headers match TypeScript')
    }

    const ticket = native ? await driver.ticket() : null
    let issuedRevision = null
    if (ticket) {
        const issued = await until(() => driver.status(ticket), value => value.dispatch === 'issued', 'native Continue dispatch')
        assert.equal(issued.continuedMessageId, original.chatId)
        assert.equal(issued.streaming, streaming)
        if (streaming) assert.equal(issued.messageId, original.chatId)
        assert.equal(issued.output, 'none')
        issuedRevision = await driver.invoke('pds_read_revision')
    }
    if (streaming && native) {
        await until(() => fixture.heldStreamSteps, steps => steps[0] === 1, 'held Continue end frame')
        const [live] = await until(() => liveRows(driver, original.chatId), rows => rows[0]?.text === expectedText,
            'Continue shows the original prefix and streamed reply together')
        assert.equal(live.index, before.length - 1)
        assert.deepEqual(await driver.messages(), before, 'The live Continue keeps the stored row intact until completion')
        fixture.releaseStep(1)
    } else if (!streaming) {
        assert.deepEqual(await driver.messages(), before, 'The held provider leaves the original assistant row intact')
        if (stop) {
            await driver.stop()
            await until(() => fixture.abortedCount, count => count === 1, 'Stop closes the held Continue request')
        }
        fixture.release()
    }

    let receipt = null
    if (native && !stop) {
        const adoption = await driver.barrier('terminal-proof')
        try {
            const proof = adoption.events.find(event => event.command === 'native_generation_proof'
                && event.result?.at === 'completed')?.result
            receipt = proof?.receipts.output
            assert.ok(receipt, 'The product receives a durable Continue output receipt')
            assert.equal(receipt.outputHash, sha256(expectedText))
            assert.equal(receipt.receiptRevision, issuedRevision + 1)
            const committed = await driver.messages()
            assert.equal(committed.length, before.length)
            assert.deepEqual(committed.slice(0, -1), before.slice(0, -1))
            assert.equal(committed.at(-1).chatId, proof.outputMessageId)
            assert.equal(committed.at(-1).data, expectedText)
        } finally {
            await driver.resume()
        }
    }
    const status = native ? await driver.settled(ticket) : null
    if (status) {
        assert.equal(status.phase, phase)
        assert.equal(status.continuedMessageId, original.chatId)
        if (stop) {
            assert.equal(status.cancelDecision, 'user')
            assert.equal(status.output, 'none')
        } else {
            assert.equal(status.output, 'committed')
            assert.equal(status.committedRevision, receipt.receiptRevision)
        }
        assert.equal(await driver.invoke('pds_read_revision'), issuedRevision + Number(!stop),
            'The held Continue has one output revision on completion and zero on Stop')
    }
    await driver.idle()
    const witness = await until(() => driver.witness(), value => value.generationEnds.length > 0, 'one public Continue result')
    const rows = await until(() => driver.messages(), value => value.at(-1)?.data === expectedText, 'durable Continue result')
    const output = rows.at(-1)
    assert.equal(rows.length, before.length, 'Continue updates an existing row')
    assert.deepEqual(rows.slice(0, -1), before.slice(0, -1), 'Continue keeps the earlier user and assistant rows')
    if (stop) assert.deepEqual(rows, before, 'Held Stop keeps the original row exactly')
    else {
        assert.deepEqual([output.role, output.saying, output.futureMessage], [original.role, original.saying, original.futureMessage])
        if (streaming) {
            assert.equal(output.chatId, original.chatId, 'Streamed Continue keeps the original row ID')
            assert.equal(output.time, original.time)
            assert.deepEqual(output.generationInfo, original.generationInfo)
            if (native) assert.equal(output.chatId, status.messageId)
        } else {
            assert.notEqual(output.chatId, original.chatId, 'Buffered Continue replaces the old source ID in place')
            assert.equal(output.chatId, output.generationInfo.generationId)
            if (native) assert.equal(output.chatId, status.messageId)
        }
        if (continueOracle) {
            assert.deepEqual([output.role, output.data, output.futureMessage],
                [continueOracle.output.role, continueOracle.output.data, continueOracle.output.futureMessage],
                'Native Continue stores the same row content and retained fields as TypeScript')
            if (!streaming) {
                for (const field of ['inputTokens', 'outputTokens', 'maxContext', 'model']) {
                    assert.equal(output.generationInfo[field], continueOracle.output.generationInfo[field],
                        `Native Continue matches TypeScript generationInfo.${field}`)
                }
            }
        }
    }

    await driver.shown(output.chatId, expectedText, { exactBody: true })
    assert.equal(witness.generationEnds.length, 1)
    const [end] = witness.generationEnds
    assert.deepEqual([end.characterId, end.conversationId, end.reroll, end.status],
        [characterId, conversationId, false, stop ? 'aborted' : 'completed'])
    if (streaming && native) {
        assert.deepEqual(end.messageIds, [original.chatId])
    } else if (streaming) {
        assert.equal(end.messageIds.length, 2)
        assert.equal(end.messageIds[1], original.chatId)
    } else {
        assert.deepEqual(end.messageIds, [status?.messageId ?? output.chatId, original.chatId])
    }
    const snapshot = await driver.profile(true)
    if (native) {
        verifyNativeEvents(witness)
        const reservations = witness.events.filter(event => event.command === 'native_generation_reserve_ollama')
        assert.equal(reservations.length, 1)
        assert.equal(reservations[0].intentKind, 'continue')
        assert.equal(reservations[0].historyWindowMultiplier, windowed ? 2 : null)
        verifyTerminalWitness(witness, ticket, phase)
        assertNoJsProcessing(snapshot, manifest)
    } else {
        if (fallback) {
            verifyRefusedWitness(witness, unsupportedRefusal, name)
            assert.equal(witness.events.find(event => event.command === 'native_generation_reserve_ollama').intentKind, 'continue')
        } else assert.equal(witness.events.length, 0, 'The TypeScript control starts no native generation')
        verifyJsControl(snapshot, manifest, { historyLimit: windowed, requestOllama: !compatible })
    }
    if (windowed) {
        assert.equal(witness.conversationReads.complete, 0, 'Windowed Continue does not promote the complete chat')
        assert.ok(witness.conversationReads.windowed > 0 && witness.conversationReads.maxWindowRows <= viewportBudget,
            'Windowed Continue reads through bounded public pages')
    }
    assert.equal(fixture.requestCount, 1, 'Continue issues exactly one primary POST')
    const current = await restart(driver)
    const restartEvidence = native
        ? await verifyRestart(current, manifest, snapshot, async reopened => {
            assert.deepEqual(await reopened.messages(), rows, 'The exact continued row and earlier turns survive restart')
            await reopened.shown(output.chatId, expectedText, { exactBody: true })
            const proof = await reopened.invoke('native_generation_proof', { ticket, normalization: null })
            assert.equal(proof.at, phase)
            assert.equal(proof.outputMessageId, stop ? null : output.chatId)
            assert.deepEqual(proof.receipts.output, receipt, 'Restart sees the same output receipt')
        })
        : await verifyJsRestart(current, manifest, snapshot, rows, output, { historyLimit: windowed, requestOllama: !compatible })
    assert.equal(fixture.requestCount, 1, 'Restart never repeats the Continue POST')
    return { name, passed: true, request: request.json, ...(wire ? { wire } : {}), requests: fixture.requestCount, ticket, status,
        output, outputIndex: rows.length - 1, rows, receipt, witness, snapshot, restartEvidence, restartVerified: true }
}

export function verifyColdModuleImport(openedModules, module) {
    const { id, type, name, description, regex, updateBase } = coldModuleFixture
    assert.match(module.id, /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i)
    assert.deepEqual([module.type, module.name, module.description, module.regex, module.updateLineage],
        [type, name, description, regex, id])
    assert.ok(typeof module.updateBase === 'string' && module.updateBase.length > 0 && module.updateBase !== updateBase,
        'The imported module has a local update base')
    const start = openedModules.find(event => event.command === 'native_file_job_start')
    const jobId = start?.jobId
    assert.ok(jobId, 'The cold open starts a native module JSON job')
    assert.deepEqual(openedModules.filter(event => event.command !== 'opened_files_take' || event.count !== 0), [
        { command: 'opened_files_take', count: 1 },
        { command: 'import_intake_classify', kinds: ['module'] },
        { command: 'native_file_job_start', jobId, displayName: coldModuleFilename, kind: 'prepare-content-import', sourceType: 'desktopPath' },
        { command: 'native_file_job_prepared_content', jobId, casSessionId: jobId, format: 'module-json',
            location: 'module', assetCount: 0, mapping: 'mapped', moduleId: module.id, updateLineage: id },
        { command: 'asset_cas_job_seal_prepared_content', sessionId: jobId },
        { command: 'asset_cas_job_release', sessionId: jobId, outcome: 'committed' },
        { command: 'native_file_job_forget', jobId },
    ], 'One native preparation, seal and committed release belong to the same cold-open file')
}

async function runColdModuleScenario({ name, driver, fixture, restart }) {
    const modules = async current => (await current.rootFields('modules')).fields.modules
    const witness = await until(() => driver.witness(), value => value.openedModules.some(event =>
        event.command === 'native_file_job_forget'), 'cold-open native module import finalized')
    const imported = await until(() => modules(driver), value => Array.isArray(value) && value.length > 0,
        'cold-open module persisted')
    assert.equal(imported.length, 1)
    verifyColdModuleImport(witness.openedModules, imported[0])
    const snapshot = await driver.profile(true)
    assert.equal(snapshot.counts['send.entry']['allowed-webview'], 0, 'Cold module import never enters Send')
    assert.equal(executes(witness).length, 0, 'Cold module import never executes native generation')

    const reopened = await restart(driver)
    await reopened.begin({ captureOpenedModule: true })
    await reopened.startApp()
    const restartWitness = await until(() => reopened.witness(), value => value.openedModules.some(event =>
        event.command === 'opened_files_take'), 'reopened app drains launch files')
    assert.ok(restartWitness.openedModules.every(event => event.command === 'opened_files_take' && event.count === 0),
        'Reopening without argv leaves no module import work')
    assert.deepEqual(await modules(reopened), imported, 'Restart retains the same single module and local identity')
    const restartSnapshot = await reopened.profile(true)
    assert.equal(restartSnapshot.counts['send.entry']['allowed-webview'], 0, 'Module reopen never enters Send')
    assert.equal(executes(restartWitness).length, 0)
    assert.equal(fixture.requestCount, 0, 'The file import never sends an Ollama request')
    return { name, passed: true, requests: 0, module: imported[0], witness, snapshot, restartWitness, restartSnapshot,
        restartVerified: true }
}

async function runAutoContinueScenario({ name, driver, fixture, manifest, restart, autoContinueOracle }) {
    const native = name !== 'AUTO-CONTINUE-JS'
    const stop = name === 'AUTO-CONTINUE-STOP'
    const { replies, input, combinedReplyTokens } = autoContinueFixture
    const roundCount = stop ? 2 : replies.length
    const texts = replies.map((_, index) => replies.slice(0, index + 1).join(''))
    const before = await driver.messages()
    const other = await driver.messages('conversation-other')
    assert.deepEqual(before, autoContinueFixture.messages)
    if (native) assert.ok(autoContinueOracle?.passed, 'The real TypeScript Send precedes the native scenario')

    const requestBodies = []
    const heldRows = []
    const issued = []
    const reservations = witness => witness.events.filter(event => event.command === 'native_generation_reserve_ollama')
    fixture.hold()
    await driver.begin({ captureNotifications: true })
    await driver.send(false, input)
    for (let index = 0; index < roundCount; index++) {
        await fixture.waitForRequests(index + 1)
        assert.equal(fixture.heldCount, 1, 'Exactly one buffered request is held')
        const request = fixture.requests[index]
        assert.deepEqual([request.method, request.url, request.json.stream], ['POST', '/api/chat', false])
        requestBodies.push(request.json)
        if (native) assert.deepEqual(request.json, autoContinueOracle.requestBodies[index], `Ollama wire for round ${index + 1}`)

        const witness = native ? await until(() => driver.witness(), value => reservations(value)[index]?.result?.ticket,
            `Auto Continue ticket ${index + 1}`) : await driver.witness()
        assert.deepEqual(witness.notifications, [], 'No completion notification during an issued round')
        assert.deepEqual(witness.generationEnds, [], 'No public completion event between rounds')
        const rows = await driver.messages()
        assert.deepEqual(rows.slice(0, before.length), before)
        if (index > 0) {
            assert.equal(rows.length, before.length + 2, 'The preceding round and new user message are already durable')
            assert.deepEqual([rows.at(-2).role, rows.at(-2).data], ['user', input])
            assert.equal(rows.at(-1).data, texts[index - 1], 'Follow-up starts from the committed previous reply')
            await driver.shown(rows.at(-1).chatId, texts[index - 1], { exactBody: true })
        }
        heldRows.push(rows)

        if (native) {
            const reservation = reservations(witness)[index]
            assert.equal(reservation.intentKind, index ? 'continue' : 'ordinary')
            const ticket = reservation.result.ticket
            const status = await until(() => driver.status(ticket), value => value.dispatch === 'issued', 'native round dispatch')
            assert.deepEqual([status.characterId, status.conversationId, status.output], [characterId, conversationId, 'none'])
            if (index > 0) {
                const carry = combinedReplyTokens.slice(0, index).reduce((sum, count) => sum + count, 0)
                assert.deepEqual(reservation.autoContinue, { usedContinueTokens: carry, parentTicket: issued[index - 1].ticket })
                assert.equal(status.continuedMessageId, rows.at(-1).chatId)
                assert.equal(status.continuedMessageId, issued[index - 1].messageId)
            }
            issued.push({ ticket, messageId: status.messageId, revision: await driver.invoke('pds_read_revision') })
        }

        if (stop && index === 1) {
            await driver.stop()
            await until(() => fixture.abortedCount, count => count === 1, 'Stop closes the held follow-up')
            fixture.release()
        } else {
            fixture.setReply({ content: replies[index] })
            fixture.release()
            fixture.hold()
        }
    }

    await driver.idle()
    const witness = await until(() => driver.witness(), value => value.generationEnds.length > 0, 'one Auto Continue completion event')
    const rows = await driver.messages()
    const output = rows.at(-1)
    const expected = stop ? texts[0] : texts.at(-1)
    assert.equal(rows.length, before.length + 2)
    assert.deepEqual(rows.slice(0, before.length), before)
    assert.deepEqual([rows.at(-2).role, rows.at(-2).data], ['user', input])
    assert.deepEqual([output.role, output.data, output.chatId], ['char', expected, output.generationInfo.generationId])
    assert.deepEqual(await driver.messages('conversation-other'), other, 'All rounds retain their original conversation target')
    if (stop) assert.deepEqual(rows, heldRows[1], 'Held Stop retains the exact previously committed reply')
    await driver.shown(output.chatId, expected, { exactBody: true })

    const expectedMessageIds = native ? issued.map(round => round.messageId)
        : [...heldRows.slice(1).map(previous => previous.at(-1).chatId), output.chatId]
    assert.equal(new Set(expectedMessageIds).size, roundCount, 'Every buffered round has a distinct generation ID')
    assert.deepEqual(witness.generationEnds, [{ characterId, conversationId, reroll: false,
        status: stop ? 'aborted' : 'completed', messageIds: expectedMessageIds }])
    assert.deepEqual(witness.notifications, stop ? [] : [{ body: expected }])
    const snapshot = await driver.profile(true)
    const proofs = []
    if (native) {
        assert.equal(reservations(witness).length, roundCount)
        assert.equal(executes(witness).length, roundCount)
        assertNoJsProcessing(snapshot, manifest)
        for (const [index, round] of issued.entries()) {
            assert.ok(executes(witness).some(event => event.state === 'resolved' && sameTicket(event.result?.ticket, round.ticket)))
            const cancelled = stop && index === 1
            const phase = cancelled ? 'cancelled' : 'completed'
            verifyTerminalWitness(witness, round.ticket, phase, { requireStatus: false })
            const proof = witness.events.find(event => event.command === 'native_generation_proof'
                && event.result?.at === phase && sameTicket(event.result?.ticket, round.ticket)).result
            assert.equal(proof.outputMessageId, cancelled ? null : round.messageId)
            if (cancelled) {
                assert.equal(proof.receipts.output, null)
                assert.equal(await driver.invoke('pds_read_revision'), round.revision, 'Stop adds no output revision')
            } else {
                assert.equal(proof.receipts.output.outputHash, sha256(texts[index]))
                assert.equal(proof.receipts.output.receiptRevision, round.revision + 1)
            }
            proofs.push(proof)
        }
        assert.equal(output.chatId, issued[stop ? 0 : issued.length - 1].messageId)
    } else {
        assert.equal(witness.events.length, 0)
        verifyJsControl(snapshot, manifest)
    }
    assert.equal(fixture.requestCount, roundCount)
    const current = await restart(driver)
    const restartEvidence = native ? await verifyRestart(current, manifest, snapshot, async reopened => {
        assert.deepEqual(await reopened.messages(), rows)
        assert.deepEqual(await reopened.messages('conversation-other'), other)
        await reopened.shown(output.chatId, expected, { exactBody: true })
        const terminal = issued.at(-1)
        const proof = await reopened.invoke('native_generation_proof', { ticket: terminal.ticket, normalization: null })
        assert.deepEqual(proof.receipts.output, proofs.at(-1).receipts.output)
    }) : await verifyJsRestart(current, manifest, snapshot, rows, output, { historyLimit: false })
    assert.deepEqual(restartEvidence.witness.notifications, [])
    assert.deepEqual(restartEvidence.witness.generationEnds, [])
    assert.equal(fixture.requestCount, roundCount, 'Restart never dispatches another round')
    return { name, passed: true, requestBodies, requests: roundCount, issued, proofs, rows, witness, snapshot,
        restartEvidence, restartVerified: true }
}

async function postPoFile(driver) {
    await driver.click('.button-icon-send + button')
    await until(() => driver.evaluate(`(() => {
        const label = [...document.querySelectorAll('span')].find(item =>
            item.textContent === 'Post File' && item.getClientRects().length)
        if (!label) return false
        label.click()
        return true
    })()`), Boolean, 'Post File action')
}

async function runBatchScenario({ name, driver, fixture, manifest, restart, poFile }) {
    const inputs = ['First synthetic batch input.', 'Second synthetic batch input.']
    const [firstInput, secondInput] = poFile ? inputs : ['"' + inputs[0], inputs[1] + '"']
    const replies = ['First synthetic batch reply.', 'Second synthetic batch reply.']
    const poEntries = inputs.map((input, index) => `msgid "${input}"\nmsgstr ""\n"${replies[index]}"\n\n`)
    const poEnding = '# End of synthetic translation\n'
    const turns = [['user', firstInput], ['char', replies[0]], ['user', secondInput], ['char', replies[1]]]
    const transcript = (rows, start) => rows.slice(start).map(({ role, data }) => [role, data])
    const reservations = witness => witness.events.filter(event => event.command === 'native_generation_reserve_ollama')
    const before = await driver.messages()
    const other = await driver.messages('conversation-other')
    const tickets = []
    fixture.hold()
    await driver.begin()
    if (poFile) {
        const source = inputs.map(input => `msgid "${input}"\nmsgstr "Old synthetic translation"\n\n`).join('') + poEnding.trimEnd()
        await Promise.all([poFile.select(source), postPoFile(driver)])
    } else {
        await driver.send(false, `/multisend ${firstInput}|||${secondInput}`)
    }
    for (const [index, content] of replies.entries()) {
        await fixture.waitForRequests(index + 1)
        assert.equal(fixture.requestCount, index + 1, 'One POST per submitted input')
        assert.equal(fixture.heldCount, 1, 'The two requests do not overlap')
        if (poFile && index === 1) assert.equal(poFile.read(), poEntries[0], 'The first translation is saved before the second request')
        const witness = await until(() => driver.witness(), value => reservations(value)[index]?.state === 'resolved',
            `multisend round ${index + 1} reservation`)
        const reservation = reservations(witness)[index]
        assert.equal(reservation.intentKind, 'ordinary')
        assert.ok(reservation.result?.ticket, 'Each input reserves native generation')
        tickets.push(reservation.result.ticket)

        const submitted = turns.slice(0, index * 2 + 1)
        const { method, url, json } = fixture.requests[index]
        assert.deepEqual([method, url, json.stream], ['POST', '/api/chat', false])
        const history = [['char', fixtureData.character.firstMessage], ...transcript(before, 0), ...submitted]
        assert.deepEqual(json.messages.filter(message => message.role !== 'system').map(({ role, content }) => [role, content]),
            history.map(([role, data]) => [role === 'char' ? 'assistant' : role, data]),
            'Each provider request contains the exact stored conversation up to its own input')
        assert.equal(json.messages.filter(message => message.role === 'system' && message.content === fixtureData.conversation.note).length,
            1, 'The provider request retains one synthetic author note')
        assert.deepEqual(transcript(await driver.messages(), before.length), submitted)
        fixture.setReply({ content })
        fixture.release()
        if (index === 0) fixture.hold()
    }

    await driver.idle()
    const witness = await driver.witness()
    assert.equal(reservations(witness).length, 2)
    assert.deepEqual(executes(witness).map(event => [event.state, event.result?.ticket]),
        tickets.map(ticket => ['resolved', ticket]))
    assert.ok(!sameTicket(tickets[0], tickets[1]), 'Each input has its own native ticket')
    const rows = await driver.messages()
    assert.deepEqual(rows.slice(0, before.length), before)
    assert.deepEqual(transcript(rows, before.length), turns)
    assert.deepEqual(await driver.messages('conversation-other'), other, 'Only the owning conversation changes')
    for (const [index, ticket] of tickets.entries()) {
        verifyTerminalWitness(witness, ticket, 'completed', { requireStatus: false })
        const proof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
        assert.equal(proof.outputMessageId, rows[before.length + 2 * index + 1].chatId)
        assert.equal(proof.receipts.output.outputHash, sha256(replies[index]))
    }
    const translated = poFile ? await until(poFile.read, value => value === poEntries.join('') + poEnding,
        'PO file contains both saved translations and the trailing comment') : null
    if (!poFile) assert.equal(await driver.evaluate("document.querySelector('textarea.text-input-area')?.value"), '',
        'The completed command clears the submitted composer')
    const output = rows.at(-1)
    await driver.shown(output.chatId, output.data, { exactBody: true })
    const snapshot = await driver.profile(true)
    assertNoJsProcessing(snapshot, manifest)
    const restartEvidence = await verifyRestart(await restart(driver), manifest, snapshot, async reopened => {
        assert.deepEqual(await reopened.messages(), rows)
        assert.deepEqual(await reopened.messages('conversation-other'), other)
        await reopened.shown(output.chatId, output.data, { exactBody: true })
    })
    if (poFile) assert.equal(poFile.read(), translated)
    assert.equal(fixture.requestCount, 2, 'Reopening never sends either input again')
    return { name, passed: true, requests: fixture.requestCount, tickets, rows, witness, snapshot, restartEvidence,
        restartVerified: true, ...(poFile ? { translated } : {}) }
}

async function runChatsExport({ name, driver, fixture, exportFile, restart }) {
    assert.ok(exportFile, 'Chat export requires the owned Save dialog and output path')
    const { database, exported } = driver.allChatsGolden
    const [character] = database.characters
    const single = name !== allChatsExportScenario
    const txt = name === singleChatTxtScenario
    const targetIndex = 0
    const target = single ? exported.data[targetIndex] : null
    const expected = txt ? null : single
        ? { type: 'risuChat', ver: 2, data: target, folders: character.chatFolders.filter(folder => folder.id === target.folderId) }
        : exported
    const requestKind = txt ? 'export-chat-txt' : single ? 'export-chat' : 'export-all-chats'
    const formatLabel = txt ? 'Export as TXT' : 'Export as JSON'
    const assertSelection = async current => {
        const { value } = await current.invoke('pds_read_character', { id: character.chaId })
        const { items } = await current.invoke('pds_query_conversations',
            { query: { characterId: character.chaId, order: 'configured', limit: 20 } })
        assert.equal(items[value.chatPage]?.id, character.chats[character.chatPage].id)
        await until(() => current.evaluate(`!!document.querySelector('button[data-risu-chat-idx="${character.chatPage}"].bg-selected')`),
            Boolean, 'previous selected chat in the sidebar')
    }
    await driver.openSidebar()
    if (single) {
        assert.ok(restart)
        assert.notEqual(targetIndex, character.chatPage, 'Choose a chat other than the active chat')
        await assertSelection(driver)
    }
    await driver.begin({ captureAllChatsExport: true })
    const clickExport = async () => {
        if (!single) return driver.click('.risu-chat-list + div button:has(svg.lucide-download)')
        await driver.click(`button[data-risu-chat-idx="${targetIndex}"] [role="button"]:has(svg.lucide-download)`)
        await until(() => driver.evaluate(`(() => {
            const choices = [...document.querySelectorAll('.z-modal button')].filter(button =>
                button.getClientRects().length && button.textContent.trim() === ${q(formatLabel)})
            if (choices.length !== 1) return false
            choices[0].click()
            return true
        })()`), Boolean, 'single chat export format choice')
    }
    await Promise.all([exportFile.save(), clickExport()])
    const witnessed = await until(() => driver.witness(), value => value.allChatsExports.some(job => job.terminal),
        'managed all-chats export terminal status')
    assert.equal(witnessed.allChatsExports.length, 1)
    const [job] = witnessed.allChatsExports
    assert.equal(job.terminal.state, 'succeeded', job.terminal.errorCode)
    assert.equal(job.requestKind, requestKind)
    assert.equal(job.characterId, character.chaId)
    assert.equal(job.conversationId, target?.id)
    assert.ok(Number.isSafeInteger(job.expectedRevision) && job.expectedRevision > 0)
    const requestKeys = ['characterId', 'destination', 'expectedRevision', 'kind']
    if (single) requestKeys.push('conversationId')
    if (txt) {
        requestKeys.push('userName')
        assert.equal(job.userName, txtActivePersona.name, 'TXT uses the active chat’s bound persona name')
    }
    assert.deepEqual(job.keys, requestKeys.sort())
    const bytes = exportFile.read()
    const hash = sha256(bytes)
    assert.deepEqual(job.terminal, {
        state: 'succeeded', kind: 'export-all-chats', revision: job.expectedRevision, sourceBytes: bytes.length,
        sourceSha256: hash, characterCount: 1, presetCount: 0, hasHandoff: false,
    })
    if (txt) assert.deepEqual(bytes, singleChatTxtBytes, 'The saved UTF-8 transcript preserves speakers and raw line breaks')
    else assert.deepEqual(JSON.parse(bytes.toString('utf8')), expected, 'The saved v2 document preserves the full ordered export')
    await until(() => driver.evaluate(`[...document.querySelectorAll('.z-modal')].some(element =>
        element.getClientRects().length && element.textContent.includes(${q(languageEnglish.successExport)}))`),
    Boolean, 'product all-chats export success alert')
    const witness = await driver.witness()
    assert.equal(witness.allChatsExports.length, 1)
    assert.equal(witness.conversationReads.complete, 0, 'Export does not load complete conversations into the WebView')
    assert.equal(witness.conversationReads.windowed, 0, 'Export does not page conversation bodies through the WebView')
    assert.deepEqual(witness.events, [])
    if (single) {
        await assertSelection(driver)
        const reopened = await restart()
        await reopened.startApp({ selectedCharacterId: character.chaId })
        await reopened.openSidebar()
        await assertSelection(reopened)
    }
    assert.equal(fixture.requestCount, 0)
    return { name, passed: true, requests: 0, job, exported: { bytes: bytes.length, hash,
        chats: single ? 1 : exported.data.length, ...(expected ? { folders: expected.folders.length } : {}) },
        conversationReads: witness.conversationReads,
        ...(single ? { restartVerified: true } : {}) }
}

async function readAllChatsImportState(driver) {
    const { items } = await driver.invoke('pds_query_conversations',
        { query: { characterId, order: 'configured', limit: 20 } })
    const { value } = await driver.invoke('pds_read_character', { id: characterId })
    return { folders: value.chatFolders, selected: items[value.chatPage].id, chats: await Promise.all(
        items.map(item => driver.conversation(item.id))) }
}

async function runDuplicateChat({ name, driver, fixture, restart }) {
    const before = await readAllChatsImportState(driver)
    const library = await driver.invoke('pds_read_library_identity')
    const sourceIndex = before.chats.findIndex(chat => chat.id === duplicateSourceId)
    const source = before.chats[sourceIndex]
    assert.equal(source.message.length, duplicateRowCount)
    assert.notEqual(before.selected, source.id)
    await driver.openSidebar()
    await driver.begin({ duplicateChatSource: source.id })
    await driver.click(`button[data-risu-chat-idx="${sourceIndex}"] [role="button"]:has(svg.lucide-menu)`)
    await until(() => driver.evaluate(`(() => {
        const choices = [...document.querySelectorAll('.z-modal button')].filter(button =>
            button.getClientRects().length && button.textContent.trim() === ${q(languageEnglish.createCopy)})
        if (choices.length !== 1) return false
        choices[0].click()
        return true
    })()`), Boolean, 'create a copy from the inactive row menu')
    const completed = await until(() => driver.witness(), value => value.chatDuplicates.some(attempt => attempt.result),
        'native duplicate receipt')
    assert.equal(completed.chatDuplicates.length, 1)
    const [job] = completed.chatDuplicates
    const { conversationId: copyId, revision } = job.result
    assert.equal(job.characterId, characterId)
    assert.equal(job.conversationId, source.id)
    assert.equal(job.expectedLibraryIdentity, library)
    assert.ok(Number.isSafeInteger(job.expectedRevision) && revision > job.expectedRevision)
    assert.ok(copyId && copyId === job.requestId && !before.chats.some(chat => chat.id === copyId))
    const showCopy = current => current.shown(source.message.at(-1).chatId, source.message.at(-1).data, { exactBody: true })
    await showCopy(driver)
    await until(async () => {
        const { value } = await driver.invoke('pds_read_character', { id: characterId })
        const { items } = await driver.invoke('pds_query_conversations',
            { query: { characterId, order: 'configured', limit: 20 } })
        return items[value.chatPage]?.id
    }, selected => selected === copyId, 'durable copy selection')
    const witness = await driver.witness()
    assert.equal(witness.chatDuplicates.length, 1)
    assert.equal(witness.duplicateSourceBodyReads, 0, 'The WebView never loads bodies from the inactive source')
    const reads = witness.duplicateDestinationReads
    assert.equal(reads.complete, 0, 'Opening the windowed copy never loads its full conversation into WebView')
    assert.ok(reads.windowed > 0 && reads.maxWindowRows > 0 && reads.maxWindowRows <= viewportBudget,
        'The newly selected copy uses bounded viewport pages')
    assert.deepEqual(witness.events, [])
    const expected = {
        folders: before.folders, selected: copyId,
        chats: [{ ...source, id: copyId, name: duplicateSourceName + ' (Copy 2)' }, ...before.chats],
    }
    assert.deepEqual(await readAllChatsImportState(driver), expected)
    const reopened = await restart()
    await reopened.startApp()
    await showCopy(reopened)
    assert.deepEqual(await readAllChatsImportState(reopened), expected)
    assert.equal(fixture.requestCount, 0)
    return { name, passed: true, requests: 0, job, copiedRows: source.message.length, selected: copyId,
        duplicateSourceBodyReads: witness.duplicateSourceBodyReads, duplicateDestinationReads: reads, restartVerified: true }
}

async function runChatsImport({ name, driver, fixture, importFile, restart }) {
    assert.ok(importFile && restart, 'Chat import requires the owned Open dialog and a reopen')
    const exported = driver.allChatsGolden.exported
    const [first] = exported.data
    const document = name === singleChatImportScenario
        ? { type: 'risuChat', ver: 2, data: first, folders: exported.folders.filter(folder => folder.id === first.folderId) }
        : exported
    const expectedChats = Array.isArray(document.data) ? document.data : [document.data]
    const bytes = Buffer.from(q(document))
    const before = await readAllChatsImportState(driver)
    const generation = await driver.invoke('pds_read_library_identity')
    const selectedRow = before.chats.find(chat => chat.id === before.selected).message.at(-1)
    await driver.openSidebar()
    await driver.begin({ allChatsImportFilename: importFile.filename })
    await driver.evaluate(`(() => {
        const original = FileReader.prototype.readAsArrayBuffer
        let reads = 0
        FileReader.prototype.readAsArrayBuffer = function(file) {
            if (file?.name === ${q(importFile.filename)}) reads++
            return original.call(this, file)
        }
        globalThis.__risunestRestoreImportReads = () => {
            FileReader.prototype.readAsArrayBuffer = original
            delete globalThis.__risunestRestoreImportReads
            return reads
        }
    })()`)
    let rendererFileReads
    try {
        await Promise.all([importFile.select(bytes), driver.click('.risu-chat-list + div button:has(svg.lucide-hard-drive-upload)')])
        await until(() => driver.evaluate(`[...window.document.querySelectorAll('.z-modal')].some(element =>
            element.getClientRects().length && element.textContent.includes(${q(languageEnglish.successImport)}))`),
        Boolean, 'product chat import success alert')
    } finally {
        rendererFileReads = await driver.evaluate('globalThis.__risunestRestoreImportReads()')
    }
    const witness = await driver.witness()
    assert.equal(rendererFileReads, 0, 'The canonical source was not read through FileReader')
    assert.equal(witness.allChatsPluginReads, 0, 'The canonical source was not read through the filesystem plugin')
    assert.equal(witness.allChatsSourceReads, 0, 'The canonical source did not take the compatibility byte handoff')
    assert.deepEqual(witness.events, [])
    assert.equal(witness.allChatsImports.length, 1)
    const [job] = witness.allChatsImports
    assert.equal(job.characterId, characterId)
    assert.equal(job.sourceType, 'desktopPath')
    assert.deepEqual(job.sourceKeys, ['path', 'type'])
    assert.deepEqual(job.keys, ['characterId', 'expectedGeneration', 'expectedRevision', 'jobId', 'kind', 'source'])
    assert.ok(Number.isSafeInteger(job.expectedRevision) && job.expectedRevision > 0)
    assert.ok(generation && job.expectedGeneration === generation)
    assert.ok(job.jobId && job.jobId === job.requestedJobId)
    assert.equal(job.finalizations.length, 1, 'The staged canonical source receives exactly one activation grant')
    const [grant] = job.finalizations
    assert.equal(grant.afterStaging, true)
    assert.equal(grant.outcome, 'requested')
    assert.equal(grant.expectedRevision, job.expectedRevision, 'The activation grant still owns the staged revision')
    assert.equal(job.terminal?.state, 'succeeded', job.terminal?.errorCode)
    assert.equal(job.terminal.kind, 'import-all-chats')
    assert.equal(job.terminal.characterCount, 1)
    assert.equal(job.terminal.afterGrant, true)
    assert.ok(job.terminal.revision > grant.expectedRevision)
    assert.equal(job.terminal.sourceBytes, bytes.length)
    assert.equal(job.terminal.sourceSha256, sha256(bytes))
    assert.ok(!job.terminal.warningCodes.includes('all-chats-compatibility'))
    const after = await readAllChatsImportState(driver)
    const newChats = after.chats.slice(0, expectedChats.length)
    const newFolders = after.folders.slice(before.folders.length)
    assert.equal(after.selected, before.selected)
    assert.deepEqual(after.chats.slice(expectedChats.length), before.chats)
    assert.deepEqual(after.folders.slice(0, before.folders.length), before.folders)
    assert.equal(newFolders.length, document.folders.length)
    assert.ok(newFolders.every(folder => typeof folder.id === 'string' && folder.id.length > 0))
    assert.equal(new Set(after.folders.map(folder => folder.id)).size, after.folders.length)
    assert.notEqual(newFolders[0].id, document.folders[0].id, 'A colliding folder ID is remapped')
    if (document.folders.length > 1) assert.equal(newFolders[1].id, document.folders[1].id, 'A noncolliding folder ID is kept')
    assert.deepEqual(newFolders, document.folders.map((folder, index) => ({ ...folder, id: newFolders[index].id })))
    assert.equal(new Set(after.chats.map(chat => chat.id)).size, after.chats.length)
    assert.ok(newChats.every((chat, index) => chat.id && chat.id !== expectedChats[index].id))
    const folderIds = new Map(document.folders.map((folder, index) => [folder.id, newFolders[index].id]))
    assert.deepEqual(newChats, expectedChats.map((chat, index) => ({
        ...chat, id: newChats[index].id, ...(chat.folderId ? { folderId: folderIds.get(chat.folderId) } : {}),
    })))
    await driver.shown(selectedRow.chatId, selectedRow.data, { exactBody: true })
    const reopened = await restart()
    await reopened.startApp()
    assert.deepEqual(await readAllChatsImportState(reopened), after, 'The full imported list and original selection survive reopen')
    await reopened.shown(selectedRow.chatId, selectedRow.data, { exactBody: true })
    assert.equal(fixture.requestCount, 0)
    return { name, passed: true, requests: 0, restartVerified: true, job, importedChats: newChats.length,
        importedFolders: newFolders.length, retainedSelection: after.selected, rendererFileReads,
        allChatsSourceReads: witness.allChatsSourceReads, allChatsPluginReads: witness.allChatsPluginReads }
}

/** The composer text an `editinput` script rewrites is stored by the native input stage, and the native Send reads it. */
async function runInputScenario({ name, driver, fixture, manifest, restart }) {
    // The input stage and its trigger mode run natively, like every other processing entry of the Send.
    const nativeModes = ['editinput', 'input']
    // A submit before the plugin settles leaves the input stage to TypeScript.
    await waitForSyntheticPlugin(driver, { editInput: 1 })
    fixture.setReply({ content: reply })
    fixture.hold()
    await driver.begin()
    await driver.send()
    const ticket = await driver.ticket()
    await fixture.waitForRequests(1)
    await until(() => driver.status(ticket), value => value.dispatch === 'issued', 'Input Issued')
    assertNoJsProcessing(await driver.profile(), manifest, { nativeModes })
    fixture.release()
    const status = await driver.settled(ticket)
    assert.equal(status.phase, 'completed')
    assert.equal(status.output, 'committed')
    await driver.idle()
    assert.deepEqual(await driver.errorDialogs(), [], 'The native input stage shows no error dialog')
    const witness = await driver.witness()
    verifyNativeEvents(witness)
    verifyTerminalWitness(witness, ticket, 'completed')
    assert.deepEqual(witness.inputCalls.map(call => [call.text, call.historyWindow, call.state, call.reply?.kind]),
        [[input, null, 'resolved', 'committed'], [input, null, 'resolved', 'chained'], [input + inputSuffix, null, 'resolved', 'committed']],
        'The native input stage commits trigger edits, calls the plugin handler, then commits the processed row')
    assert.deepEqual(witness.pluginCalls, { count: 1, delivered: [{ id: '1', kind: 'script', mode: 'editinput' }] },
        'One native host call serves the editinput handler')
    const snapshot = await driver.profile(true)
    assertNoJsProcessing(snapshot, manifest, { nativeModes })
    const [request] = fixture.requests
    assert.ok(request.json.messages.some(message => message.content.includes(processedInput)), 'The provider request carries the processed input')
    assert.ok(!request.json.messages.some(message => message.content.includes(input)), 'The provider request omits the raw composer text')
    const rows = await driver.messages()
    assert.equal(rows.length, 2 + 2)
    const [composer, output] = rows.slice(-2)
    assert.deepEqual([composer.role, composer.data, typeof composer.chatId, typeof composer.time], ['user', processedInput, 'string', 'number'],
        'The stored composer row is the native input stage output')
    assert.deepEqual([output.role, output.data, output.chatId], ['char', reply, status.messageId])
    await driver.shown(status.messageId, reply)
    assert.equal(fixture.requestCount, 1)
    const restarted = await restart(driver)
    const restartEvidence = await verifyRestart(restarted, manifest, snapshot, async current => {
        assert.deepEqual(await current.messages(), rows, 'Full ordered rows survive actual app restart')
    })
    assert.equal(fixture.requestCount, 1, 'Restart never redispatches')
    return { name, passed: true, requests: fixture.requestCount, ticket, status, witness, snapshot, rows, restartEvidence, restartVerified: true }
}

export async function runScenario({ name, driver, fixture, manifest, restart, crash, crashProcess, nativeControl = null, pluginOracle, heap, openAiOracle, anthropicOracle, historyOracle, memoryOracle, rerollOracle, continueOracle, autoContinueOracle, checkpoint, poFile, exportFile, importFile }) {
    assert.ok(scenarios.includes(name))
    if (nativeControl) assert.ok(nativeEntryScenarios.includes(name))
    else assert.ok(!Object.hasOwn(nativeGateCases, name), 'Native gates require the explicit test executable')
    if (name === unsupportedRunScenario) return runUnsupportedRun({ name, driver, fixture, manifest, restart })
    if (Object.hasOwn(streamScenarios, name)) return runStreamScenario({ name, driver, fixture, manifest, restart, crash, crashProcess, checkpoint })
    if (name === miniLmUnavailableScenario) return runUnavailableMiniLm({ name, driver, fixture, manifest, restart })
    if (isEmbeddingMemoryScenario(name)) return runEmbeddingMemoryScenario({ name, driver, fixture, manifest, restart, memoryOracle })
    if (Object.hasOwn(memoryScenarios, name)) return runMemoryScenario({ name, driver, fixture, manifest, restart, memoryOracle })
    if (name === 'ANTHROPIC-DEFAULT-RESERVE' || Object.hasOwn(directReservationModels, name)) {
        return runDirectReservation({ name, driver, fixture, manifest })
    }
    if (isOpenAiStreamScenario(name)) return runOpenAiStreamScenario({ name, driver, fixture, manifest, restart, openAiOracle, checkpoint })
    if (isOpenAiScenario(name)) return runOpenAiScenario({ name, driver, fixture, manifest, restart, openAiOracle })
    if (isAnthropicStreamScenario(name)) return runAnthropicStreamScenario({ name, driver, fixture, manifest, restart, anthropicOracle, checkpoint })
    if (isAnthropicScenario(name)) return runAnthropicScenario({ name, driver, fixture, manifest, restart, anthropicOracle })
    if (hasHistoryLimit(name)) return runHistoryComparison({
        name, driver, fixture, manifest, native: !isJsControl(name), historyLimit: true, restart, historyOracle,
    })
    if (name === 'LORE' || name === 'MODULE' || name === 'LORE-MODULE') return runLoreScenario({ name, driver, fixture, manifest, restart })
    if (Object.hasOwn(triggerScenarios, name)) return runTriggerScenario({ name, driver, fixture, manifest, restart })
    if (pluginOracleScenarios.includes(name)) return runPluginScenario({ name, driver, fixture, manifest, pluginOracle })
    if (providerScenarios.includes(name)) return runPluginProvider({ name, driver, fixture, manifest })
    if (name === 'PLUG-AFTER') return runPluginAfterRequest({ name, driver, fixture, manifest })
    if (Object.hasOwn(pluginRoundTripScenarios, name)) return runPluginRoundTrip({ name, driver, fixture, manifest, crash, heap })
    if (rerollScenarios.includes(name)) return runRerollScenario({ name, driver, fixture, manifest, restart, rerollOracle })
    if (name === 'REROLL-AUTO-CONTINUE') {
        return runRerollAutoContinueScenario({ name, driver, fixture, manifest, restart, until, verifyRestart, verifyTerminalWitness })
    }
    if (continueScenarios.includes(name)) return runContinueScenario({ name, driver, fixture, manifest, restart, continueOracle })
    if (autoContinueScenarios.includes(name)) return runAutoContinueScenario({ name, driver, fixture, manifest, restart, autoContinueOracle })
    if (name === 'MULTISEND-NATIVE' || name === poScenario) {
        if (name === poScenario) assert.ok(poFile, 'PO requires an owned Save dialog and output path')
        return runBatchScenario({ name, driver, fixture, manifest, restart, poFile })
    }
    if (chatExportScenarios.includes(name)) return runChatsExport({ name, driver, fixture, exportFile, restart })
    if (chatImportScenarios.includes(name)) return runChatsImport({ name, driver, fixture, importFile, restart })
    if (name === duplicateChatScenario) return runDuplicateChat({ name, driver, fixture, restart })
    if (name === coldModuleScenario) return runColdModuleScenario({ name, driver, fixture, restart })
    if (name === inputScenario) return runInputScenario({ name, driver, fixture, manifest, restart })
    const nativeGate = nativeControl ? nativeGateCases[name] ?? 'none' : null
    const response = driver.response
    fixture.setReply({ content: response?.content ?? reply })
    if (response?.scriptstate) await verifyResponseVariables(driver, response.scriptstate.before, !response.seed)
    const arrayCase = outputData.cases.find(value => value.id === 'array-coercion')
    assert.ok(arrayCase, 'Policy-A fixture must exist')
    if (name === 'PERR-HTTP') fixture.setReply({ status: 500, body: { error: 'Synthetic provider failure' } })
    if (name === 'PERR-A') fixture.setReply({ body: { message: { role: 'assistant', content: arrayCase.content }, done: true } })
    if (name === 'PERR-JSON') fixture.setReply({ body: '{"message":' })
    if (name === 'PERR-NUMBER') {
        const numberCase = outputData.cases.find(value => value.id === 'number-without-thinking')
        assert.ok(numberCase, 'Numeric transform fixture must exist')
        fixture.setReply({ body: { message: { role: 'assistant', content: numberCase.content }, done: true } })
    }
    if (name === 'CANA-BODY') fixture.holdBody(32)
    else if (!isJsControl(name) && !['UNSUPPORTED', 'CANB', 'SUCC-UNHELD'].includes(name)) fixture.hold()
    await driver.begin()
    if (name === 'CANB' || nativeControl) await driver.arm('before-execute')
    if (name === 'LOST-COMMIT') await driver.arm('terminal-proof')
    await heap?.start()
    await driver.send(name === 'DUP-SEND')
    if (name === 'UNSUPPORTED') {
        verifyUnsupportedReservation(await reservationOutcome(driver, 'product reservation outcome'), unsupportedRefusal, name)
        // A refusal runs no native generation. TypeScript picks up the same send.
        await fixture.waitForRequests(1)
        await driver.idle()
        const witness = await driver.witness()
        verifyRefusedWitness(witness, unsupportedRefusal, name)
        assert.equal(witness.events.find(event => event.command === 'native_generation_reserve_ollama').intentKind, 'ordinary')
        const snapshot = await driver.profile(true)
        verifyJsControl(snapshot, manifest)
        const stored = await until(() => driver.messages(), rows => rows.filter(value => value.data === reply).length === 1, 'JS persisted output')
        await driver.shown(stored.find(value => value.data === reply).chatId, reply)
        assert.equal(fixture.requestCount, 1)
        return { name, passed: true, witness, snapshot, requests: 1 }
    }
    if (isJsControl(name)) {
        await fixture.waitForRequests(1)
        await driver.idle()
        const snapshot = await driver.profile(true)
        verifyJsControl(snapshot, manifest)
        assert.equal((await driver.witness()).events.length, 0, 'Opt-out uses no native generation commands')
        const stored = await until(() => driver.messages(), rows => rows.filter(value => value.data === reply).length === 1, 'JS persisted output')
        const output = stored.find(value => value.data === reply)
        await driver.shown(output.chatId, reply)
        assert.equal(fixture.requestCount, 1)
        return { name, passed: true, snapshot, requests: 1, restartEvidence: null }
    }
    const ticket = await driver.ticket()
    if (nativeControl) {
        await driver.barrier('before-execute')
        await nativeControl.arm(driver, ticket, nativeGate)
        await driver.resume()
    }
    let nativeGateObservation = null
    let preAdmissionCancellation = null
    let issuedProof = null
    let beforeLoss = null
    let beforeWitness = null
    let beforeCommittedRows = null
    let bodyCancellation = null
    if (name === 'CANB') {
        await driver.barrier('before-execute')
        await driver.stop()
        await driver.resume()
        await until(() => driver.witness(), value => value.events.some(event =>
            event.command === 'native_generation_cancel' && event.state === 'resolved'
            && event.result?.phase === 'cancelled' && event.result.cancelDecision === null),
            'real product reserved cancellation')
    } else if (name === 'SUCC-UNHELD') {
        // The reply is never held, so the owner can commit output while the product still adopts its Issued proof.
        await fixture.waitForRequests(1)
    } else {
        await fixture.waitForRequests(1)
        await until(() => driver.status(ticket), status => status.dispatch === 'issued', 'Issued')
        issuedProof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
        verifyIssued(issuedProof)
        const issuedWitness = await until(() => driver.witness(), hasStatusAfterIssuedProof,
            'real product Issued proof followed by status observation')
        verifyIssued(issuedWitness.events.find(event => event.command === 'native_generation_proof' && event.result?.at === 'issued').result)
        assert.ok(hasStatusAfterIssuedProof(issuedWitness),
            'Real product observes native status after Issued proof, possibly waiting for the held reply')
        assertNoJsProcessing(await driver.profile(), manifest)
        if (response?.scriptstateBeforeProviderReply) await verifyResponseVariables(driver, response.scriptstateBeforeProviderReply, false)
        if (response?.postParserLua || response?.moduleOutput) {
            const reservation = issuedWitness.events.find(event => event.command === 'native_generation_reserve_ollama')
            assert.equal(reservation.historyWindowMultiplier, response.postParserLua ? 2 : null,
                'The ordinary composer uses the captured history configuration')
            const pendingRows = await driver.messages()
            const expectedRows = response.seed.messages
            assert.deepEqual(pendingRows.slice(0, -1), expectedRows.slice(0, -1), 'Output effects wait for the provider reply')
            assert.deepEqual([pendingRows.at(-1)?.role, pendingRows.at(-1)?.data], ['user', input])
        }
        if (nativeControl) {
            fixture.release()
            if (nativeGate !== 'none') {
                const cancellation = await cancelAtNativeGate(nativeControl, driver, ticket, nativeGate)
                nativeGateObservation = cancellation.gateObservation
                preAdmissionCancellation = cancellation.preAdmissionCancellation
            }
        }
        if (name === 'DUP-RESTART') {
            const before = await driver.profile()
            const witness = await driver.witness()
            verifyNativeEvents(witness)
            const rows = await driver.messages()
            driver = await crashProcess()
            await driver.invoke('pds_open')
            const recovered = await driver.settled(ticket)
            assert.equal(recovered.phase, 'interrupted')
            assert.equal(recovered.output, 'none')
            assert.equal(recovered.cancelDecision, null)
            const recoveryProof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
            assert.equal(recoveryProof.at, 'interrupted')
            assert.equal(recoveryProof.receipts.output, null)
            assert.deepEqual(await driver.messages(), rows)
            fixture.release()
            await driver.begin()
            await driver.startApp()
            await driver.shown(rows.at(-1).chatId, input)
            const after = await driver.profile(true)
            const combined = structuredClone(after)
            for (const [id, counts] of Object.entries(before.counts)) {
                for (const [engine, value] of Object.entries(counts)) combined.counts[id][engine] += value
            }
            assertNoJsProcessing(combined, manifest)
            const recoveryWitness = await driver.witness()
            assert.equal(executes(recoveryWitness).length, 0, 'Interrupted recovery never executes generation')
            assert.deepEqual(await driver.messages(), rows)
            assert.equal(fixture.requestCount, 1, 'Interrupted recovery never redispatches')
            return { name, passed: true, ticket, issuedProof, recoveryProof, status: recovered,
                snapshot: before, recoverySnapshot: after, witness, recoveryWitness, requests: 1, processCrashInjected: true }
        }
        if (name === 'CANA') await driver.stop()
        if (name === 'CANA-BODY') bodyCancellation = await cancelHeldBody(driver, fixture, ticket)
        if (name === 'NAV') {
            await driver.navigate('Synthetic other')
            await driver.shown('message-other', otherText)
            assert.equal((await driver.status(ticket)).phase, 'running', 'Navigation leaves original generation running')
        }
        if (name === 'EDIT') await driver.editEarlier()
        if (name === 'LOST-HOLD') {
            beforeLoss = await driver.profile()
            beforeWitness = await driver.witness()
            driver = await crash(driver)
            await driver.begin()
            const active = await driver.invoke('native_generation_active')
            assert.ok(active.some(value => value.ticket.epoch === ticket.epoch && value.ticket.sequence === ticket.sequence))
            await driver.startApp()
        }
        if (['CANA', 'EDIT'].includes(name)) await driver.settled(ticket)
        if (!nativeControl && name !== 'CANA-BODY') fixture.release()
    }
    if (name === 'LOST-COMMIT') {
        await driver.barrier('terminal-proof')
        const status = await driver.status(ticket)
        assert.equal(status.output, 'committed')
        beforeCommittedRows = await driver.messages()
        assert.equal(beforeCommittedRows.filter(value => value.chatId === status.messageId).length, 1)
        assert.equal(await driver.evaluate(`!!document.querySelector(${q(row(status.messageId))})`), false,
            'Committed output has not reached the real UI')
        beforeLoss = await driver.profile()
        beforeWitness = await driver.witness()
        driver = await crash(driver)
        await driver.begin()
        await driver.startApp()
    }
    const status = await driver.settled(ticket)
    if (name === 'SUCC-UNHELD') verifyUnheldCompletion(await driver.witness(), status)
    assert.equal(status.phase, ['CANB', 'CANA', 'CANA-BODY', 'EDIT', ...Object.keys(nativeGateCases)].includes(name) ? 'cancelled'
        : name.startsWith('PERR') ? 'failed' : 'completed')
    if (name === 'CANB') assert.equal(status.cancelDecision, null)
    if (['CANA', 'CANA-BODY', ...Object.keys(nativeGateCases)].includes(name)) assert.equal(status.cancelDecision, 'user')
    if (name === 'EDIT') assert.equal(status.cancelDecision, 'edit')
    if (name === 'PERR-HTTP') await driver.error('Synthetic provider failure')
    if (name === 'PERR-A') await driver.error('trim')
    if (['PERR-JSON', 'PERR-NUMBER'].includes(name)) await driver.error(verifyWireFailure(name, status))
    await driver.idle()
    if (name === 'SUCC-UNHELD') assert.deepEqual(await driver.errorDialogs(), [], 'An unheld native completion shows no error dialog')
    if (response?.moduleOutput) {
        assert.ok(status.luaOutputNotice == null && status.luaOutputTriggerNotice == null,
            'Selected-module output completes without Lua notices')
        assert.deepEqual(await driver.errorDialogs(), [], 'Selected-module output shows no error dialog')
    }
    if (response?.postParserLua) {
        assert.deepEqual(status.luaOutputTriggerNotice, response.postParserLua.notice)
        assert.equal(status.luaOutputNotice, undefined, 'The post-parser notice uses its own status field')
        await driver.error(languageEnglish.risuNest.luaOutputTriggerError, { exact: true })
        assert.equal((await driver.errorDialogs()).length, 1, 'The renderer presents one post-parser notice')
        await driver.evaluate(`(() => {
            const title = [...document.querySelectorAll('.z-modal h2')].find(element =>
                element.getClientRects().length && element.textContent === 'Error');
            [...title.parentElement.querySelectorAll('button')].find(button => button.textContent.trim() === 'OK').click();
        })()`)
        await until(() => driver.errorDialogs(), dialogs => dialogs.length === 0, 'post-parser notice dismissed')
    }
    if (name === 'SUCC') await driver.shown(status.messageId, reply)
    const witness = await driver.witness()
    let recoveryKind = null
    const recoveredCommittedRows = beforeCommittedRows ? await driver.messages() : null
    if (beforeWitness) {
        recoveryKind = verifyRecoveryWitness(beforeWitness, witness, ticket, status.phase, {
            committed: name === 'LOST-COMMIT', beforeRows: beforeCommittedRows, recoveredRows: recoveredCommittedRows,
        })
    } else {
        verifyNativeEvents(witness, { execute: name !== 'CANB' })
        verifyTerminalWitness(witness, ticket, status.phase, { requireStatus: name !== 'CANB' })
    }
    const snapshot = await driver.profile(true)
    if (beforeLoss) {
        assertNoJsProcessing(beforeLoss, manifest)
        const combined = structuredClone(snapshot)
        for (const [id, counts] of Object.entries(beforeLoss.counts)) {
            for (const [engine, value] of Object.entries(counts)) combined.counts[id][engine] += value
        }
        assertNoJsProcessing(combined, manifest)
    } else if (name === 'SUCC') {
        assert.ok(witness.nativeDisplayRows > 0, 'An ordinary row finishes the native script and render stages')
        assertNoJsProcessing(snapshot, manifest, { nativeModes: ['editdisplay', 'display'] })
    } else assertNoJsProcessing(snapshot, manifest)
    const proof = await driver.invoke('native_generation_proof', { ticket, normalization: null })
    if (wireCases.includes(name)) verifyWireProof(name, status, proof, issuedProof)
    if (nativeControl) verifyNativeGateOutcome(name, ticket, status, proof, issuedProof)
    if (name === 'CANB') {
        assert.equal(status.dispatch, 'none')
        assert.equal(status.checkpoint, '0')
        assert.deepEqual(proof.receipts.effects, [])
        assert.equal(proof.receipts.output, null)
        assert.equal(proof.outputMessageId, null)
    }
    const rows = await driver.messages()
    if (response?.seed) {
        assert.deepEqual(rows.slice(0, response.olderRows.length), response.olderRows, 'Earlier rows match the real TypeScript Send')
        const composer = rows[response.olderRows.length]
        assert.deepEqual([composer?.role, composer?.data], ['user', input], 'The stored composer row matches the TypeScript Send')
        assert.deepEqual(fixture.requests.map(({ method, url, json }) => ({ method, url, json })),
            [{ method: 'POST', url: '/api/chat', json: response.requestBody }], 'One provider POST matches the TypeScript capture')
    }
    const expectedOutput = response?.storedReply ?? (name === 'PERR-A' ? arrayCase.output : reply)
    const expectedDisplayedOutput = name === 'PERR-A' ? arrayCoercionDisplayedOutput : expectedOutput
    const outputDisplay = { exactBody: Boolean(response) }
    const hasOutput = status.phase === 'completed' || name === 'PERR-A' || name === 'CAN-ADMITTED'
    assert.equal(status.output, hasOutput ? 'committed' : 'none')
    const initialRows = response?.seed ? response.seed.messages.length - 1 : name === 'NATIVE-NO-PROMOTION' ? noPromotionHistoryRows : 2
    assert.equal(rows.length, initialRows + (hasOutput ? 2 : 1))
    assert.equal(rows.filter(value => value.data === input).length, 1, 'One DOM submission')
    assert.equal(rows.filter(value => value.chatId === status.messageId).length, hasOutput ? 1 : 0)
    if (hasOutput) {
        assert.ok(proof.receipts.output)
        assert.equal(proof.outputMessageId, status.messageId)
        const output = rows.find(value => value.chatId === status.messageId)
        assert.deepEqual([output?.role, output?.data], ['char', expectedOutput])
        if (name !== 'NAV' && name !== 'SUCC') await driver.shown(status.messageId, expectedDisplayedOutput, outputDisplay)
        await heap?.stop()
        if (response?.scriptstate) await verifyResponseVariables(driver, response.scriptstate.after, !response.seed)
        if (response?.rewrittenRow) {
            const { chatId, data } = response.rewrittenRow
            await driver.shown(chatId, data, { exactBody: true })
        }
        if (response?.postParserLua) {
            assert.deepEqual(await driver.errorDialogs(), [], 'Polling the completed status does not repeat the notice')
        }
    }
    const conversationReads = name === 'NATIVE-NO-PROMOTION' ? (await driver.witness()).conversationReads : null
    if (conversationReads) {
        assert.equal(conversationReads.complete, 0, 'The product Send never reads the complete conversation')
        assert.ok(conversationReads.maxWindowRows <= viewportBudget, 'The product Send reads at most one viewport page at a time')
    }
    assert.equal(proof.failedWithOutput, name === 'PERR-A')
    if (name === 'NAV') {
        await driver.shown('message-other', otherText)
        assert.equal(await driver.evaluate(`!!document.querySelector(${q(row(status.messageId))})`), false)
        assert.deepEqual(await driver.messages('conversation-other'),
            [{ role: 'user', data: otherText, chatId: 'message-other' }])
    }
    if (name === 'EDIT') {
        assert.equal(rows.find(value => value.chatId === 'message-a').data, edited)
        await driver.shown('message-a', edited)
    }
    assert.equal(fixture.requestCount, name === 'CANB' ? 0 : 1)
    const otherRows = name === 'NAV' ? await driver.messages('conversation-other') : null
    const nativeTrace = nativeControl ? await nativeControl.finalize(name) : null
    if (nativeControl) nativeControl.requireFinalizedBeforeRestart()
    const restarted = await restart(driver)
    let restartedRows = null
    const restartEvidence = await verifyRestart(restarted, manifest, beforeLoss ?? snapshot, async current => {
        restartedRows = await current.messages()
        assert.deepEqual(restartedRows, rows, 'Full ordered rows survive actual app restart')
        if (name === 'NAV') {
            assert.deepEqual(await current.messages('conversation-other'), otherRows)
            await current.shown('message-other', otherText)
            await current.navigate('Synthetic conversation')
        }
        if (hasOutput) await current.shown(status.messageId, expectedDisplayedOutput, outputDisplay)
        if (response?.scriptstate) await verifyResponseVariables(current, response.scriptstate.after, !response.seed)
        if (response?.rewrittenRow) {
            const { chatId, data } = response.rewrittenRow
            await current.shown(chatId, data, { exactBody: true })
        }
        if (response?.postParserLua || response?.moduleOutput) {
            assert.deepEqual(await current.errorDialogs(), [], 'Reopening the committed reply does not repeat the notice')
        }
        if (name === 'EDIT') await current.shown('message-a', edited)
    })
    assert.equal(fixture.requestCount, name === 'CANB' ? 0 : 1, 'Restart never redispatches')
    const staleNativeToken = nativeControl ? await verifyStaleNativeToken(restarted, nativeTrace.token) : null
    return { name, passed: true, requests: fixture.requestCount, ticket, status, issuedProof, proof,
        snapshot, beforeLoss, witness, beforeWitness, recoveryKind, bodyCancellation,
        ...(conversationReads ? { conversationReads } : {}),
        ...(response ? { responseOracle: { caseId: response.caseId, oracleSha256: response.oracleSha256,
            storedReply: expectedOutput, scriptstate: response.scriptstate, ...(response.postParserLua ? { postParserLua: response.postParserLua } : {}),
            ...(response.moduleOutput ? { moduleOutput: response.moduleOutput } : {}) } } : {}),
        committedSnapshot: beforeCommittedRows ? { beforeRows: beforeCommittedRows, recoveredRows: recoveredCommittedRows } : null,
        restartEvidence, restartVerified: true, nativeGateObservation, preAdmissionCancellation, nativeTrace, staleNativeToken,
        nativeGateRows: nativeControl ? { beforeRestart: rows, afterRestart: restartedRows } : null }
}

// A decline only the run reaches: the reservation admits the send, and the owned run ends it failed before dispatch with
// the app's message for it on screen and only the composer row stored.
export const unsupportedRunScenario = 'UNSUPPORTED-RUN'
scenarios.push(unsupportedRunScenario)
// ChatML text without a header.
const unsupportedRunTemplate = [{ type: 'chatML', text: 'No header.' }]

async function startUnsupportedRun(driver, origin) {
    const seed = structuredClone(fixtureData)
    seed.preset.promptTemplate = unsupportedRunTemplate
    await driver.seed(origin, true, false, false, null, null, 2, null, 0, null, seed)
    await driver.startApp()
}

async function runUnsupportedRun({ name, driver, fixture, manifest, restart }) {
    fixture.setReply({ content: reply })
    const before = await driver.conversation()
    await driver.begin()
    await driver.send()
    const ticket = await driver.ticket()
    const status = await driver.settled(ticket)
    assert.deepEqual([status.phase, status.dispatch, status.output], ['failed', 'none', 'none'], 'The run fails the send before dispatch')
    assert.deepEqual([status.failure?.category, status.failure?.field, status.failure?.stage], ['invalid', 'promptTemplate.chatML', 'preparation'])
    const message = languageEnglish.risuNest.nativeGeneration.unsupported
    await driver.error(message, { exact: true })
    const dialogs = await driver.errorDialogs()
    assert.equal(dialogs.length, 1, 'One error dialog')
    assert.ok(dialogs[0].includes(message.slice(0, 64)), 'The dialog shows the app message')
    await driver.idle()
    const after = await settledRead(() => driver.conversation(), value => value.message.length === before.message.length + 1,
        'Only the composer row is stored after a run decline')
    assert.deepEqual(after.message.slice(0, -1), before.message, 'The earlier rows are unchanged')
    assert.deepEqual([after.message.at(-1).role, after.message.at(-1).data], ['user', input], 'The composer row is stored')
    await driver.shown(after.message.at(-1).chatId, input)
    assert.equal(fixture.requestCount, 0, 'A run decline sends no provider request')
    const witness = await driver.witness()
    verifyNativeEvents(witness)
    verifyTerminalWitness(witness, ticket, 'failed', { requireStatus: false })
    const snapshot = await driver.profile(true)
    assertNoJsProcessing(snapshot, manifest)
    const restartEvidence = await verifyRestart(await restart(driver), manifest, snapshot, async current => {
        assert.deepEqual(await current.conversation(), after, 'The stored rows survive restart')
        assert.deepEqual(await current.errorDialogs(), [], 'Restart does not repeat the message')
    })
    assert.equal(fixture.requestCount, 0, 'Restart never dispatches the failed send')
    return { name, passed: true, ticket, status, message, dialog: dialogs[0], requests: fixture.requestCount,
        rows: after.message, witness, snapshot, restartEvidence, restartVerified: true }
}

