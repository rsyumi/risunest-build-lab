// Writes the synthetic case file of the Lua start-trigger oracle (tests/fixtures/rust-core/lua/trigger.cases.json) from the
// Lua rows of the Ollama Send fixture (tests/fixtures/native-generation/ollama-text.json), so both run the same triggers.
// Add rows there, run `node benchmarks/rust-core-oracles/lua-trigger.cases.mjs`, then regenerate the expected file with
// RUST_CORE_ORACLE_WRITE=1.
import { readFileSync, writeFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { selectConversationModules } from '../../src/ts/process/moduleSelection.ts'

const output = fileURLToPath(new URL('../../tests/fixtures/rust-core/lua/trigger.cases.json', import.meta.url))

const runsLua = trigger => (trigger.effect ?? []).some(effect => effect.type === 'triggerlua')

// What a start trigger reads that the send changed before it ran: the send runs the CBS of the stored messages, `setvar`
// included, and stores the rewritten data.
const beforeTrigger = {
    'lua-read-after-cbs-setvar': ({ rows, scriptstate }) => {
        rows[2].data = ' Second question. '
        scriptstate.$fromCbs = 'cbs-value'
    },
}
// The request an `editRequest` listener edits after the start trigger ran.
const requests = {
    'lua-edit-request-listener': [{ role: 'system', content: 'Synthetic main.' }, { role: 'user', content: 'Second question.' },
        { role: 'system', content: 'Synthetic author note.' }],
}
// The full-Send oracle supplies the real prompt for these module request-listener controls.
const sendOnly = new Set(['lua-module-edit-request', 'lua-module-edit-request-deselected'])

/** Reads the same start-trigger inputs for the fixture writer and the oracle's drift assertion. */
export function readMirroredLuaTriggerCases() {
    const send = JSON.parse(readFileSync(new URL('../../tests/fixtures/native-generation/ollama-text.json', import.meta.url), 'utf8'))
    const cases = []
    for (const row of [...send.cases, ...send.effects]) {
        if (sendOnly.has(row.id)) continue
        const root = { ...send.root, ...row.root }
        const preset = { ...send.preset, ...row.preset }
        const character = { ...send.character, ...row.character }
        const conversation = { ...send.conversation, ...row.conversation }
        const boundPersona = conversation.bindedPersona
            ? root.personas?.find(persona => persona.id === conversation.bindedPersona)
            : undefined
        const modules = selectConversationModules(
            { ...root, moduleIntergration: preset.moduleIntergration ?? '' },
            conversation.modules, character.modules, boundPersona,
        ).flatMap(module => (module.trigger ?? []).map(trigger => ({ ...trigger, lowLevelAccess: module.lowLevelAccess })))
        const triggers = character.triggerscript ?? []
        if (![...triggers, ...modules].some(runsLua)) continue
        const effect = row.outcome !== undefined
        // The send gives each nullish message ID of an effect row a fresh value before its start trigger runs.
        const rows = structuredClone(row.messages ?? (effect ? send.effectMessages : send.messages))
            .map((message, index) => (row.expectedIdAssignments ?? []).includes(index) ? { ...message, chatId: `assigned-${index}` } : message)
        const entry = {
            id: row.id,
            triggers,
            lowLevelAccess: character.lowLevelAccess ?? false,
            modules,
            rows,
            scriptstate: structuredClone(conversation.scriptstate),
            note: conversation.note,
            ...(row.observeRecords ? {
                records: {
                    character: { name: character.name, desc: character.desc, firstMessage: character.firstMessage, backgroundHTML: character.backgroundHTML },
                    localLore: conversation.localLore,
                },
            } : {}),
            ...(requests[row.id] ? { request: requests[row.id] } : {}),
        }
        beforeTrigger[row.id]?.(entry)
        cases.push(entry)
    }
    const ids = new Set(cases.map(entry => entry.id))
    for (const id of [...Object.keys(beforeTrigger), ...Object.keys(requests)]) if (!ids.has(id)) throw new Error(`no Lua row ${id}`)
    cases.push({
        id: 'lua-script-image', lowLevelAccess: true, modules: [], rows: structuredClone(send.messages), scriptstate: {}, note: '',
        images: ['lua-image', false],
        triggers: [{ comment: '', type: 'start', conditions: [], effect: [{ type: 'triggerlua', code: `onStart = async(function(id)
    setChatVar(id, "bad", generateImage(id, "skip", "", { orientation = "square" }):await())
    setChatVar(id, "denied", tostring(generateImage("wrong-key", "skip"):await()))
    setChatVar(id, "good", generateImage(id, "sky", "clouds", { orientation = "portrait" }):await())
    setChatVar(id, "failed", generateImage(id, "sea"):await())
end)` }] }],
    })
    return cases
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
    const cases = readMirroredLuaTriggerCases()
    const text = `{"schema": 1, "cases": [\n${cases.map(entry => JSON.stringify(entry)).join(',\n')}\n]}\n`
    if (text.includes('\r')) throw new Error('CR in cases')
    writeFileSync(output, text)
    console.log('trigger', cases.length)
}
