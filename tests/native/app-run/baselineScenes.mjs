import { prebuiltPresets } from '../../../src/ts/process/templates/templates.ts'
import { crc32, deflateSync } from 'node:zlib'
import { longChat } from './fixture.mjs'
import { moderate } from './moderate.mjs'
import { rules, text } from './regexScenes.mjs'

/**
 * The synthetic chats, questions and answers of `baselineMeasure.mjs`. A chat says what its library needs (`more`, `root`, `preset`), which card is pressed and how many messages (`count`)
 * its chat holds. `words` makes the text of its answers, which may hold macros that are stored evaluated. Three patterns tell what the screen shows once it is ready: `final` for the last message, `each` for every message in sight and `raw` for what none may still hold.
 */
const start = Date.UTC(2026, 0, 1)
const sentences = [
    'The harbour lamps went out one after another while the tide kept pushing at the wall.',
    'She folded the map twice, then once more, and left it under the blue cup.',
    '"We can still take the long road," he said, *not quite believing it himself*.',
    'Nothing on the shelf had moved since the last storm except the brass compass.',
    'Rain came in from the west and **everyone** pretended not to notice.',
    'A boy at the end of the pier counted the boats aloud and lost his place at nineteen.',
    'The keeper wrote the time of the last train into her book and closed it without a word.',
    'Somewhere below the stairs a kettle began to sing, and nobody went to see to it.',
    '"Ask me again tomorrow," she answered, "when the wind has made up its mind."',
    'Two of the letters were still sealed, and the third had never been addressed.',
    'He had been told to wait by the old customs house, but the clock there had stopped.',
]
/** Whole sentences up to about this many characters, begun at another one for each index. */
function prose(index, size, breakAt = 500) {
    let text = '', since = 0
    for (let at = 0; text.length < size - 40; at++) {
        const sentence = sentences[(index * 7 + at * 3) % sentences.length]
        const gap = !text ? '' : since > breakAt ? '\n\n' : ' '
        if (gap === '\n\n') since = 0
        text += gap + sentence
        since += sentence.length
    }
    return text
}
const chat = (id, name, message, extra = {}) => ({ id, name, note: '', fmIndex: -1, localLore: [], scriptstate: {}, message, ...extra })
const card = (chaId, name, chats, extra = {}) => ({
    type: 'character', chaId, name, chatPage: 0, desc: `${name} speaks plainly.`, firstMessage: `Greeting of ${name}.`, bias: [],
    globalLore: [], customscript: [], triggerscript: [], chats, chatFolders: [], ...extra,
})
const messages = (prefix, count, data) => Array.from({ length: count }, (_, index) => ({
    role: index % 2 ? 'char' : 'user', chatId: `${prefix}-${index}`, time: start + index * 60_000, data: data(index) }))

const shortCard = () => card('short', 'Short Talk', [chat('short-chat', 'Fifty', messages('short', 50, index => `S${String(index).padStart(4, '0')}z ${prose(index, 400)}`))])

/** `moderate`, whose rule for a picture makes a button of its script instead. */
function usualCard(chaId, name) {
    const value = moderate(card(chaId, name, [{ ...chat('scripted-long', `${name} chat`, longChat('D', 500)) }]))
    const [long] = value.chats
    long.id = `${chaId}-chat`
    for (const message of long.message) message.chatId = message.chatId.replace(/^d/, chaId)
    const picture = value.customscript.find(({ comment }) => comment === 'image')
    Object.assign(picture, { comment: 'ring', in: '\\[ring\\]', out: '<button risu-btn="ring">Ring</button> rung {{getvar::rung}}' })
    value.triggerscript[0].effect[0].code += `
function onButtonClick(id, data)
    setChatVar(id, "rung", tostring((tonumber(getChatVar(id, "rung")) or 0) + 1))
end`
    return value
}

/** A card whose script does most of its work: it edits the question, the request, the answer and each message on the screen, draws a status window under every answer and reads the whole chat when a send begins, when an answer is there and when its button is pressed. */
const keeper = `local function status(text)
    local found
    for body in string.gmatch(text, "%[status|([^%]]*)%]") do
        found = {}
        for key, value in string.gmatch(body, "([^|:]+):([^|]*)") do found[key] = value end
    end
    return found
end
local function window(id, values)
    local items = {}
    for item in string.gmatch(values.Items or "", "[^,]+") do items[#items + 1] = "<li>" .. item .. "</li>" end
    return '<div class="status-box"><div class="status-name">' .. getChatVar(id, "mood") .. "</div><div>HP " .. values.HP .. " / MP " .. values.MP
        .. "</div><div>" .. values.Place .. "</div><ul>" .. table.concat(items) .. "</ul></div>"
end
local function look(id)
    local chat, seen, health, last = getFullChat(id), 0, 0, nil
    for _, message in ipairs(chat) do
        local found = status(message.data)
        if found then seen, health, last = seen + 1, health + tonumber(found.HP), found end
    end
    setState(id, "journal", { messages = #chat, seen = seen, health = health, last = last })
    return #chat, seen
end
listenEdit("editDisplay", function(id, value, meta)
    return (string.gsub(value, "%[status|[^%]]*%]", function(tag) return window(id, status(tag)) end))
end)
listenEdit("editInput", function(id, value)
    return (string.gsub(value, "%s+$", ""))
end)
listenEdit("editRequest", function(id, value)
    for index = 1, #value - 4 do value[index].content = string.gsub(value[index].content, "%s*%[status|[^%]]*%]", "") end
    return value
end)
listenEdit("editOutput", function(id, value)
    local found = status(value)
    if found then setState(id, "last", found) end
    return (string.gsub(value, "%s+$", ""))
end)
function onStart(id)
    local messages, seen = look(id)
    setChatVar(id, "turns", messages .. " messages, " .. seen .. " with a status")
end
function onOutput(id) look(id) end
function onButtonClick(id, data)
    look(id)
    setChatVar(id, "rung", tostring((tonumber(getChatVar(id, "rung")) or 0) + 1))
end`
/** The script with less of the work before a request, so that the difference tells what each kind of it takes. */
function keeperWith({ start, request }) {
    const parts = [/listenEdit\("editRequest"[^]*?\nend\)/, /function onStart\(id\)[^]*?\nend/]
    return keeper.replace(parts[0], () => request ? `listenEdit("editRequest", function(id, value) ${request} end)` : '').replace(parts[1], () => `function onStart(id) ${start} end`)
}
function keeperCard(chaId, name, count, size, script = keeper) {
    const value = usualCard(chaId, name), [only] = value.chats
    only.message = messages(chaId, count, index => `D${String(index).padStart(4, '0')}z ${prose(index, size)}${index % 2 ? `\n\n[status|HP:${50 + index % 50}|MP:${index % 30}|Place:Harbour|Items:rope,lantern,brass key,letter ${index}]` : ''}`)
    Object.assign(value, { desc: 'Keeper of {{getvar::turns}}.', customscript: value.customscript.filter(({ comment }) => comment !== 'status') })
    value.triggerscript[0].effect[0].code = script
    return value
}

/** The usual card with 500 entries. 30 have a word of the last messages for their key, 20 a word that only the text of one of these brings. The other 450 are looked for in vain. */
function loreCard() {
    const value = usualCard('lore', 'Lore')
    const found = ['harbour lamps', 'the tide', 'folded the map', 'blue cup', 'long road', 'the shelf', 'last storm', 'brass compass', 'second key', 'from the west', 'the lantern', 'closed the door', 'everyone', 'pretended',
        'believing', 'missing', 'asked for it', 'rain came', 'the wall', 'one after another', 'nobody', 'once more', 'still take', 'had moved', 'she thought', 'went out', 'pushing at', 'and left it', 'not to notice', 'never about']
    const entry = (index, key) => ({ key, secondkey: '', insertorder: 100 + index % 50, comment: `Entry ${index}`, mode: 'normal', alwaysActive: false, selective: false,
        content: `LORE${String(index).padStart(3, '0')}X ${prose(index, 300)} ${index < 20 ? `It is told as tale-${index}-of-old.` : ''}`.trim() })
    value.globalLore = Array.from({ length: 500 }, (_, index) => entry(index, index < 30 ? found[index] : index < 50 ? `tale-${index - 30}-of-old` : `gate-${index}-key, old name ${index}`))
        // In a card they stand between each other.
        .sort((a, b) => (a.comment.length * 7 + Number(a.comment.slice(6)) * 37) % 500 - (b.comment.length * 7 + Number(b.comment.slice(6)) * 37) % 500)
    value.loreSettings = { tokenBudget: 20_000, scanDepth: 10, recursiveScanning: true }
    return value
}

/** 240 display rules, thirty of which match, and answers of 8,000 characters. */
const rulesCard = () => card('rules', 'Rules', [chat('rules-chat', 'Two hundred', messages('rules', 200, index => text(index % 2 ? 8000 : 120, 300_000 + index)), { scriptstate: { $mood: 'calm' } })],
    { customscript: rules[240], firstMessage: 'Greeting. [[end:0]]' })

/** 10,239 messages of 4 KB behind one summary of all but the last two. They are stored in parts, since no call takes 40 MiB at once. */
const hugeCount = 10_239, hugeId = index => `h${String(hugeCount - index).padStart(6, '0')}`, hugeFiller = ' This is an ordinary test message.'.repeat(130)
function hugeMessage(index, macros) {
    let data = index === 0 ? 'Amber01' : index === hugeCount - 1 ? 'Reply02' : `F${hugeId(index).slice(1)}${hugeFiller}`.slice(0, 4096)
    if (macros && index % 40 === 7 && index < hugeCount - 40) data = `Hello {{user}}. ${data}`.slice(0, 4096)
    return { role: index % 2 ? 'user' : 'char', chatId: hugeId(index), data }
}
const reader = `function sample(id)
    local n = math.floor(getChatLength(id))
    local function first(index) local m = getChat(id, index) if not m then return 'empty' end return string.sub(m.data, 1, 7) end
    return first(0) .. '|' .. first(n - 2) .. '|' .. first(n - 1)
end
function onStart(id) setChatVar(id, 'sample', sample(id)) end`
function hugeScene(id, { lua = false, macros = false, ...extra } = {}) {
    const settings = { summarizationModel: 'subModel', summarizationPrompt: 'SUMMARY-PROMPT: summarize the history.', reSummarizationPrompt: '', memoryTokensRatio: 0.2, extraSummarizationRatio: 0, maxChatsPerSummary: 6,
        recentMemoryRatio: 1, similarMemoryRatio: 0, enableSimilarityCorrection: false, preserveOrphanedMemory: false, processRegexScript: false, doNotSummarizeUserMessage: false, summaryChunkSeparator: '\n\n',
        useExperimentalImpl: false, summarizationRequestsPerMinute: 1000, summarizationMaxConcurrent: 1, embeddingRequestsPerMinute: 1000, embeddingMaxConcurrent: 1, alwaysToggleOn: true, queryChatCount: 1 }
    const chatMemos = [null, ...Array.from({ length: hugeCount - 1 }, (_, index) => hugeId(index))]
    return {
        character: id, chat: `${id}-chat`, count: hugeCount, final: 'Reply02',
        root: origin => ({ hypaV3: true, supaModelType: 'subModel', hypaV3PresetId: 0, hypaV3Presets: [{ name: 'Synthetic memory', settings }], hypaV3Settings: settings,
            hypaModel: 'custom', hypaCustomSettings: { url: `${origin}/v1/embeddings`, key: '', model: 'app-run-embedding' } }),
        preset: { maxContext: 8_000, maxResponse: 1_000 },
        more: () => [card(id, `Huge ${id}`, [chat(`${id}-chat`, 'Forty megabytes', [], { hypaV3Data: { summaries: [{ text: 'Summary marker.', chatMemos, isImportant: false }] } })], {
            desc: lua ? 'Huge {{getvar::sample}}' : 'Huge', supaMemory: true, triggerscript: lua ? [{ comment: '', type: 'manual', conditions: [], effect: [{ type: 'triggerlua', code: reader }] }] : [] })],
        message: index => hugeMessage(index, macros), ...extra,
    }
}

/** A picture of 384 by 384 points with some noise, about 300 KB, as base64. */
function portrait(seed) {
    const size = 384, rows = Buffer.alloc(size * (size * 3 + 1))
    let noise = seed * 2654435761 >>> 0
    for (let y = 0; y < size; y++) for (let x = 0; x < size; x++) for (let channel = 0; channel < 3; channel++) {
        noise = Math.imul(noise ^ noise >>> 15, 1103515245) + 12345 >>> 0
        rows[y * (size * 3 + 1) + 1 + x * 3 + channel] = (seed * (31 + channel * 40) + (channel ? x : y) / 3 + (noise >>> 30)) & 255
    }
    const chunk = (type, data) => {
        const body = Buffer.concat([Buffer.from(type, 'latin1'), data]), framed = Buffer.alloc(body.length + 8)
        framed.writeUInt32BE(data.length)
        body.copy(framed, 4)
        framed.writeUInt32BE(crc32(body), body.length + 4)
        return framed
    }
    const header = Buffer.from([0, 0, 1, 128, 0, 0, 1, 128, 8, 2, 0, 0, 0])
    return Buffer.concat([Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]), chunk('IHDR', header), chunk('IDAT', deflateSync(rows)), chunk('IEND', Buffer.alloc(0))]).toString('base64')
}
/** An ordinary library: 200 cards with a picture and three chats of 30 messages each. */
const people = Array.from({ length: 200 }, (_, index) => index)
export const library = {
    more: () => people.map(index => card(`person-${index}`, `Person ${index}`, [0, 1, 2].map(turn => chat(`person-${index}-${turn}`, `Talk ${turn}`, messages(`person-${index}-${turn}`, 30, at => prose(index + turn + at, 400)))),
        { image: `assets/app-run-person-${index}.png` })),
    stored: () => people.map(index => ({ key: `assets/app-run-person-${index}.png`, data: portrait(index + 1) })),
}

// The preset that a new install brings, with room for the chats of today.
const { mainPrompt, jailbreak } = prebuiltPresets.OAI
const defaults = { mainPrompt, jailbreak, maxContext: 128_000, maxResponse: 1_000 }
const preset = { maxContext: 128_000, maxResponse: 1_000 }

const status = ['\n\n[status|HP:77|MP:7|Place:Harbour] [mood]', 'HP 77 / MP 7\\s*Harbour, calm\\s*calm']
const kept = ['\n\n[status|HP:77|MP:7|Place:Harbour|Items:rope,lantern]', 'calm\\s*HP 77 / MP 7\\s*Harbour\\s*rope\\s*lantern']
export const chats = {
    short: { character: 'short', chat: 'short-chat', count: 50, final: 'S0049z', more: () => [shortCard()], preset: defaults },
    usual: { character: 'usual', chat: 'usual-chat', count: 500, final: 'D0499z[^]*HP \\d+ / MP \\d+', raw: '\\[status\\||\\[mood\\]', more: () => [usualCard('usual', 'Usual')], preset,
        tail: status },
    luacard: { character: 'luacard', chat: 'luacard-chat', count: 500, final: 'D0499z[^]*HP \\d+ / MP \\d+', raw: '\\[status\\|', more: () => [keeperCard('luacard', 'Keeper', 500, 950)], preset, tail: kept, rings: true },
    // 2,000 messages of 2 KB, which the script reads as a whole. Fewer sends, since each takes longer.
    lualong: { character: 'lualong', chat: 'lualong-chat', count: 2000, final: 'D1999z[^]*HP \\d+ / MP \\d+', raw: '\\[status\\|', more: () => [keeperCard('lualong', 'Long keeper', 2000, 2000)], preset, tail: kept, rings: true, sends: 6 },
    ...Object.fromEntries(Object.entries({
        luabare: { start: 'setChatVar(id, "turns", "no")' },
        luaread: { start: 'setChatVar(id, "turns", tostring(#getFullChat(id)))' },
        luascan: { start: 'local messages, seen = look(id) setChatVar(id, "turns", messages .. " messages, " .. seen .. " with a status")' },
        luagiven: { start: 'setChatVar(id, "turns", "no")', request: 'return value' },
    }).map(([id, parts]) => [id, { character: 'lualong', chat: 'lualong-chat', count: 2000, final: 'D1999z[^]*HP \\d+ / MP \\d+', raw: '\\[status\\|', more: () => [keeperCard('lualong', 'Long keeper', 2000, 2000, keeperWith(parts))], preset, tail: kept, sends: 5, reply: false }])),
    long: { character: 'long', chat: 'long-a', count: 2000, final: 'A1999z', preset },
    scripted: { character: 'scripted', chat: 'scripted-long', count: 2000, final: 'D1999z[^]*mood is calm\\s*\\d+ of \\d+ bright', each: 'lua \\d+\\s*$', raw: '\\[\\[mood:|\\{\\{', preset, tail: [' [[mood:glad]]', 'mood is glad\\s*lua \\d+'] },
    rules: { character: 'rules', chat: 'rules-chat', count: 200, final: '«300199»', each: '«\\d+»', more: () => [rulesCard()], preset, tail: ['[[end:9999]]', '«9999»'], asked: ' [[end:1]]',
        words: (size, label) => text(size, 400_000 + label.length).replace(/\[\[end:\d+\]\]$/, '') },
    lore: { character: 'lore', chat: 'lore-chat', count: 500, final: 'D0499z[^]*HP \\d+ / MP \\d+', raw: '\\[status\\||\\[mood\\]', more: () => [loreCard()], preset, tail: status, marks: /LORE\d{3}X/g },
    huge: hugeScene('huge'),
    hugelua: hugeScene('hugelua', { lua: true }),
    // A send puts the names into the stored messages, so only the first one has this work.
    macros: hugeScene('macros', { macros: true, sends: 1, reply: false }),
}

/** An answer in parts, what tells its end on the screen, and the pause between its parts. */
function answer(scene, label, size, count, delayMs) {
    const [tail, shown] = scene.tail ?? [' That is all.', 'That is all\\.']
    const whole = `${label} ${(scene.words ?? ((length, name) => prose(name.length + length, length)))(size, label)}`, step = Math.ceil(whole.length / (count - 1))
    return { label, parts: [...Array.from({ length: Math.ceil(whole.length / step) }, (_, index) => whole.slice(index * step, (index + 1) * step)), tail], shown, delayMs }
}
/** The question and the short answer of one send, about 300 characters in 8 parts. */
export const exchange = (scene, index) => ({ token: `ASK${index}X`, question: `ASK${index}X What did they find behind the customs house?${scene.asked ?? ''}`, ...answer(scene, `REPLY${index}X`, 300, 8, 50) })
/** A question whose answer ends with a button of the card. */
export const button = scene => ({ ...exchange(scene, 99), ...answer({ tail: ['\n\n[ring]', 'Ring\\s*rung'] }, 'REPLY99X', 300, 8, 50) })
/** The question and the streamed answer, about 3,000 characters in 150 parts over 6 seconds. */
export const streamed = (scene, mark = '') => ({ token: `ASKLONG${mark}X`, question: `ASKLONG${mark}X Tell me the whole story of the pier.${scene.asked ?? ''}`, ...answer(scene, `REPLYLONG${mark}X`, 3_000, 150, 40) })
