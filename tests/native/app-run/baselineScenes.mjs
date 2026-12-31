import { prebuiltPresets } from '../../../src/ts/process/templates/templates.ts'
import { longChat } from './fixture.mjs'
import { moderate } from './moderate.mjs'

/**
 * The synthetic chats, questions and answers of `baselineMeasure.mjs`. A chat says what its library needs (`more`, `root`, `preset`), which card is pressed and how many messages (`count`)
 * its chat holds. Three patterns tell what the screen shows once it is ready: `final` for the last message, `each` for every message in sight and `raw` for what none may still hold.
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

// The preset that a new install brings, with room for the chats of today.
const { mainPrompt, jailbreak } = prebuiltPresets.OAI
const defaults = { mainPrompt, jailbreak, maxContext: 128_000, maxResponse: 1_000 }
const preset = { maxContext: 128_000, maxResponse: 1_000 }

export const chats = {
    short: { character: 'short', chat: 'short-chat', count: 50, final: 'S0049z', more: () => [shortCard()], preset: defaults },
    usual: { character: 'usual', chat: 'usual-chat', count: 500, final: 'D0499z[^]*HP \\d+ / MP \\d+', raw: '\\[status\\||\\[mood\\]', more: () => [usualCard('usual', 'Usual')], preset,
        tail: ['\n\n[status|HP:77|MP:7|Place:Harbour] [mood]', 'HP 77 / MP 7\\s*Harbour, calm\\s*calm'] },
}

/** An answer in parts, what tells its end on the screen, and the pause between its parts. */
function answer(scene, label, size, count, delayMs) {
    const [tail, shown] = scene.tail ?? [' That is all.', 'That is all\\.']
    const text = `${label} ${prose(label.length + size, size)}`, step = Math.ceil(text.length / (count - 1))
    return { label, parts: [...Array.from({ length: Math.ceil(text.length / step) }, (_, index) => text.slice(index * step, (index + 1) * step)), tail], shown, delayMs }
}
/** The question and the short answer of one send, about 300 characters in 8 parts. */
export const exchange = (scene, index) => ({ token: `ASK${index}X`, question: `ASK${index}X What did they find behind the customs house?`, ...answer(scene, `REPLY${index}X`, 300, 8, 50) })
/** The question and the streamed answer, about 3,000 characters in 150 parts over 6 seconds. */
export const streamed = scene => ({ token: 'ASKLONGX', question: 'ASKLONGX Tell me the whole story of the pier.', ...answer(scene, 'REPLYLONGX', 3_000, 150, 40) })
