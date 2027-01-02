import { fileURLToPath } from 'node:url'
import { crc32, deflateSync } from 'node:zlib'

const start = Date.UTC(2026, 0, 1)
const filler = [
    'The harbour lamps went out one after another while the tide kept pushing at the wall.',
    'She folded the map twice, then once more, and left it under the blue cup.',
    '"We can still take the long road," he said, *not quite believing it himself*.',
    'Nothing on the shelf had moved since the last storm except the brass compass.',
    'A list helps:\n\n- rope\n- two lanterns\n- the **second** key',
]

/** Messages that each begin with a token of their own, such as `A0012z`. */
export function longChat(prefix, count, extra = () => '') {
    return Array.from({ length: count }, (_, index) => ({
        role: index % 2 ? 'char' : 'user', chatId: `${prefix.toLowerCase()}-${index}`, time: start + index * 60_000,
        data: `${token(prefix, index)} ${filler[index % 5]} ${filler[(index * 3 + 1) % 5]}${extra(index)}`,
    }))
}
export const token = (prefix, index) => `${prefix}${String(index).padStart(4, '0')}z`
export const tokenPattern = prefix => new RegExp(`\\b(${prefix}\\d{4})z`, 'g')

const chat = (id, name, message, extra = {}) => ({ id, name, note: '', fmIndex: -1, localLore: [], scriptstate: {}, message, ...extra })
const character = (chaId, name, chats, extra = {}) => ({
    type: 'character', chaId, name, chatPage: 0, desc: `${name} speaks plainly.`, firstMessage: `Greeting of ${name}.`, bias: [],
    globalLore: [], customscript: [], triggerscript: [], chats, chatFolders: [], ...extra,
})
const lua = code => ({ comment: '', type: 'start', conditions: [], effect: [{ type: 'triggerlua', code }] })

const scripted = () => character('scripted', 'Scripted', [
    chat('scripted-long', 'Scripted long', longChat('D', 2000, index => index % 10 === 9
        ? ' [[mood:calm]] {{lastmessageid}} of {{chatindex}} {{#if {{equal::{{getvar::mood}}::bright}}}}bright{{/if}}' : ''),
        { scriptstate: { $mood: 'bright' } }),
    chat('scripted-short', 'Scripted short', longChat('E', 6)),
], {
    firstMessage: 'Greeting of Scripted. [[mood:kind]] {{char}}',
    customscript: [
        { comment: 'mood', type: 'editdisplay', in: '\\[\\[mood:(\\w+)\\]\\]', out: '<b class="app-run-mood">mood is $1</b>', flag: 'g', ableFlag: true },
        { comment: 'last', type: 'editdisplay', in: 'LASTROW', out: 'last is {{lastmessage}}', flag: 'g', ableFlag: true },
    ],
    triggerscript: [lua(`listenEdit("editDisplay", function(id, value, meta)
    return value .. " <i>lua " .. tostring(getChatLength(id)) .. "</i>"
end)`)],
    backgroundHTML: '<div class="app-run-background">Background {{lastmessageid}} {{getvar::mood}}</div>',
})

const dialogs = () => character('dialogs', 'Dialogs', [chat('dialogs-chat', 'Dialogs chat', longChat('F', 6))], {
    triggerscript: [lua(`onOutput = async(function(id)
    local kept = alertConfirm(id, "Keep the synthetic reply?"):await()
    local name = alertInput(id, "Name the synthetic reply"):await()
    setChatVar(id, "kept", tostring(kept))
    setChatVar(id, "named", name)
    local index = getChatLength(id) - 1
    setChat(id, index, getChatData(id, index) .. " (named " .. name .. ")")
end)`)],
})

// Every tenth message keeps text that the display hides. The rule writes the parsed text into the stored message.
const injecting = () => character('injecting', 'Injecting', [
    chat('injecting-long', 'Injecting long', longChat('H', 2000, index => index % 10 === 9 ? ' [[aside:{{char}}]]' : '')),
], { customscript: [{ comment: 'aside', type: 'editdisplay', in: '\\[\\[aside:.*?\\]\\]', out: '@@inject', flag: 'g', ableFlag: true }] })

/** A PNG of one pixel, or `height` pixels, and with a card the character it carries. `padding` makes the file so many bytes longer. */
export function pixel(red, green, blue, card, padding, height = 1) {
    const chunk = (type, data) => {
        const body = Buffer.concat([Buffer.from(type, 'latin1'), data])
        const framed = Buffer.alloc(body.length + 8)
        framed.writeUInt32BE(data.length)
        body.copy(framed, 4)
        framed.writeUInt32BE(crc32(body), body.length + 4)
        return framed
    }
    const header = Buffer.from([0, 0, 0, 1, 0, 0, 0, 0, 8, 2, 0, 0, 0])
    header.writeUInt32BE(height, 4)
    return Buffer.concat([Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]), chunk('IHDR', header),
        ...(card ? [chunk('tEXt', Buffer.from(`chara\0${Buffer.from(JSON.stringify(card)).toString('base64')}`, 'latin1'))] : []),
        ...(padding ? [chunk('paDd', Buffer.alloc(padding, 85))] : []),
        chunk('IDAT', deflateSync(Buffer.concat(Array(height).fill(Buffer.from([0, red, green, blue]))))), chunk('IEND', Buffer.alloc(0))]).toString('base64')
}
/** Names of files that do not exist: which one the view asks for is what counts. */
export const emotions = { neutral: 'app-run-neutral.png', happy: 'app-run-happy.png' }

const viewed = () => [
    character('emotive', 'Emotive', [chat('emotive-chat', 'Emotive chat', longChat('K', 6))],
        { viewScreen: 'emotion', emotionImages: Object.entries(emotions) }),
    character('painted', 'Painted', [chat('painted-chat', 'Painted chat', longChat('M', 6))],
        { viewScreen: 'imggen', newGenData: { prompt: 'painting of {{slot}}', negative: '', instructions: 'IMAGE-PROMPT: describe the picture.', emotionInstructions: '' } }),
]

const pressed = () => character('pressed', 'Pressed', [
    chat('pressed-chat', 'Pressed chat', [...longChat('P', 6), { role: 'char', chatId: 'p-card', time: start + 3_600_000, data: 'A card [[buttons]]' }]),
], {
    customscript: [{ comment: 'buttons', type: 'editdisplay', in: '\\[\\[buttons\\]\\]', flag: 'g', ableFlag: true,
        out: '<button risu-btn="ring">Ring</button><button risu-trigger="tap">Tap</button><form risu-form="note"><input name="word" value="anchor"><button type="submit">Note</button></form> rung {{getvar::rung}} tapped {{getvar::tapped}} noted {{getvar::noted}}' }],
    triggerscript: [
        lua(`function onButtonClick(id, data)
    setChatVar(id, "rung", data)
    setChat(id, 0, getChatData(id, 0) .. " (rung)")
end
function onFormSubmit(id, name, values)
    setChatVar(id, "noted", name .. "-" .. json.decode(values).data.word)
end`),
        { comment: 'tap', type: 'manual', conditions: [], effect: [{ type: 'setvar', operator: '=', var: 'tapped', value: 'yes' }] },
    ],
})

/** A character whose Lua script works on every question for a while. */
export const working = () => character('working', 'Working', [chat('working-chat', 'Working chat', longChat('ZK', 6), { scriptstate: { $asked: 'x' } })], {
    triggerscript: [lua(`function onInput(id)
    local from = os.clock()
    while os.clock() - from < 3 do end
    setChatVar(id, "asked", getChatVar(id, "asked") .. "x")
end`)],
})

/** A module whose tools come from the synthetic server. */
export const toolModule = origin => ({ id: 'app-run-tools', name: 'Synthetic tools', description: '', mcp: { url: `${origin}/mcp` } })

/** The same with a program on this computer as the server. The app starts it by its name only. */
export const localToolModule = { id: 'app-run-tools', name: 'Synthetic local tools', description: '', mcp: { url: `stdio:${JSON.stringify({
    command: 'node', args: [fileURLToPath(new URL('localTools.mjs', import.meta.url))] })}` } }

/** A plugin that marks every request it sees and changes the answer of the requests that a view makes. */
export const hookPlugin = {
    name: 'app-run-hooks', version: '3.0', enabled: true, arguments: {}, realArg: {}, customLink: [], argMeta: {},
    script: `//@name app-run-hooks
//@api 3.0
await Risuai.addRisuReplacer('beforeRequest', async (messages, type) => [{ role: 'system', content: 'HOOKED-' + type }, ...messages])
await Risuai.addRisuReplacer('afterRequest', async (content, type) => type === 'emotion' ? content.replace('glad', 'happy')
    : content.replace('a plain harbour', 'a hooked harbour'))`,
}
/** The question that the app asks once for this plugin. */
export const hookConsent = `Plugin ${hookPlugin.name} is requesting permission to replace content`

/** A plugin that writes a message to the open chat from an entry of the chat menu. */
export const notePlugin = {
    name: 'app-run-notes', version: '3.0', enabled: true, arguments: {}, realArg: {}, customLink: [], argMeta: {},
    script: `//@name app-run-notes
//@api 3.0
await Risuai.registerButton({ name: 'Append a note', icon: '', iconType: 'none', location: 'chat' }, async () => {
    const at = [await Risuai.getCurrentCharacterIndex(), await Risuai.getCurrentChatIndex()]
    const chat = await Risuai.getChatFromIndex(...at)
    chat.message.push({ role: 'user', chatId: 'plugin-note', data: 'PLUGINNOTE without a reply.' })
    await Risuai.setChatToIndex(...at, chat)
})`,
}
/** A plugin that edits every reply and never answers for one with ten words or more. */
export const stalledPlugin = {
    name: 'app-run-stalls', version: '3.0', enabled: true, arguments: {}, realArg: {}, customLink: [], argMeta: {},
    script: `//@name app-run-stalls
//@api 3.0
await Risuai.addRisuScriptHandler('output', async content => content.includes('word9 ') ? new Promise(() => {}) : content + ' [edited]')`,
}
/** A character whose Lua script takes a moment for every reply, and for a stalled one longer than Stop waits. */
export const edited = () => character('edited', 'Edited', [
    chat('edited-here', 'Edited here', longChat('W', 20)), chat('edited-beside', 'Edited beside', longChat('X', 20)),
], { lowLevelAccess: true, triggerscript: [lua(`listenEdit("editOutput", function(id, value)
    sleep(id, string.find(value, "STALLED") and string.find(value, "word9 ") and 6000 or 400):await()
    return value .. " [edited]"
end)`)] })
/** A character whose card puts a message above all others. */
export const crowned = () => character('crowned', 'Crowned', [
    chat('crowned-chat', 'Crowned chat', [...longChat('ZC', 60), { role: 'char', chatId: 'zc-card', time: start + 3_600_000, data: 'A crown [[crown]]' }]),
], {
    customscript: [{ comment: 'crown', type: 'editdisplay', in: '\\[\\[crown\\]\\]', flag: 'g', ableFlag: true, out: '<button risu-btn="crown">Crown</button>' }],
    triggerscript: [lua(`function onButtonClick(id, data)
    insertChat(id, 0, "user", "A message above all others.")
end`)],
})
/** A character with a closed and an open folder of chats. */
export const foldered = () => character('foldered', 'Foldered', [
    chat('foldered-outside', 'Outside', longChat('Y', 20)),
    chat('foldered-first', 'In the first folder', longChat('I', 4), { folderId: 'folder-first' }),
    chat('foldered-second', 'In the second folder', longChat('J', 4), { folderId: 'folder-second' }),
], { chatFolders: [{ id: 'folder-first', name: 'First', color: '', folded: true }, { id: 'folder-second', name: 'Second', color: '', folded: false }] })
/** A character with an emotion view beside a chat of 2,000 messages. */
export const feeling = () => character('feeling', 'Feeling', [chat('feeling-long', 'Feeling long', longChat('L', 2000))],
    { viewScreen: 'emotion', emotionImages: Object.entries(emotions), image: 'app-run-portrait.png', ccAssets: [{ type: 'icon', uri: 'app-run-other.png', name: 'other', ext: 'png' }] })
/** The pictures of `kept`, which are in the store. */
export const pictures = { portrait: { key: 'assets/app-run-keeper.png', data: pixel(20, 120, 220) }, glad: { key: 'assets/app-run-glad.png', data: pixel(220, 120, 20) } }
/** A character with everything that its exports take along. */
export const kept = () => character('kept', 'Keeper', [chat('kept-chat', 'Kept chat', longChat('S', 40))],
    { image: pictures.portrait.key, emotionImages: [['glad', pictures.glad.key]] })
export const keptModule = { id: 'app-run-kept', name: 'Kept module', description: 'Synthetic lines.', regex: [], trigger: [],
    lorebook: [{ key: 'harbour', secondkey: '', insertorder: 100, comment: 'Harbour', content: 'The harbour freezes in winter.', mode: 'normal', alwaysActive: false, selective: false }] }
/** Bookmarks of a long chat, each of them far from its end. */
export const farBookmarks = [3, 700, 1800, 3000, 3900]
/** A chat of 36 MiB, all but a little of it far from both ends. */
export const heavy = () => longChat('U', 360).map((message, index) => index >= 20 && index < 56 ? { ...message, data: `${message.data}${' harbour'.repeat(128 * 1024)}` } : message)
export const distant = () => character('distant', 'Distant', [chat('distant-long', 'Four thousand', longChat('V', 4000),
    { bookmarks: farBookmarks.map(index => `v-${index}`), bookmarkNames: Object.fromEntries(farBookmarks.map(index => [`v-${index}`, `Mark ${index}`])) }),
chat('distant-heavy', 'Heavy', heavy())], { customscript: [{ comment: 'old', type: 'editdisplay', in: '\\[\\[old\\]\\]', out: '{{previouschatlog::18}}', flag: 'g', ableFlag: true }] })
/** Short chats for the automatic translation, without a greeting that would be translated as well. */
export const translatedChats = () => character('translated', 'Translated', [
    chat('translated-here', 'Four here', longChat('N', 4)), chat('translated-away', 'Four away', longChat('Q', 4)), chat('translated-between', 'One between', longChat('R', 1)),
], { firstMessage: '' })

// What the history gives behind the message that reaches the limit of the parser's calls.
const refused = 'ERROR: Call stack limit reached'
const steps = Array.from({ length: 12 }, (_, index) => index + 1)
const windowed = { data: 'A window [[window]]',
    shown: `A window of 1000: ${Array.from({ length: 20 }, (_, index) => `(t-${index * 100 + 98})`).join('')} of 2001` }
/** Heavy templates by the index of their message, and what the screen shows for them. */
export const templates = {
    1992: { data: '{{#each {{range::[1,13]}} as row}}({{slot::row}}: {{#each {{range::[0,{{slot::row}}]}} as column}}{{slot::row}}x{{slot::column}};{{/each}}){{/each}}',
        shown: steps.map(row => `(${row}: ${steps.slice(0, row).map(column => `${row}x${column - 1};`).join('')})`).join('') },
    1993: windowed,
    1994: { data: '{{dictelement::{{arrayelement::{{history}}::0}}::data}} {{arraylength::{{history}}}} {{arrayelement::{{history::role}}::1500}}',
        shown: `Greeting of Templated. 2001 user: T1500z ${filler[0]} ${filler[1]}` },
    1995: { data: 'kept {{#if 1}} one {{#when::1}} two {{#each {{range::[0,3]}} as item}} {{slot::item}} three {{#if 0}} four {{lastmessageid',
        shown: 'kept < one < two < {{slot::item}} three << four {{lastmessageid' },
    1996: { data: '{{dictelement::{{arrayelement::{{userhistory}}::4}}::data}} {{dictelement::{{arrayelement::{{userhistory}}::900}}::data}} {{arraylength::{{userhistory}}}}',
        shown: `T0008z ${filler[3]} ${filler[0]} ${refused} 1000` },
    1997: { data: Array.from({ length: 60 }, (_, index) => `{{#if 1}} ${index}`).join(' '), shown: Array.from({ length: 60 }, (_, index) => `< ${index}`).join(' ') },
    1999: windowed,
}
/** A chat of 2,000 messages with the heavy templates among its last ones, and a rule that reads the whole history. */
export const templated = () => character('templated', 'Templated', [
    chat('templated-long', 'Templated long', longChat('T', 2000).map((message, index) => templates[index]
        ? { ...message, data: `${token('T', index)} ${templates[index].data}` } : message)),
], { customscript: [{ comment: 'window', type: 'editdisplay', in: '\\[\\[window\\]\\]', flag: 'g', ableFlag: true,
    out: 'of {{arraylength::{{userhistory}}}}: {{#each {{userhistory}} as item}}{{#when::{{endswith::{{dictelement::{{slot::item}}::chatId}}::98}}::is::1}}({{dictelement::{{slot::item}}::chatId}}){{/when}}{{/each}} of {{arraylength::{{history}}}}' }] })

/** The messages with a bookmark in the long chat of `marked`, by their index. */
export const marks = [30, 1200, 2500, 3700, 4700]
/** A chat of 5,000 messages with bookmarks far from each other and from both ends. */
export const marked = () => character('marked', 'Marked', [chat('marked-long', 'Marked long', longChat('U', 5000),
    { bookmarks: marks.map(index => `u-${index}`), bookmarkNames: Object.fromEntries(marks.map(index => [`u-${index}`, `Mark ${index}`])) })])

/** A second character whose chat is summarized. */
export const recalling = () => character('recalling', 'Recalling', [chat('recalling-chat', 'Recalling chat', longChat('O', 60))], { supaMemory: true })
/** A plugin that says what it gets of the request log, from an entry of the chat menu. */
export const logPlugin = {
    name: 'app-run-logs', version: '3.0', enabled: true, arguments: {}, realArg: {}, customLink: [], argMeta: {},
    script: `//@name app-run-logs
//@api 3.0
await Risuai.registerButton({ name: 'Count the requests', icon: '', iconType: 'none', location: 'chat' }, async () => {
    const logs = await Risuai.getFetchLogs()
    const seen = logs.map(({ url, status, body, response }) => status + ' ' + new URL(url).pathname + (body.includes('Synthetic main prompt') ? ' asked' : '')
        + (response.includes('RETRIEDREPLY') ? ' answered' : ''))
    await Risuai.alert('REQUESTS ' + logs.length + ': ' + seen.join(', ') + (JSON.stringify(logs).includes('sk-synthetic') ? ' with the key' : ' without the key'))
})`,
}

/** A character and a module whose scripts both fail for every reply. Only this chat uses the module. */
export const failing = () => character('failing', 'Failing card', [chat('failing-chat', 'Failing chat', longChat('ZF', 6), { modules: ['app-run-fails'] })],
    { triggerscript: [lua('listenEdit("editOutput", function(id, value) error("no tide table") end)')] })
export const failingModule = { id: 'app-run-fails', name: 'Failing module', description: '', regex: [], lorebook: [],
    trigger: [lua('listenEdit("editOutput", function(id, value) error("no harbour bell") end)')] }
/** A character with a rule that does not come to an end in a long row of the same letter, whose groups divide it in every way. */
export const searching = () => character('searching', 'Searching', [chat('searching-chat', 'Searching chat', longChat('ZS', 6))],
    { customscript: [{ comment: 'rows', type: 'editoutput', in: '(?=a)(a*)(a*)(a*)(a*)(a*)(a*)(a*)(a*)(a*)(a*)\\1\\2\\3\\4\\5\\6\\7\\8\\9\\10$', out: 'a row', flag: 'g', ableFlag: true }] })

const light = { bgcolor: '#fdf6e3', darkbg: '#eee8d5', borderc: '#93a1a1', selected: '#d9d2bd', draculared: '#dc322f', textcolor: '#073642', textcolor2: '#586e75',
    darkBorderc: '#c9c2ad', darkbutton: '#e4ddc8', type: 'light' }
/** Two appearance presets that differ in what a look at the screen tells. */
export const looks = [{ id: 'look-first', name: 'First look' }, { id: 'look-second', name: 'Second look', colorSchemeName: 'custom', colorScheme: light, customColorScheme: light, zoomsize: 130 }]
/** A preset that puts every message into a chat HTML of its own. */
export const framed = { id: 'look-framed', name: 'Framed look', theme: 'customHTML', guiHTML: '<div class="app-run-frame"><div>Line of {{char}}:</div><risutextbox></risutextbox></div>' }

/** The size of the picture that each of the rules of `pictured` puts in, in MB of the rule. */
export const rulePictures = { pier: 1, mole: 2, quay: 4 }
export const pictured = () => character('pictured', 'Pictured', [chat('pictured-chat', 'Pictured chat', [...longChat('ZP', 6), ...Object.keys(rulePictures).map((name, index) => ({
    role: index % 2 ? 'char' : 'user', chatId: `zp-${name}`, time: start + (index + 10) * 60_000, data: `The **${name}** at dawn: [[${name}]] and *then* the rest of the ${name}.` }))])], {
    firstMessage: 'Greeting of Pictured, the **pier** at dawn: [[pier]] and *then* the rest.',
    customscript: Object.entries(rulePictures).map(([name, size], index) => ({ comment: name, type: 'editdisplay', in: `\\[\\[${name}\\]\\]`, flag: 'g', ableFlag: true,
        out: `<img class="app-run-${name}" src="data:image/png;base64,${pixel(40 * index, 120, 200, undefined, size * 750_000)}">` })),
})

/** High pictures, each a file of its own that loads after the text of its message. */
export const tall = Array.from({ length: 12 }, (_, index) => ({ key: `assets/app-run-tall-${index}.png`, data: pixel(20 * index, 140, 90, undefined, 60_000, 240) }))
/** A chat whose messages differ in height. Every fifth ends with a picture, the last one as well. */
export const uneven = () => character('uneven', 'Uneven', [
    chat('uneven-chat', 'Uneven chat', longChat('ZU', 60, index => `${`\n\n${filler.join(' ')}`.repeat([0, 3, 1, 6, 0, 9, 2][index % 7])}${index % 5 === 4 ? `\n\n{{img::tall${(index - 4) / 5}}}` : ''}`)),
    chat('uneven-other', 'Uneven other', longChat('ZW', 6)),
], { additionalAssets: tall.map(({ key }, index) => [`tall${index}`, key, 'png']) })

/** Sound files of noise in the store, 14 MiB each. Six of them go out with one request, seven are too many. */
export const sounds = Array.from({ length: 7 }, (_, index) => ({ key: `app-run-sound-${index}`, sound: 14 * 1024 * 1024 }))
const loud = (id, count, extra) => character(id, `Sounds ${id}`, [chat(`${id}-chat`, `${id} chat`, [...longChat('ZL', 2), ...sounds.slice(0, count).map(({ key }, index) => ({
    role: 'user', chatId: `${id}-${index}`, time: start + (index + 10) * 60_000, data: `Sound ${index} {{inlay::${key}}}` }))])], extra)
const editsRequest = { triggerscript: [lua('listenEdit("editRequest", function(id, value) value[1].content = "EDITED by the script." return value end)')] }
export const loudChats = () => [
    loud('whole', 6),
    loud('edited-request', 6, { triggerscript: [{ comment: '', type: 'request', conditions: [], effect: [
        { type: 'v2SetRequestState', index: '0', indexType: 'value', value: 'EDITED by the trigger.', valueType: 'value', indent: 0 }] }] }),
    loud('refused', 7),
    // A script reads the request as one text, which leaves room for fewer files.
    loud('scripted-request', 1, editsRequest),
    loud('scripted-refused', 4, editsRequest),
]

/** The whole synthetic library. `origin` is the synthetic provider, `route` picks the root fields one group needs, `more` adds characters and `stored` the files they show. */
export function library(origin, { root = {}, preset = {}, more = [], stored = [] } = {}) {
    const persona = { id: 'persona-a', name: 'Tester', personaPrompt: 'A synthetic tester.', note: '', icon: '' }
    const presetValue = {
        id: 'preset-a', name: 'Synthetic preset', aiModel: 'reverse_proxy', subModel: 'reverse_proxy', customAPIFormat: 0,
        forceReplaceUrl: `${origin}/v1/chat/completions`, proxyKey: 'sk-synthetic-app-run', customProxyRequestModel: 'app-run-model',
        mainPrompt: 'Synthetic main prompt.', jailbreak: '', globalNote: '', maxContext: 4000, maxResponse: 200, promptTemplate: null,
        promptPreprocess: false, formatingOrder: ['main', 'description', 'personaPrompt', 'chats', 'lastChat', 'jailbreak', 'lorebook', 'globalNote', 'authorNote'],
        ...preset,
    }
    const { id: botPresetsId, name: _, ...mirrored } = presetValue
    const characters = [
        character('long', 'Long Talk', [
            chat('long-a', 'Two thousand', longChat('A', 2000)),
            chat('long-b', 'Forty', longChat('B', 40)),
        ]),
        // Older data has no folder list.
        character('second', 'Second', [chat('second-c', 'Thirty', longChat('C', 30))], { chatFolders: undefined }),
        scripted(),
        dialogs(),
        injecting(),
        ...viewed(),
        pressed(),
        character('memory', 'Memory', [chat('memory-g', 'Sixty', longChat('G', 60))], { supaMemory: true }),
        ...more,
    ]
    return {
        root: {
            formatversion: 3, ...mirrored, botPresetsId, selectedPersona: persona.id, personas: [persona],
            characterOrder: characters.map(({ chaId }) => chaId), language: 'en', theme: '', didFirstSetup: true, requestRetrys: 0,
            useStreaming: true, useSayNothing: false, usePlainFetch: false, streamingDisplayOptimizationMode: 'off', risunestChatEditPopup: false, showMenuChatList: true,
            askRemoval: true, instantRemove: false, enableBookmark: true, sideMenuRerollButton: false, hideRealm: true,
            translator: '', translatorType: 'llm', autoTranslate: false,
            translatorPresets: [{ name: 'Synthetic', prompt: 'TRANSLATE-PROMPT into {{slot}}.', maxResponse: 400 }], translatorPresetId: 0,
            translatorPrompt: 'TRANSLATE-PROMPT into {{slot}}.', translatorMaxResponse: 400,
            ollamaURL: origin, ollamaModel: 'app-run-model', ollamaModelSource: 'local', ollamaThinkingMode: 'auto',
            plugins: [], modules: [], enabledModules: [], loadouts: [], presetChain: '', ...root,
        },
        presets: [presetValue],
        characters,
        stored,
    }
}
