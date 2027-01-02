import assert from 'node:assert/strict'
import { readFileSync, rmSync, statSync } from 'node:fs'
import { basename, join } from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { setTimeout as delay } from 'node:timers/promises'
import { isDeepStrictEqual } from 'node:util'
import { until } from './app.mjs'
import { charxModule, pngCard, pngChunks, risupPreset } from './files.mjs'
import { distant, edited, emotions, farBookmarks, feeling, foldered, hookPlugin, kept, keptModule, localToolModule, notePlugin, pictures, pixel, stalledPlugin, templated, templates, token, tokenPattern, toolModule, translatedChats, working } from './fixture.mjs'
import { picture } from './provider.mjs'

export const words = (label, count) => [`${label} `, ...Array.from({ length: count }, (_, index) => `word${index} `), 'end.']
export const last = messages => messages.at(-1)
/** The earlier messages stay as they were. A difference names the messages, which a dump of 2,000 would hide. */
export function unchanged(message, before) {
    const changed = before.flatMap((value, index) => {
        const now = message[index] ?? {}
        const fields = [...new Set([...Object.keys(value), ...Object.keys(now)])].filter(key => JSON.stringify(value[key]) !== JSON.stringify(now[key]))
        return fields.length ? [{ index, was: Object.fromEntries(fields.map(key => [key, value[key]])), is: Object.fromEntries(fields.map(key => [key, now[key]])) }] : []
    })
    assert.equal(changed.length, 0, `${changed.length} earlier messages changed: ${JSON.stringify(changed.slice(0, 3)).slice(0, 1200)}`)
}
export const total = (messages, text) => messages.filter(({ data }) => data.includes(text)).length

/**
 * Sends one question whose planned reply ends in full, and checks that it is stored once and shown once. A send stores
 * the evaluated CBS of the earlier messages: `evaluated` gives the text one has afterwards.
 */
export async function exchange(s, { character = 'long', chat = 'long-a', question, label, plan = { parts: words(label, 6) }, expected = plan.parts.join('').trim(),
    evaluated = text => text }) {
    await s.at(character, chat)
    const before = (await s.conversation(character, chat)).message
    const mark = s.mark()
    const from = s.main().length
    s.plans.push(plan)
    await s.do('watch', label)
    const at = Date.now()
    await s.submit(question)
    const request = await s.request(from)
    await s.shown(label)
    const shownMs = Date.now() - at
    await s.idle()
    const { message } = await s.stored(character, chat, value => value.length === before.length + 2 && last(value).data.trim() === expected, 'the stored reply')
    unchanged(message, before.map(value => ({ ...value, data: evaluated(value.data) })))
    assert.equal(message.at(-2).data, question)
    assert.equal(total(message, label), 1)
    await s.shown(label)
    await delay(500)
    const seen = await s.do('watched')
    assert.ok(seen.every(({ count }) => count <= 1), `the reply is never shown twice: ${JSON.stringify(seen)}`)
    const drops = seen.filter((entry, index) => index && entry.length < seen[index - 1].length)
    const evidence = await s.ranOnRoute(mark)
    assert.equal(s.main().length, from + 1, 'one provider request')
    return { shownMs, request: { path: request.path, streamed: request.streamed, messages: (request.body.messages ?? request.body.contents).length }, steps: seen.length,
        ...(drops.length ? { shrank: drops } : {}), counts: evidence.counts, reads: evidence.reads.slice(0, 12), display: evidence.display }
}

export async function setStreaming(s, value) {
    await openSettings(s)
    await s.app.evaluate(wanted => {
        const input = document.querySelector('input[type="checkbox"][alt="Response Streaming"]')
        if (!input) throw new Error('no streaming option')
        if (input.checked !== wanted) input.closest('label').click()
    }, value)
    await until(async () => (await rootField(s, 'useStreaming')) === value, 'the saved streaming option')
    await closeSettings(s)
}
async function setHistoryLimit(s, value) {
    await openSettings(s, 'RisuNest')
    await s.app.evaluate(wanted => {
        const found = __appRun.all('label').filter(element => element.querySelector('input[type="checkbox"]') && __appRun.text(element) === 'Skip loading older messages')
        if (found.length !== 1) throw new Error(`${found.length} loading limit options`)
        if (found[0].querySelector('input').checked !== wanted) found[0].click()
    }, value)
    await until(async () => JSON.parse(await s.app.invoke('pds_get_device_setting', { key: 'risuNestDeviceSettings' }) ?? '{}').generationHistoryLimitEnabled === value, 'the saved loading limit')
    await closeSettings(s)
}
/** The checks after this one expect the limit to be off, also when it fails. */
async function withHistoryLimit(s, run) {
    await s.at('long', 'long-a')
    await setHistoryLimit(s, true)
    try { return await run() } finally { await setHistoryLimit(s, false) }
}
export async function openSettings(s, page = 'Chat Bot') {
    await s.openSidebar()
    await s.app.evaluate(() => {
        if (!document.querySelector('.menu-popup')) __appRun.click('button.menu-toggle')
    })
    await until(() => s.app.evaluate(() => !!document.querySelector('.menu-popup button')), 'the sidebar menu')
    await s.app.evaluate(() => document.querySelector('.menu-popup button').click())
    await until(() => s.app.evaluate(() => __appRun.all('.rs-setting-cont-3').length === 1), 'the settings')
    await s.do('clickText', page)
}
export async function leaveSettings(s) {
    // The close button is the only control of the open settings page without a name.
    const close = () => s.app.evaluate(() => {
        const found = __appRun.all('.rs-setting-cont button').filter(element => element.matches('.absolute.top-2.right-2'))
        if (found.length !== 1) throw new Error(`${found.length} close buttons`)
        found[0].click()
    })
    await close()
    if (s.narrow) {
        // On a phone the page closes to the list of the pages.
        await until(() => s.app.evaluate(() => __appRun.all('.rs-setting-cont-3').length === 1), 'the list of the settings')
        await close()
    }
    await until(() => s.app.evaluate(() => __appRun.all('.rs-setting-cont-3').length === 0), 'the closed settings')
}
export async function closeSettings(s) {
    await leaveSettings(s)
    await until(() => s.app.evaluate(() => __appRun.all('textarea.text-input-area').length === 1), 'the chat behind the settings')
    await s.closeSidebar()
}
export async function rootField(s, field) {
    return (await s.app.invoke('pds_read_root_selection', { selection: { fields: [field] }, lease: null })).fields[field]
}

/**
 * Changes an option on the screen and back, and waits for the store both times. A page that cannot save any more goes on
 * showing what it was told and loses it when it ends, so the checks that only look at a reply do not notice it.
 */
export async function stillSaves(s) {
    const before = await rootField(s, 'useStreaming')
    await openSettings(s)
    for (const wanted of [!before, before]) {
        await s.app.evaluate(() => document.querySelector('input[type="checkbox"][alt="Response Streaming"]').closest('label').click())
        await until(async () => (await rootField(s, 'useStreaming')) === wanted, 'a changed setting in the store')
    }
    await leaveSettings(s)
}

/** How many messages of a seeded chat the page's own heap still holds. */
async function held(s, prefix) {
    const { usedSize, found, retainers } = await s.app.heap(tokenPattern(prefix))
    if (!found) return { pageMB: Math.round(usedSize / 1e6), held: 'not measured' }
    const result = { heapMB: Math.round(usedSize / 1e6), held: found.size }
    return found.size < 400 ? result : { ...result, by: retainers(token(prefix, 700)) }
}
function holdsLittle(s, { held, by }, when) {
    // The TypeScript route keeps a chat whole once a send has loaded it.
    if (held !== 'not measured' && s.route === 'native') assert.ok(held < 400, `the page holds ${held} messages ${when}: ${by?.join(' | ')}`)
}

/** Turns the wheel over the chat; the chat loads older messages only for the user's own scrolling. */
export async function wheel(s, deltaY) {
    const point = await s.app.evaluate(() => {
        const { left, top, width, height } = document.querySelector('.default-chat-screen').getBoundingClientRect()
        return { x: Math.round(left + width / 2), y: Math.round(top + height / 2) }
    })
    await s.app.send('Input.dispatchMouseEvent', { type: 'mouseWheel', ...point, deltaX: 0, deltaY })
    await delay(200)
}
export async function editMessage(s, index, text, character = 'long', chat = 'long-a') {
    const editor = `[data-chat-index="${index}"] textarea`
    await s.press(index, '.button-icon-edit')
    await until(() => s.app.evaluate(value => __appRun.all(value).length === 1, editor), 'the editor')
    await s.do('fill', editor, text)
    await s.press(index, '.button-icon-edit')
    await s.shown(text.split(' ')[0])
    return s.stored(character, chat, value => value[index].data === text, 'the edited message')
}

async function scrollUp(s, wanted) {
    await until(async () => {
        await wheel(s, -900)
        return (await s.rows()).some(({ index }) => index === wanted)
    }, `message ${wanted} after scrolling up`, 120_000)
    await delay(500)
}
// Long turns while the rows get their heights make WebKit on macOS stop short of the end, until the wheel is turned up once.
const scrollDown = s => until(async () => {
    await wheel(s, 400)
    return s.app.evaluate(() => document.querySelector('.default-chat-screen').scrollTop > -1)
}, 'the end of the chat', 120_000)

/** The drawn messages with their distance from the upper edge of the chat, the nearest first. */
export const places = s => s.app.evaluate(() => {
    const { top: edge, bottom: end } = document.querySelector('.default-chat-screen').getBoundingClientRect()
    return __appRun.all('[data-chat-index]').filter(element => element.querySelector('.chattext') && !element.querySelector('[data-chat-index]'))
        .map(element => ({ index: Number(element.dataset.chatIndex), rect: element.getBoundingClientRect() }))
        .map(({ index, rect: { top, bottom } }) => ({ index, top: Math.round(top - edge), visible: bottom > edge && top < end }))
        .sort((a, b) => Math.abs(a.top) - Math.abs(b.top))
})
export const atEnd = s => s.app.evaluate(() => document.querySelector('.default-chat-screen').scrollTop > -2)
export const jump = (s, end) => s.app.evaluate(child => document.querySelector(`[data-chat-scroll-nav] button:${child}-child`).click(), end)

const start = [
    ['1.1 the app starts on the seeded library', async s => ({
        characters: await s.app.evaluate(() => __appRun.all('[data-char-id]').map(element => element.dataset.charId)),
    })],
    ['1.2 a chat of 2,000 messages opens', async s => {
        const mark = s.mark()
        const ms = await s.openCharacter('long', token('A', 1999))
        await delay(1_000)
        const rows = await s.rows()
        assert.equal(rows.length, new Set(rows.map(({ index }) => index)).size, 'every message is shown once')
        const { counts, reads, display } = await s.evidence(mark)
        return { ms, rows: rows.map(({ index }) => index).sort((a, b) => a - b).join(' '), counts, reads, display, ...await held(s, 'A') }
    }],
    ['1.3 older messages load while scrolling up', async s => {
        await s.at('long', 'long-a')
        await scrollUp(s, 1900)
        const rows = await until(async () => {
            const shown = (await s.rows()).filter(({ index }) => index >= 0)
            return shown.every(({ index, text }) => text.includes(token('A', index))) && shown
        }, 'every message with its own text')
        await scrollDown(s)
        return { rows: rows.length, ...await held(s, 'A') }
    }],
    ['1.4 switching chats', async s => {
        await s.at('long', 'long-a')
        const there = await s.openChat('Forty', token('B', 39))
        assert.equal(await s.do('count', token('A', 1999)), 0)
        const back = await s.openChat('Two thousand', token('A', 1999))
        assert.equal(await s.do('count', token('B', 39)), 0)
        return { there, back }
    }],
    ['1.7 a chat opens again where it was left', async s => {
        await s.at('long', 'long-a')
        await scrollUp(s, 1950)
        await atRest(s)
        const [left] = await places(s)
        assert.ok(left.index > 0 && left.index < 1975, `message ${left.index} is at the upper edge`)
        await s.openChat('Forty', token('B', 39))
        await s.openChat('Two thousand', token('A', left.index))
        // Half a line is a move that nobody sees.
        const there = async () => (await places(s)).find(({ index, top }) => index === left.index && Math.abs(top - left.top) < 10)
        const back = await until(there, 'the message at its former place')
        await atRest(s)
        const rest = await there()
        assert.ok(rest, `the message stays there: ${JSON.stringify({ left, back, rows: (await places(s)).slice(0, 3) })}`)
        await scrollDown(s)
        return { left, back, rest }
    }],
    ['1.8 the buttons of the chat lead to its first and its last message', async s => {
        await s.at('long', 'long-a')
        await jump(s, 'first')
        await s.shown(token('A', 0))
        await atRest(s)
        const first = await places(s)
        assert.ok(first.some(({ index, visible }) => index === 0 && visible), `the first messages: ${JSON.stringify(first.slice(0, 4))}`)
        await jump(s, 'last')
        await s.shown(token('A', 1999))
        await until(() => atEnd(s), 'the end of the chat')
        await atRest(s)
        assert.ok(await atEnd(s), 'the chat stays at its end')
        return { first: first.slice(0, 3), ...await held(s, 'A') }
    }],
    ['1.5 switching characters', async s => {
        const there = await s.openCharacter('second', token('C', 29))
        const back = await s.openCharacter('long', token('A', 1999))
        for (let round = 0; round < 3; round++) {
            await s.app.evaluate(() => { for (const id of ['second', 'long']) document.querySelector(`[data-char-id="${id}"]`).click() })
        }
        await s.shown(token('A', 1999))
        assert.equal(await s.do('count', token('C', 29)), 0)
        return { there, back }
    }],
    ['1.6 reload', async s => {
        // A page that goes away cannot read the answers to its last calls.
        const done = s.expect()
        await s.app.reload()
        await s.ready()
        await done()
        return { ms: await s.openCharacter('long', token('A', 1999)) }
    }],
]

/** Sends a question whose streamed reply stops in the middle until the provider releases it. */
export async function heldReply(s, question, label, character = 'long', chat = 'long-a') {
    await s.at(character, chat)
    const { message } = await s.conversation(character, chat)
    const from = s.main().length
    s.plans.push({ parts: words(label, 12), delayMs: 40, holdAfter: 4 })
    await s.submit(question)
    const request = await s.request(from)
    await until(() => request.held, 'the held stream')
    await s.shown(label)
    return message
}

/** The same, and then another chat of the character is opened while the reply waits. */
async function besideReply(s, question, label, character = 'long', chat = 'long-a', other = 'long-b') {
    const before = await s.conversation(character, chat), beside = await s.conversation(character, other)
    await heldReply(s, question, label, character, chat)
    return { before, beside, loadingMs: await openBeside(s, beside) }
}

export async function openBeside(s, beside) {
    await s.do('watchLoading')
    await s.pressChat(beside.name)
    await until(() => s.opened(last(beside.message)), 'the other chat')
    return loaded(s)
}

/** Opens another chat of the character once so many words of a long reply are out. No chat reads the reply then. */
async function leaveReply(s, { question, label, character = 'long', chat = 'long-a', other = 'long-b', after = 0 }) {
    await s.at(character, chat)
    const before = await s.conversation(character, chat), beside = await s.conversation(character, other)
    const from = s.main().length
    // The rest waits until the first words are on the screen: a plugin that stops answering at a later word would keep them off it.
    s.plans.push({ parts: words(label, 500), delayMs: 40, holdAfter: 4 })
    await s.submit(question)
    const request = await s.request(from)
    await s.shown(label)
    await until(() => request.held, 'the held stream')
    s.provider.release()
    await until(() => request.sent >= after, `${after} words of the reply`)
    return { before, beside, request, loadingMs: await openBeside(s, beside) }
}

/** The stored part of a reply that did not reach its end holds the words that came in time. */
function keptPart(message, before, label, older) {
    unchanged(message, before)
    const text = last(message).data.trim(), kept = text.split(/\s+/).filter(word => word !== '[edited]')
    assert.deepEqual(kept.slice(0, 2), [label, 'word0'])
    assert.ok(kept.length >= older, `${kept.length} words are stored, ${older} had come in time`)
    assert.ok(!kept.includes('end.'), 'the reply did not end')
    return { text, kept: kept.length }
}

/** Stops a reply from another chat. The words of the last second can be on their way, the older ones have to be stored. */
async function stopBeside(s, reply) {
    const { character = 'long', chat = 'long-a', other = 'long-b', label } = reply
    const { before, beside, request, loadingMs } = await leaveReply(s, reply)
    const older = request.sent
    await delay(1_000)
    const done = s.expect()
    await s.stop()
    await s.idle(15_000)
    await done()
    const { message } = await s.stored(character, chat, value => value.length === before.message.length + 2, 'the partial reply')
    const { text, kept } = keptPart(message, before.message, label, older)
    assert.deepEqual(await s.conversation(character, other), beside, 'the other chat stays as it was')
    await s.openChat(before.name, label)
    return { edited: text.endsWith('[edited]'), kept, older, sent: request.sent, closed: request.closed, loadingMs }
}

/** Whether each folder in the list of the chats shows its chats. */
const openFolders = s => s.app.evaluate(() => __appRun.all('[data-risu-chat-folder-header]')
    .map(header => __appRun.all('[data-risu-chat-idx]', header.closest('[data-risu-chat-folder-idx]')).length > 0))

/** How long the loading screen of a chat that was opened beside a reply stayed since `watchLoading`. */
async function loaded(s) {
    await until(async () => !await s.do('loading'), 'the end of the loading screen')
    const ms = await s.do('loadingMs')
    assert.ok(ms <= 5_000, `the loading screen stayed for ${ms} ms`)
    return ms
}

/**
 * Rows of a chat that was just opened, and the page-out after a reply, can still be under way. The page lets go of a whole
 * chat half a second after the last step of a write, which a slow disk makes long, so the second begins at its answer.
 */
export async function atRest(s) {
    const working = ({ command }) => command === 'render_display_start' || command.startsWith('pds_commit')
    // A call that went away with its page never gets an answer.
    const ended = ({ at, ms }) => at + (ms ?? Math.min(Date.now() - at, 10_000))
    await until(() => !s.app.ipc.some(call => working(call) && Date.now() - ended(call) <= 1_000), 'the page at rest')
}

/** The messages above the last reply keep what the screen built for them, and the page reads no whole chat. */
async function rowsStay(s, index) {
    await atRest(s)
    await s.do('watchRows', index)
    const mark = s.mark()
    return async () => {
        await delay(3_000)
        const { watched, counts } = await s.do('builtRows')
        assert.ok(watched > 4, `${watched} messages were on the screen`)
        if (s.route === 'native') {
            assert.equal(Object.keys(counts).length, 0, `messages above the reply were built again: ${JSON.stringify(counts)}`)
            noWholeRead(s, mark)
        }
        return { watched, built: Object.values(counts).reduce((sum, value) => sum + value, 0) }
    }
}

/** Continues the last reply of the chat and returns what is stored. */
export async function continues(s, label) {
    const before = (await s.conversation('long', 'long-a')).message
    const from = s.main().length
    s.plans.push({ parts: [`${label} `, 'here ', 'to ', 'the ', 'close.'], delayMs: 60 })
    await s.menu('Continue Response')
    await s.request(from)
    await s.shown(label)
    await s.idle()
    const { message } = await s.stored('long', 'long-a', value => value.length === before.length && last(value).data.endsWith('the close.'), 'the continued reply')
    unchanged(message.slice(0, -1), before.slice(0, -1))
    assert.ok(last(message).data.startsWith(last(before).data.trimEnd()), 'the first part stays')
    await s.shown(label)
    return last(message)
}

/** Another chat than the answered one is paged in during a native reply. */
function noWholeRead(s, mark) {
    assert.equal(s.app.ipc.slice(mark).filter(({ command }) => command === 'pds_read_conversation').length, 0, 'whole chats read')
}

/** The messages that say that their reply was cut. */
const cutNotes = s => s.app.evaluate(() => __appRun.all('[title="This response was cut off by the token limit. The message may be incomplete."]')
    .map(note => ({ index: Number(note.closest('[data-chat-index]').dataset.chatIndex), text: __appRun.text(note) })))

const sends = [
    ['2.1 streamed reply', s => exchange(s, { question: 'Question one.', label: 'STREAMED', plan: { parts: words('STREAMED', 20), delayMs: 60 } })],
    ['2.27 a streamed reply that the token limit cut', async s => {
        const { request } = await exchange(s, { question: 'Question twenty-seven.', label: 'CUTATLIMIT', plan: { parts: words('CUTATLIMIT', 6), delayMs: 40, finish: 'length' } })
        const { message } = await s.conversation('long', 'long-a')
        const note = [{ index: message.length - 1, text: 'Truncated' }]
        assert.deepEqual(await cutNotes(s), note)
        await exchange(s, { question: 'Go on.', label: 'WHOLEREPLY' })
        assert.deepEqual(await cutNotes(s), note, 'a whole reply has no such note')
        await s.openChat('Forty', token('B', 39))
        await s.openChat('Two thousand', 'WHOLEREPLY')
        await s.shown('CUTATLIMIT')
        assert.deepEqual(await cutNotes(s), note, 'the note is there when the chat opens again')
        const ends = (await s.conversation('long', 'long-a')).message.filter(({ data }) => /CUTATLIMIT|WHOLEREPLY/.test(data))
            .map(({ generationInfo: { stopReason, truncated } }) => ({ stopReason, truncated }))
        assert.deepEqual(ends, [{ stopReason: 'length', truncated: true }, { stopReason: 'stop', truncated: false }])
        return { request }
    }],
    ['2.2 buffered reply', async s => {
        await s.at('long', 'long-a')
        await setStreaming(s, false)
        const result = await exchange(s, { question: 'Question two.', label: 'BUFFERED', plan: { parts: words('BUFFERED', 20), delayMs: 500 } })
        assert.equal(result.request.streamed, false)
        return result
    }],
    ['2.28 the request information of a buffered reply that the token limit cut', async s => {
        const { request } = await exchange(s, { question: 'Question twenty-eight.', label: 'INFORMED', plan: { parts: words('INFORMED', 6), delayMs: 300, finish: 'length' } })
        const { message } = await s.conversation('long', 'long-a')
        const index = message.length - 1
        assert.deepEqual((await cutNotes(s)).filter(note => note.index === index), [{ index, text: 'Truncated' }])
        const { inputTokens, outputTokens, maxContext, tokenBreakdown, stopReason, truncated } = last(message).generationInfo
        assert.deepEqual({ stopReason, truncated }, { stopReason: 'length', truncated: true })
        assert.deepEqual(Object.keys(tokenBreakdown).sort(), ['chat', 'description', 'persona', 'prompt'])
        assert.equal(Object.values(tokenBreakdown).reduce((sum, tokens) => sum + tokens, 0), inputTokens, 'the parts make up the input')
        const done = s.expect()
        await s.press(index, 'button:has(> svg.lucide-bot)')
        await s.dialog('Input Tokens')
        // The engines differ in the spaces between the fields of a line, and the languages of the machines in the commas of a number.
        const lines = rows => rows.map(row => row.replace(/[\s,]/g, '')).filter(Boolean)
        const table = async () => lines(await s.app.evaluate(() => __appRun.all('.risunest-dialog .tabular-nums > :not(p)').map(__appRun.text)))
        const totals = [`Estimated tokens ${inputTokens + outputTokens} / ${maxContext}`, `Input Tokens ${inputTokens} Output Tokens ${outputTokens}`]
        assert.deepEqual(await table(), lines(totals))
        await s.do('click', '.risunest-dialog .tabular-nums button[aria-expanded="false"]')
        const parts = [['Prompt', 'prompt'], ['Character Description', 'description'], ['Persona Prompt', 'persona'], ['Chat', 'chat']]
        assert.deepEqual(await table(), lines([...totals, parts.map(([label, part]) => `${label} ${tokenBreakdown[part]} Tokens`).join(' ')]))
        await s.do('click', '.risunest-dialog button[aria-label="Close"]')
        await s.noDialog()
        await done()
        return { request, inputTokens, outputTokens, maxContext, tokenBreakdown }
    }],
    ['2.3 stop before a buffered reply', async s => {
        await s.at('long', 'long-a')
        const before = (await s.conversation('long', 'long-a')).message
        const from = s.main().length
        s.plans.push({ parts: words('NEVERSHOWN', 3), holdAfter: 0 })
        await s.submit('Question three.')
        const request = await s.request(from)
        await s.generating()
        const done = s.expect()
        await s.stop()
        await s.idle(15_000)
        await done()
        s.provider.release()
        await delay(1_000)
        const { message } = await s.stored('long', 'long-a', value => value.length === before.length + 1, 'the question without a reply')
        assert.equal(last(message).data, 'Question three.')
        assert.equal(await s.do('count', 'NEVERSHOWN'), 0)
        await setStreaming(s, true)
        return { closed: request.closed }
    }],
    ['2.4 stop in the middle of a stream', async s => {
        await s.at('long', 'long-a')
        const before = (await s.conversation('long', 'long-a')).message
        const from = s.main().length
        const mark = s.mark()
        s.plans.push({ parts: words('STOPPED', 20), delayMs: 40, holdAfter: 8 })
        await s.submit('Question four.')
        const request = await s.request(from)
        await until(() => request.held, 'the held stream')
        await s.shown('STOPPED word0 word1 word2 word3 word4 word5')
        const done = s.expect()
        await s.stop()
        await s.idle(15_000)
        await done()
        s.provider.release()
        const { message } = await s.stored('long', 'long-a', value => value.length === before.length + 2, 'the partial reply')
        assert.ok(last(message).data.startsWith('STOPPED word0'), last(message).data)
        await delay(500)
        await s.shown('STOPPED')
        const { counts } = await s.ranOnRoute(mark)
        return { stored: last(message).data, closed: request.closed, counts }
    }],
    ['2.5 provider error', async s => {
        await s.at('long', 'long-a')
        const before = (await s.conversation('long', 'long-a')).message
        const mark = s.mark()
        const done = s.expect()
        s.plans.push({ status: 500, message: 'Synthetic provider failure.' })
        await s.submit('Question five.')
        const shown = await s.dialog('Synthetic provider failure.', () => s.choose('OK'))
        await s.idle()
        await s.noDialog()
        await done()
        const { message } = await s.stored('long', 'long-a', value => value.length === before.length + 1, 'the question alone')
        const { counts } = await s.ranOnRoute(mark)
        return { shown, stored: last(message).data, requests: s.provider.requests.length, counts }
    }],
    ['2.6 the connection is cut in the middle of a stream', async s => {
        await s.at('long', 'long-a')
        const before = (await s.conversation('long', 'long-a')).message
        const mark = s.mark()
        const done = s.expect()
        s.plans.push({ parts: words('CUTREPLY', 20), delayMs: 40, cutAfter: 8 })
        await s.submit('Question six.')
        await s.idle()
        await delay(1_500)
        const dialogs = await s.app.evaluate(() => __appRun.modals().map(modal => __appRun.text(modal).slice(0, 300)))
        if (dialogs.length) await s.choose('OK')
        await s.noDialog()
        await done()
        const { message } = await s.conversation('long', 'long-a')
        assert.ok(total(message, 'CUTREPLY') <= 1)
        assert.equal(await s.do('count', 'CUTREPLY'), total(message, 'CUTREPLY'), 'the screen shows what is stored')
        const { counts } = await s.ranOnRoute(mark)
        return { dialogs, added: message.slice(before.length).map(({ role, data }) => ({ role, data })), counts }
    }],
    ['2.29 a jump to the last message while its reply is written', async s => {
        const before = await heldReply(s, 'Question twenty-nine.', 'JUMPEDTO')
        await scrollUp(s, before.length - 40)
        assert.ok(!await atEnd(s))
        s.provider.release()
        await jump(s, 'last')
        await s.shown('JUMPEDTO word0 word1 word2 word3 word4 word5 word6 word7 word8 word9 word10 word11 end.')
        await s.idle()
        await s.stored('long', 'long-a', value => value.length === before.length + 2 && last(value).data.trim().endsWith('end.'), 'the whole reply')
        await atRest(s)
        const rows = await places(s)
        assert.ok(await atEnd(s) && rows.some(({ index, visible }) => index === before.length + 1 && visible), `the chat is at its last message: ${JSON.stringify(rows.slice(0, 4))}`)
        return { shown: rows.length }
    }],
    ['2.7 a send after the failures', s => exchange(s, { question: 'Question seven.', label: 'AFTERWARDS', plan: { parts: words('AFTERWARDS', 10), delayMs: 30 } })],
    ['2.8 continue', async s => {
        await s.at('long', 'long-a')
        const before = (await s.conversation('long', 'long-a')).message
        const mark = s.mark()
        const rows = await rowsStay(s, before.length - 1)
        const stored = await continues(s, 'CONTINUED')
        assert.ok(stored.data.startsWith('AFTERWARDS'), 'the first part stays')
        const { counts } = await s.ranOnRoute(mark)
        const stay = await rows()
        const after = await held(s, 'A')
        holdsLittle(s, after, 'after the reply')
        return { stored: stored.data, counts, stay, ...after }
    }],
    ['2.9 reroll with variants', async s => {
        await s.at('long', 'long-a')
        const before = (await s.conversation('long', 'long-a')).message
        const index = before.length - 1
        const marks = s.mark()
        const rows = await rowsStay(s, index)
        for (const label of ['VARIANTTWO', 'VARIANTTHREE']) {
            const from = s.main().length
            s.plans.push({ parts: words(label, 6), delayMs: 40 })
            await s.press(index, '.button-icon-reroll')
            await s.request(from)
            await s.shown(label)
            await s.idle()
            await s.stored('long', 'long-a', value => value.length === before.length && last(value).data.startsWith(label), `the variant ${label}`)
        }
        await s.press(index, '.button-icon-unreroll')
        await s.shown('VARIANTTWO')
        await s.press(index, '.button-icon-unreroll')
        await s.shown('AFTERWARDS')
        await s.stored('long', 'long-a', value => last(value).data.startsWith('AFTERWARDS'), 'the first variant')
        await s.press(index, 'button[title="Next response"]')
        await s.shown('VARIANTTWO')
        const { message } = await s.stored('long', 'long-a', value => last(value).data.startsWith('VARIANTTWO'), 'the second variant')
        const requests = s.main().length
        const { counts } = await s.ranOnRoute(marks)
        const stay = await rows()
        const after = await held(s, 'A')
        holdsLittle(s, after, 'after the variants')
        return { requests, stay, variants: Object.keys(last(message)), pages: await s.app.evaluate(() => __appRun.all('[aria-label="Response candidates"]').map(__appRun.text)), counts, ...after }
    }],
    ['2.22 quick presses of the arrows of a reply', async s => {
        await s.at('long', 'long-a')
        const index = (await s.conversation('long', 'long-a')).message.length - 1
        for (const label of ['ARROWA', 'ARROWB', 'ARROWC']) {
            const from = s.main().length
            s.plans.push({ parts: words(label, 2), delayMs: 20 })
            await s.press(index, '.button-icon-reroll')
            await s.request(from)
            await s.shown(label)
            await s.idle()
            await s.stored('long', 'long-a', value => last(value).data.startsWith(label), `the variant ${label}`)
        }
        const before = (await s.conversation('long', 'long-a')).message
        const { candidates } = last(before).responseVariants
        assert.equal(candidates.length, 6)
        const starts = candidates.map(({ messages }) => last(messages).data.split(' ')[0])
        const rows = await rowsStay(s, index)
        // More presses than one retry of the window can make up for.
        const steps = async (selector, position) => {
            // A step draws the reply again, so its buttons can be gone for a moment.
            for (let i = 0; i < 5; i++) await s.press(index, selector)
            await s.shown(starts[position])
            await s.stored('long', 'long-a', value => last(value).data.startsWith(starts[position]), `variant ${position + 1}`)
        }
        for (let round = 0; round < 2; round++) {
            await steps('.button-icon-unreroll', 0)
            await steps('button[title="Next response"]', 5)
        }
        const { message } = await s.conversation('long', 'long-a')
        unchanged(message.slice(0, -1), before.slice(0, -1))
        assert.equal(last(message).responseVariants.candidates.length, 6)
        return { starts, stay: await rows() }
    }],
    ['2.19 continue and reroll with the loading limit on', s => withHistoryLimit(s, async () => {
        await s.at('long', 'long-a')
        const before = (await s.conversation('long', 'long-a')).message
        const index = before.length - 1
        const rows = await rowsStay(s, index)
        const from = s.main().length
        s.plans.push({ parts: words('LIMITED', 6), delayMs: 40 })
        await s.press(index, '.button-icon-reroll')
        await s.request(from)
        await s.shown('LIMITED')
        await s.idle()
        await s.stored('long', 'long-a', value => value.length === before.length && last(value).data.startsWith('LIMITED'), 'the new variant')
        const { data } = await continues(s, 'CONTINUEDLIMITED')
        const { message } = await s.conversation('long', 'long-a')
        unchanged(message.slice(0, -1), before.slice(0, -1))
        return { data, variants: last(message).responseVariants.candidates.length, stay: await rows() }
    })],
    ['2.20 a reroll is stopped, then the reply is continued', async s => {
        await s.at('long', 'long-a')
        const before = (await s.conversation('long', 'long-a')).message
        const index = before.length - 1
        const rows = await rowsStay(s, index)
        const from = s.main().length
        const done = s.expect()
        s.plans.push({ parts: words('REROLLSTOPPED', 20), delayMs: 40, holdAfter: 8 })
        await s.press(index, '.button-icon-reroll')
        const request = await s.request(from)
        await until(() => request.held, 'the held stream')
        await s.shown('REROLLSTOPPED')
        await s.stop()
        await s.idle(15_000)
        await done()
        s.provider.release()
        const { message } = await s.stored('long', 'long-a', (value, chat) => !chat.rerollRecovery, 'no unfinished reroll')
        assert.equal(message.length, before.length)
        assert.equal(last(message).data, last(before).data, 'the former reply is back')
        await s.shown(last(before).data.slice(0, 20))
        const { data } = await continues(s, 'AFTERTHESTOP')
        return { data, stay: await rows() }
    }],
    ['2.21 a reload in the middle of a reroll', async s => {
        await s.at('long', 'long-a')
        const before = (await s.conversation('long', 'long-a')).message
        const index = before.length - 1
        const from = s.main().length
        s.plans.push({ parts: words('HELDREROLL', 20), delayMs: 40, holdAfter: 8 })
        await s.press(index, '.button-icon-reroll')
        const request = await s.request(from)
        await until(() => request.held, 'the held stream')
        await s.shown('HELDREROLL')
        const done = s.expect()
        await s.app.reload()
        await done()
        await s.ready()
        const native = s.route === 'native'
        await s.app.evaluate(() => document.querySelector('[data-char-id="long"]').click())
        if (native) await s.shown('HELDREROLL')
        s.provider.release()
        const { message } = await s.stored('long', 'long-a', (value, chat) => !chat.rerollRecovery && value.length === before.length, 'the settled reroll')
        unchanged(message.slice(0, -1), before.slice(0, -1))
        const former = last(before).responseVariants.candidates.length
        const { candidates } = last(message).responseVariants
        assert.equal(candidates.length, former + (native ? 1 : 0), 'the variants')
        assert.equal(last(message).data.startsWith('HELDREROLL'), native)
        await s.idle()
        const { data } = await continues(s, 'AFTERTHERELOAD')
        await atRest(s)
        const after = await held(s, 'A')
        if (native) holdsLittle(s, after, 'after the reroll and the continued reply')
        return { stored: last(message).data, data, ...after }
    }],
    ['2.10 the settings change during a send', async s => {
        await s.at('long', 'long-a')
        const before = (await s.conversation('long', 'long-a')).message
        const from = s.main().length
        const mark = s.mark()
        s.plans.push({ parts: words('SETTINGS', 12), delayMs: 40, holdAfter: 4 })
        await s.submit('Question ten.')
        const request = await s.request(from)
        await until(() => request.held, 'the held stream')
        await openSettings(s)
        await s.app.evaluate(() => document.querySelector('input[type="checkbox"][alt="Response Streaming"]').closest('label').click())
        await until(async () => (await rootField(s, 'useStreaming')) === false, 'the saved streaming option')
        s.provider.release()
        await delay(500)
        await closeSettings(s)
        await s.idle()
        await s.shown('SETTINGS')
        const { message } = await s.stored('long', 'long-a', value => value.length === before.length + 2 && last(value).data.trim().endsWith('end.'), 'the whole reply')
        assert.equal(await rootField(s, 'useStreaming'), false)
        await setStreaming(s, true)
        const { counts } = await s.ranOnRoute(mark)
        return { stored: last(message).data, counts }
    }],
    ['2.11 leaving the chat during a stream', async s => {
        await s.at('long', 'long-a')
        const before = (await s.conversation('long', 'long-a')).message
        const from = s.main().length
        s.plans.push({ parts: words('LEFTCHAT', 12), delayMs: 40, holdAfter: 4 })
        await s.submit('Question eleven.')
        const request = await s.request(from)
        await until(() => request.held, 'the held stream')
        // Until the page shows the reply, the app refuses to leave the chat.
        await s.shown('LEFTCHAT')
        const native = s.route === 'native'
        const done = s.expect()
        const leaving = s.mark(), loadingMs = []
        await s.do('watchLoading')
        const leave = () => s.app.evaluate(() => document.querySelector('[data-char-id="second"]').click())
        // The app core goes on with a send whose chat is closed; the TypeScript route keeps the chat open.
        const notice = native ? (await leave(), null) : await s.notice('Wait until the current response finishes.', leave)
        let there
        if (native) {
            await s.shown('C0029z')
            loadingMs.push(await loaded(s))
            await scrollUp(s, 5)
            noWholeRead(s, leaving)
            there = await held(s, 'A')
            holdsLittle(s, there, 'of the chat it left')
            // Back in the answered chat the reply is shown as far as it got, below messages that load as before.
            await s.do('watchLoading')
            await s.app.evaluate(() => document.querySelector('[data-char-id="long"]').click())
            await s.shown('LEFTCHAT')
            loadingMs.push(await loaded(s))
            const replies = async () => (await s.rows()).filter(({ text }) => text.includes('LEFTCHAT')).length
            assert.equal(await replies(), 1)
            await scrollUp(s, before.length - 150)
            await scrollDown(s)
            assert.equal(await replies(), 1)
            const again = s.mark()
            await s.do('watchLoading')
            await s.app.evaluate(() => document.querySelector('[data-char-id="second"]').click())
            await s.shown('C0029z')
            loadingMs.push(await loaded(s))
            noWholeRead(s, again)
        }
        s.provider.release()
        const { message } = await s.stored('long', 'long-a', value => value.length === before.length + 2 && last(value).data.trim().endsWith('end.'), 'the whole reply')
        // The store is ahead of the page now, so a click may have to read again.
        const back = Date.now()
        const mark = s.mark()
        let answer
        if (native) {
            // Between the end of the reply and the release of its send the app answers with the notice, and the person presses again.
            await s.app.evaluate(() => document.querySelector('[data-char-id="long"]').click())
            answer = await until(() => s.app.evaluate(notice => {
                if (__appRun.all('button[data-risu-chat-idx]').some(element => __appRun.text(element).includes('Two thousand'))) return 'opened'
                return __appRun.modals().some(modal => __appRun.text(modal).includes(notice)) && 'notice'
            }, 'Wait until the current response finishes.'), 'the character or the notice that it has to wait')
            if (answer === 'notice') await s.idle()
            await s.at('long', 'long-a')
        }
        const opening = s.app.ipc.slice(mark).filter(({ command }) => /^pds_(read_character|query_conversations|read_conversation_metadata)$/.test(command))
            .map(({ command, at }) => `${command} after ${at - back} ms`)
        await s.idle()
        await s.noDialog()
        await done()
        await s.shown('LEFTCHAT')
        assert.equal(total(message, 'LEFTCHAT'), 1)
        if (native) noWholeRead(s, mark)
        await editMessage(s, message.length - 2, 'EDITEDQUESTION after the return.')
        assert.equal((await s.conversation('second', 'second-c')).message.length, 30, 'the other chat stays as it was')
        if (!native) return { notice, closed: request.closed }
        const after = await held(s, 'A')
        holdsLittle(s, after, 'after the reply')
        return { closed: request.closed, answer, opening, loadingMs, there, after }
    }],
    ['2.18 another long chat is opened beside a reply, then edited and answered', async s => {
        // The TypeScript route keeps the chat open until its reply has ended.
        if (s.route !== 'native') return { skipped: true }
        const other = (await s.conversation('scripted', 'scripted-long')).message
        const before = await heldReply(s, 'Question eighteen.', 'BESIDE')
        const done = s.expect()
        const mark = s.mark()
        await s.do('watchLoading')
        await s.app.evaluate(() => document.querySelector('[data-char-id="scripted"]').click())
        await s.shown(token('D', 1999))
        const loadingMs = await loaded(s)
        await scrollUp(s, 1900)
        noWholeRead(s, mark)
        s.provider.release()
        const { message } = await s.stored('long', 'long-a', value => value.length === before.length + 2 && last(value).data.trim().endsWith('end.'), 'the whole reply')
        unchanged(message, before)
        await s.idle()
        // The chat is still the one that was opened beside the reply.
        await editMessage(s, 1900, 'EDITEDBESIDE a reply.', 'scripted', 'scripted-long')
        await s.press(1901, '.button-icon-remove')
        await s.dialog('Remove this message?', () => s.choose('YES'))
        const expected = other.map((value, index) => index === 1900 ? { ...value, data: 'EDITEDBESIDE a reply.' } : value).toSpliced(1901, 1)
        const { message: shortened } = await s.stored('scripted', 'scripted-long', value => value.length === expected.length, 'one message less')
        unchanged(shortened, expected)
        await done()
        // The composer stands below the last message.
        await scrollDown(s)
        const result = await exchange(s, { character: 'scripted', chat: 'scripted-long', question: 'Beside the other.', label: 'ANSWEREDBESIDE',
            evaluated: text => text.replace(/\{\{lastmessageid\}\}.*$/, '1999 of -1 bright') })
        assert.equal((await s.conversation('long', 'long-a')).message.length, message.length, 'the first chat stays as it was')
        return { request: result.request, loadingMs, ...await held(s, 'D') }
    }],
    ['2.23 another chat of the character is opened beside a reply, then a setting is changed', async s => {
        // The TypeScript route keeps the chat open until its reply has ended.
        if (s.route !== 'native') return { skipped: true }
        const kept = async (character, left, opened, label) => {
            const { before, beside, loadingMs } = await besideReply(s, 'Question before another chat.', label, character, left, opened)
            s.provider.release()
            const answered = await s.stored(character, left, value => value.length === before.message.length + 2 && last(value).data.trim().endsWith('end.'), 'the whole reply')
            await s.idle()
            await s.openChat(before.name, label)
            await setStreaming(s, false)
            const done = s.expect()
            await s.app.reload()
            await s.ready()
            await done()
            assert.equal(await rootField(s, 'useStreaming'), false, 'the setting outlives the page')
            const after = await s.conversation(character, left)
            unchanged(after.message, answered.message)
            unchanged(after.message, before.message.map(value => ({ ...value, data: value.data.replace(/\{\{lastmessageid\}\}.*$/, `${before.message.length} of -1 bright`) })))
            assert.equal(after.message.length, answered.message.length)
            assert.deepEqual(after.scriptstate, before.scriptstate, 'the variables of the chat')
            assert.deepEqual(await s.conversation(character, opened), beside, 'the other chat stays as it was')
            await s.at(character, left)
            await s.shown(label)
            await setStreaming(s, true)
            return { scriptstate: after.scriptstate, loadingMs }
        }
        try {
            return { without: await kept('long', 'long-a', 'long-b', 'BESIDEPLAIN'), with: await kept('scripted', 'scripted-long', 'scripted-short', 'BESIDEVARIABLES') }
        } catch (error) {
            // The checks that follow need the streaming that this one turned off.
            if (!await rootField(s, 'useStreaming')) await setStreaming(s, true).catch(() => {})
            throw error
        }
    }],
    ['2.24 a message is edited in another chat while a reply is written', async s => {
        // The TypeScript route keeps the chat open until its reply has ended.
        if (s.route !== 'native') return { skipped: true }
        const { before, beside, loadingMs } = await besideReply(s, 'Question twenty-four.', 'EDITBESIDE')
        const index = beside.message.length - 2, editor = `[data-chat-index="${index}"] textarea`
        const text = `EDITEDASIDE ${beside.message[index].data}`
        await s.press(index, '.button-icon-edit')
        await until(() => s.app.evaluate(value => __appRun.all(value).length === 1, editor), 'the editor')
        await s.do('fill', editor, text)
        const done = s.expect()
        const notice = await s.notice('Wait until the current response finishes.', () => s.press(index, '.button-icon-edit'))
        await done()
        assert.deepEqual(await s.conversation('long', 'long-b'), beside, 'nothing is edited during the reply')
        s.provider.release()
        const { message } = await s.stored('long', 'long-a', value => value.length === before.message.length + 2 && last(value).data.trim().endsWith('end.'), 'the whole reply')
        unchanged(message, before.message)
        await s.idle()
        await s.noDialog()
        assert.equal(await s.app.evaluate(value => __appRun.all(value)[0]?.value, editor), text, 'the typed text stays in the editor')
        await s.press(index, '.button-icon-edit')
        const edited = await s.stored('long', 'long-b', value => value[index].data === text, 'the edited message')
        unchanged(edited.message, beside.message.with(index, edited.message[index]))
        return { notice, loadingMs }
    }],
    ['2.25 a reply is stopped from another chat', async s => {
        if (s.route !== 'native') return { skipped: true }
        return stopBeside(s, { question: 'Question twenty-five.', label: 'STOPBESIDE' })
    }],
    ['2.30 a reply is stopped from another chat while a Lua script edits it', async s => {
        if (s.route !== 'native') return { skipped: true }
        const chats = { character: 'edited', chat: 'edited-here', other: 'edited-beside' }
        const slow = await stopBeside(s, { ...chats, question: 'Question for a slow script.', label: 'EDITEDSLOWLY' })
        assert.ok(slow.edited, 'the script edited the partial reply')
        // The script began with the first words and works longer than Stop waits for it.
        const stalled = await stopBeside(s, { ...chats, question: 'Question for a stalled script.', label: 'EDITEDSTALLED', after: 60 })
        assert.ok(!stalled.edited, 'the partial reply is stored as it came')
        const { request } = await exchange(s, { character: 'edited', chat: 'edited-here', question: 'After the stalled script.', label: 'EDITEDAFTER',
            expected: `${words('EDITEDAFTER', 6).join('')} [edited]` })
        return { slow, stalled, request }
    }],
    ['2.16 a reload in the middle of a reply', async s => {
        const before = await heldReply(s, 'Question sixteen.', 'RELOADED')
        const done = s.expect()
        await s.app.reload()
        // What the new page does counts.
        await done()
        await s.ready()
        const running = await s.app.invoke('native_generation_active')
        const native = s.route === 'native'
        // The composer stays busy until the reply ends, so the chat is opened by hand.
        await s.app.evaluate(() => document.querySelector('[data-char-id="long"]').click())
        await s.shown(native ? 'RELOADED' : 'Question sixteen.')
        const live = native ? (await s.rows()).find(({ text }) => text.includes('RELOADED')).text : undefined
        s.provider.release()
        const { message } = await s.stored('long', 'long-a', value => value.length === before.length + (native ? 2 : 1)
            && (!native || last(value).data.trim().endsWith('end.')), native ? 'the whole reply' : 'the question')
        unchanged(message, before)
        if (native) await s.shown('RELOADED')
        const { request } = await exchange(s, { question: 'After the reload.', label: 'AFTERRELOAD' })
        const after = await held(s, 'A')
        if (native) holdsLittle(s, after, 'after the reply')
        return { running: running.length, live, stored: last(message).data, request, after }
    }],
    ['2.17 the app closes in the middle of a reply', async s => {
        const before = await heldReply(s, 'Question seventeen.', 'CLOSEDAPP')
        const from = Date.now()
        const done = s.expect()
        const closing = s.app.close()
        if (s.route !== 'native') {
            // The TypeScript route finishes its reply first and asks.
            await s.dialog('Waiting for changes to finish')
            s.provider.release()
            await s.stored('long', 'long-a', value => last(value).data.trim().endsWith('end.'), 'the whole reply')
            await delay(1_000)
            await s.choose('Keep waiting')
        }
        const exit = await closing
        const ms = Date.now() - from
        s.provider.release()
        await s.app.launch()
        await s.ready()
        await done()
        const { message } = await s.conversation('long', 'long-a')
        unchanged(message, before)
        assert.equal(message[before.length].data, 'Question seventeen.')
        assert.ok(message.length <= before.length + 2 && total(message, 'CLOSEDAPP') <= 1, `${message.length - before.length} new messages`)
        assert.ok(ms < 30_000, `the app closed after ${ms} ms`)
        const { request } = await exchange(s, { question: 'After the close.', label: 'AFTERCLOSE' })
        return { ms, exit, stored: message.slice(before.length + 1).map(({ data }) => data), request }
    }],
    ['2.26 another chat is opened beside a reply, then the app closes', async s => {
        if (s.route !== 'native') return { skipped: true }
        const { before, beside, loadingMs } = await besideReply(s, 'Question twenty-six.', 'CLOSEBESIDE')
        const from = Date.now(), done = s.expect()
        const exit = await s.app.close()
        const ms = Date.now() - from
        s.provider.release()
        await s.app.launch()
        await s.ready()
        await done()
        const { message } = await s.conversation('long', 'long-a')
        unchanged(message, before.message)
        assert.equal(message[before.message.length]?.data, 'Question twenty-six.')
        assert.ok(message.length <= before.message.length + 2 && total(message, 'CLOSEBESIDE') <= 1, `${message.length - before.message.length} new messages`)
        assert.deepEqual(await s.conversation('long', 'long-b'), beside, 'the other chat stays as it was')
        if (!s.app.endedFromOutside) assert.ok(ms < 30_000, `the app closed after ${ms} ms`)
        await exchange(s, { question: 'After the close beside.', label: 'AFTERBESIDE' })
        return { ms, exit, stored: message.slice(before.message.length + 1).map(({ data }) => data), loadingMs }
    }],
    // The next start stores the end of an interrupted reply with its first look at it. The holds let that come after the start has begun to read what sync left.
    ['2.32 the app starts while the end of an interrupted reply is stored', async s => {
        if (s.route !== 'native') return { skipped: true }
        const { before, beside } = await besideReply(s, 'Question thirty-two.', 'ENDEDATSTART')
        // The first words are stored within two seconds. Without them the end adds nothing to the chat.
        await delay(5_000)
        const { exited } = s.app, done = s.expect()
        s.app.kill()
        await exited
        s.app.exits.pop()
        s.provider.release()
        const steps = ['native_generation_status', 'pds_native_receive_prepare'], [look, read] = steps
        const hold = await s.app.holdAt(steps, { next: true })
        let reading
        try {
            await s.app.launch()
            await hold.held(look)
            // A start that reads only once the end is stored has nothing to hold here, which is as good.
            reading = await hold.held(read, 10_000).then(() => true, () => false)
            const mark = s.mark()
            await hold.release(look)
            await until(() => s.app.ipc.slice(mark).some(({ command, ms }) => command === 'native_generation_proof' && ms !== undefined), 'the stored end of the reply')
        } finally { for (const step of steps) await hold.release(step).catch(() => {}) }
        await s.ready()
        await done()
        const { message } = await s.conversation('long', 'long-a')
        unchanged(message, before.message)
        assert.equal(message[before.message.length]?.data, 'Question thirty-two.')
        assert.equal(message.length, before.message.length + 2)
        const { text } = keptPart(message, before.message, 'ENDEDATSTART', 4)
        assert.deepEqual(await s.conversation('long', 'long-b'), beside, 'the other chat stays as it was')
        await exchange(s, { question: 'After the end at the start.', label: 'AFTERATSTART' })
        return { reading, text }
    }],
    ['2.31 chat folders are opened and closed during a reply and stay so after a restart', async s => {
        if (s.route !== 'native') return { skipped: true }
        const folders = async () => (await s.character('foldered')).chatFolders
        const stored = wanted => until(async () => isDeepStrictEqual((await folders()).map(({ folded }) => !folded), wanted), `the stored folders ${wanted}`)
        const shown = wanted => until(async () => isDeepStrictEqual(await openFolders(s), wanted), `the folders on the screen ${wanted}`, 5_000)
        const press = async (index, wanted) => {
            await s.app.evaluate(value => __appRun.all('[data-risu-chat-folder-header]')[value].click(), index)
            await shown(wanted)
        }
        const beside = async (question, label, act) => {
            const before = await heldReply(s, question, label, 'foldered', 'foldered-outside')
            await act()
            s.provider.release()
            const { message } = await s.stored('foldered', 'foldered-outside', value => value.length === before.length + 2 && last(value).data.trim().endsWith('end.'), 'the whole reply')
            unchanged(message, before)
            await s.idle()
        }
        await beside('Question beside the folders.', 'FOLDERSHERE', () => s.inChatList(async () => {
            await shown([false, true])
            await press(0, [true, true])
            await press(0, [false, true])
            await press(0, [true, true])
            await press(1, [true, false])
        }))
        await stored([true, false])
        await s.inChatList(() => shown([true, false]))
        // The list of another character is on the screen when the reply ends.
        await beside('Question beside another character.', 'FOLDERSAWAY', async () => {
            await s.inChatList(() => press(1, [true, true]))
            await s.openCharacter('second', token('C', 29))
        })
        await stored([true, true])
        await s.at('foldered', 'foldered-outside')
        await s.inChatList(() => shown([true, true]))
        const before = await folders()
        const exit = await s.app.restart()
        await s.ready()
        assert.deepEqual(await folders(), before)
        await s.at('foldered', 'foldered-outside')
        await s.inChatList(() => shown([true, true]))
        return { exit, folders: before }
    }],
    ['2.12 everything is there after a restart', async s => {
        await s.at('long', 'long-a')
        await s.idle()
        await delay(1_000)
        const before = await s.conversation('long', 'long-a')
        const exit = await s.app.restart()
        await s.ready()
        assert.deepEqual(await s.conversation('long', 'long-a'), before)
        await s.at('long', 'long-a')
        const lastRow = async () => (await s.rows()).find(({ index }) => index === before.message.length - 1)?.text
        await until(async () => (await lastRow()) === last(before.message).data.trim(), 'the last message as it is stored')
        return { exit, messages: before.message.length, ...await held(s, 'A') }
    }],
]

const ollama = [
    ['2.13 Ollama: streamed reply', async s => {
        return exchange(s, { character: 'second', chat: 'second-c', question: 'Ollama one.', label: 'OLLAMASTREAM', plan: { parts: words('OLLAMASTREAM', 12), delayMs: 40 } })
    }],
    ['2.14 Ollama: provider error, then a cut connection', async s => {
        await s.at('second', 'second-c')
        const before = (await s.conversation('second', 'second-c')).message
        const done = s.expect()
        s.plans.push({ status: 500, message: 'Synthetic Ollama failure.' })
        await s.submit('Ollama two.')
        const shown = await s.dialog('Synthetic Ollama failure.', () => s.choose('OK'))
        await s.idle()
        s.plans.push({ parts: words('OLLAMACUT', 12), delayMs: 40, cutAfter: 6 })
        await s.submit('Ollama three.')
        await s.idle()
        await delay(1_500)
        const dialogs = await s.app.evaluate(() => __appRun.modals().map(modal => __appRun.text(modal).slice(0, 300)))
        if (dialogs.length) await s.choose('OK')
        await done()
        const { message } = await s.conversation('second', 'second-c')
        assert.equal(await s.do('count', 'OLLAMACUT'), total(message, 'OLLAMACUT'), 'the screen shows what is stored')
        return { shown, dialogs, added: message.slice(before.length).map(({ role, data }) => ({ role, data })) }
    }],
    ['2.15 Ollama: buffered reply', async s => {
        await s.at('second', 'second-c')
        await setStreaming(s, false)
        const result = await exchange(s, { character: 'second', chat: 'second-c', question: 'Ollama four.', label: 'OLLAMABUFFERED' })
        assert.equal(result.request.streamed, false)
        return result
    }],
]

const background = (s, text) => until(() => s.app.evaluate(value => document.querySelector('.x-risu-app-run-background')?.textContent.trim() === value, text), JSON.stringify(text))

const display = [
    ['3.1 display regex, CBS over the history and a Lua listener', async s => {
        const mark = s.mark()
        const ms = await s.openCharacter('scripted', token('D', 1999))
        await until(async () => (await s.rows()).find(({ index }) => index === 1999)?.text.includes('lua 2000'), 'the listener on the last message')
        const rows = await until(async () => {
            const shown = await s.rows()
            return shown.every(({ index, text }) => index < 0 || text.includes('lua 2000')) && shown
        }, 'the listener on every shown message')
        const text = rows.find(({ index }) => index === 1999).text
        assert.match(text, /mood is calm\s+1999 of 1999 bright/)
        for (const { index, text } of rows) if (index >= 0) assert.ok(text.includes(token('D', index)) && text.includes('lua 2000'), `message ${index}: ${text.slice(-80)}`)
        const evidence = await s.evidence(mark)
        const heap = await held(s, 'D')
        if (s.route === 'native') holdsLittle(s, heap, 'of 2,000')
        return { ms, text: text.slice(-80), counts: evidence.counts, reads: evidence.reads, display: evidence.display, ...heap }
    }],
    ['3.2 a background with CBS', async s => {
        await s.at('scripted', 'scripted-long')
        await background(s, 'Background 1999 bright')
        return {}
    }],
    ['3.3 a streamed reply with display scripts', async s => {
        const result = await exchange(s, { character: 'scripted', chat: 'scripted-long', question: 'Scripted one.', label: 'SCRIPTED',
            plan: { parts: ['SCRIPTED ', '[[mood', ':glad]] ', 'and ', 'LASTROW ', 'done.'], delayMs: 80 },
            evaluated: text => text.replace(/\{\{lastmessageid\}\}.*$/, '2000 of -1 bright') })
        await until(async () => (await s.rows()).find(({ index }) => index === 2001)?.text.includes('lua 2002'), 'the listener after the reply')
        const text = (await s.rows()).find(({ index }) => index === 2001).text
        assert.match(text, /mood is glad/)
        await background(s, 'Background 2001 bright')
        return { text, ...result, ...await held(s, 'D') }
    }],
    ['3.4 translation of one message, off and on', async s => {
        await s.at('long', 'long-a')
        await s.press(1999, '.button-icon-translate')
        await s.shown('[ko:A1999]')
        const requests = s.provider.requests.filter(({ kind }) => kind === 'translate').length
        await s.press(1999, '.button-icon-translate')
        await s.shown(token('A', 1999))
        await s.press(1999, '.button-icon-translate')
        await s.shown('[ko:A1999]')
        assert.equal(s.provider.requests.filter(({ kind }) => kind === 'translate').length, requests, 'the second time comes from the cache')
        await s.press(1999, '.button-icon-translate')
        await s.shown(token('A', 1999))
        assert.ok(last((await s.conversation('long', 'long-a')).message).data.startsWith(token('A', 1999)), 'the stored text stays')
        return { requests }
    }],
    ['3.5 automatic translation', async s => {
        await s.at('long', 'long-a')
        await openSettings(s)
        await s.do('clickText', 'Language')
        const option = 'input[type="checkbox"][alt="Auto Translation"]'
        await until(() => s.app.evaluate(selector => !!document.querySelector(selector), option), 'the option')
        const toggle = () => s.app.evaluate(selector => document.querySelector(selector).closest('label').click(), option)
        await toggle()
        await until(async () => (await rootField(s, 'autoTranslate')) === true, 'the saved option')
        await closeSettings(s)
        await s.openChat('Forty', '[ko:B0039]')
        const from = s.main().length, delayMs = 60, parts = words('AUTOREPLY', 30).toSpliced(1, 0, `${token('Y', 1)} `)
        const result = await exchange(s, { chat: 'long-b', question: 'Translated one.', label: 'AUTOREPLY', plan: { parts, delayMs } })
        await s.shown('[ko:Y0001]')
        await delay(1_000)
        const asked = s.provider.requests.filter(({ kind, text }) => kind === 'translate' && text.includes('AUTOREPLY'))
        assert.equal(asked.length, 1, 'the reply is translated once')
        assert.ok(asked[0].text.includes(parts.at(-1)) && asked[0].at - s.main()[from].at >= delayMs * (parts.length - 1), 'the reply is translated after its end')
        await openSettings(s)
        await s.do('clickText', 'Language')
        await until(() => s.app.evaluate(selector => !!document.querySelector(selector), option), 'the option')
        await toggle()
        await until(async () => (await rootField(s, 'autoTranslate')) === false, 'the saved option')
        await closeSettings(s)
        return { ...result, requests: s.provider.requests.filter(({ kind }) => kind === 'translate').length }
    }],
    ['3.6 bookmarks', async s => {
        await s.at('long', 'long-a')
        const { message, bookmarks = [] } = await s.conversation('long', 'long-a')
        assert.deepEqual(bookmarks, [])
        await scrollUp(s, 1950)
        const done = s.expect()
        await s.press(1950, '.button-icon-menu')
        await until(() => s.app.evaluate(() => __appRun.all('.button-icon-bookmark').length === 1), 'the message menu')
        await s.do('click', '.button-icon-bookmark')
        await s.dialog('bookmark name', async () => { await s.do('fill', '#alert-input', 'Harbour'); await s.choose('OK') })
        await done()
        const chat = await s.stored('long', 'long-a', (_, value) => value.bookmarks?.length === 1, 'the bookmark')
        assert.deepEqual([chat.bookmarks, chat.bookmarkNames], [[message[1950].chatId], { [message[1950].chatId]: 'Harbour' }])
        await scrollDown(s)
        return {}
    }],
    ['3.7 a chat screenshot', async s => {
        await s.at('long', 'long-a')
        const mark = s.mark()
        const done = s.expect()
        await s.menu('Screenshot')
        await until(() => s.app.evaluate(() => __appRun.all('#chat-screenshot-title').length === 1), 'the screenshot dialog')
        await s.do('click', '[data-recent]')
        const range = await s.app.evaluate(() => __appRun.all('[role="dialog"] input[type="number"]').map(input => input.value))
        await s.do('click', '[data-capture]')
        await s.app.saveDialog()
        await s.dialog('Screenshot Saved', () => s.choose('OK'), 90_000)
        await done()
        const { counts, display } = await s.evidence(mark)
        const file = s.app.ipc.findLast(({ command }) => command === 'native_file_job_screenshot_output_start').args.destination
        return { range, bytes: statSync(file).size, counts, display, ...await held(s, 'A') }
    }],
    ['3.8 a display rule that injects into a partly loaded chat', async s => {
        await s.at('injecting', 'injecting-long')
        await until(async () => (await s.rows()).find(({ index }) => index === 1999)?.text.includes('aside') === false, 'the message without the hidden text')
        const stored = await s.stored('injecting', 'injecting-long', value => last(value).data.endsWith('[[aside:Injecting]]'), 'the injected text')
        assert.equal(stored.message.length, 2000)
        // The text can be stored while the other rows still load. A page that writes again and again never rests.
        await atRest(s)
        const mark = s.mark()
        await delay(3_000)
        const idle = await s.evidence(mark)
        assert.ok((idle.counts.render_display_start ?? 0) + (idle.counts.pds_commit ?? 0) <= 4, `the page is still working: ${JSON.stringify(idle.counts)}`)
        await s.press(1998, '.button-icon-edit')
        await until(() => s.app.evaluate(() => __appRun.all('[data-chat-index="1998"] textarea').length === 1), 'the editor')
        await s.do('fill', '[data-chat-index="1998"] textarea', 'EDITBESIDE the rule.')
        await s.press(1998, '.button-icon-edit')
        await s.stored('injecting', 'injecting-long', value => value[1998].data === 'EDITBESIDE the rule.', 'the edit beside the rule')
        await s.shown('EDITBESIDE')
        const result = await exchange(s, { character: 'injecting', chat: 'injecting-long', question: 'After the rule.', label: 'INJECTREPLY',
            evaluated: text => text.replace('{{char}}', 'Injecting') })
        return { idle: idle.counts, ...result, ...await held(s, 'H') }
    }],
    ['3.10 a bookmark of a chat that is not loaded whole', async s => {
        await s.at('second', 'second-c')
        await s.at('long', 'long-a')
        await atRest(s)
        assert.ok(!(await s.rows()).some(({ index }) => index === 1950), 'the chat shows its last messages only')
        const texts = (await s.conversation('long', 'long-a')).message.map(({ data }) => data)
        await s.do('click', 'button:has(> svg.lucide-bookmark-check)')
        const listed = () => s.app.evaluate(() => {
            const found = __appRun.all('[role="button"]').filter(element => /^#1950\s*Harbour$/.test(__appRun.text(element)))
            found[0]?.setAttribute('data-app-run-bookmark', '')
            return found.length === 1
        })
        await until(listed, 'the bookmark in the list')
        await s.do('click', '[data-app-run-bookmark]')
        await s.shown(token('A', 1950))
        // The text that the bookmark shows afterwards comes from the history.
        texts[1950] = 'BOOKMARKEDIT before {{lastmessage}}'
        const { message } = await editMessage(s, 1950, texts[1950])
        assert.deepEqual(message.map(({ data }) => data), texts)
        await s.shown(`BOOKMARKEDIT before ${token('A', 1999)}`)
        await s.do('click', 'button[title="Go to Chat"]')
        await until(async () => !await listed(), 'the chat without the list')
        const visible = async () => (await places(s)).some(({ index, visible }) => index === 1950 && visible)
        await until(visible, 'the message of the bookmark in the chat')
        await atRest(s)
        assert.ok(await visible(), 'the chat stays at the message')
        const after = await held(s, 'A')
        holdsLittle(s, after, 'after the edit in the bookmark')
        await scrollDown(s)
        return after
    }],
    ['3.11 blocks in blocks, blocks without an end and the history of a long chat', async s => {
        const shows = async () => {
            await atRest(s)
            const wrong = []
            for (const index of Object.keys(templates).map(Number).reverse()) {
                const wanted = `${token('T', index)} ${templates[index].shown}`
                let text
                await until(async () => {
                    text = (await s.rows()).find(row => row.index === index)?.text.replace(/\s+/g, ' ')
                    if (text === undefined) await wheel(s, -200)
                    return text === wanted
                }, `message ${index}`, 10_000).catch(() => {})
                if (text === wanted) continue
                const at = Math.max(0, [...wanted].findIndex((char, place) => char !== text?.[place]) - 10)
                wrong.push(`${index} from ${at}: ${text?.slice(at, at + 100)}`)
            }
            assert.equal(wrong.length, 0, `${wrong.length} messages show another text: ${wrong.join(' | ')}`)
            await scrollDown(s)
        }
        await s.at('second', 'second-c')
        const mark = s.mark()
        await s.at('templated', 'templated-long')
        await shows()
        const { counts, display } = await s.evidence(mark)
        await s.at('second', 'second-c')
        await s.at('templated', 'templated-long')
        await shows()
        return { counts, display, ...await held(s, 'T') }
    }],
    ['3.9 no message is on the screen before its display scripts ran', async s => {
        await until(() => s.app.evaluate(() => document.querySelectorAll('iframe[data-risu-plugin-frame]').length === 1), 'the plugin')
        const found = {}
        const watched = async (name, act, raw = String.raw`\[\[mood:\w+\]\]|\{\{`, made = 'lua ') => {
            await s.do('watchScripts', raw, made)
            await act()
            await atRest(s)
            found[name] = await s.do('watchedScripts')
        }
        const chat = async () => (await s.conversation('scripted', 'scripted-short')).message
        const reply = (label, extra = {}) => ({ parts: [`${label} `, '[[mood', ':glad]] ', 'in {{char}} ', ...words(label, 20).slice(1)], delayMs: 40, ...extra })
        await s.at('second', 'second-c')
        // The rows of the chat before have no listener. They stay until the next chat is there.
        // The character can show its other chat for a moment, where a rule quotes the text of a message as it is stored.
        await watched('a chat that opens', () => s.at('scripted', 'scripted-short'), String.raw`(?<!last is \w+ )\[\[mood:\w+\]\]|\{\{`, String.raw`lua |^C\d{4}z`)
        await watched('a question and its reply', async () => {
            s.plans.push(reply('STREAMEDMOOD'))
            await s.submit('ASKEDMOOD [[mood:asked]] of {{char}}')
            await s.shown('word19')
            await s.idle()
        })
        await watched('a reroll', async () => {
            s.plans.push(reply('REROLLEDMOOD'))
            await s.press(7, '.button-icon-reroll')
            await s.shown('REROLLEDMOOD')
            await s.idle()
        })
        await watched('the former variant', async () => {
            await s.press(7, '.button-icon-unreroll')
            await s.shown('STREAMEDMOOD')
        })
        await watched('an edit', () => editMessage(s, 6, 'EDITEDMOOD [[mood:edited]] of {{char}}', 'scripted', 'scripted-short'))
        await watched('a continued reply', async () => {
            s.plans.push(reply('CONTINUEDMOOD'))
            await s.menu('Continue Response')
            await s.shown('CONTINUEDMOOD')
            await s.idle()
        })
        await watched('a message stored behind a running reply', async () => {
            const before = await chat()
            const from = s.main().length
            s.plans.push(reply('BEHINDMOOD', { holdAfter: 8 }))
            await s.submit('Before the note.')
            const request = await s.request(from)
            await until(() => request.held, 'the held stream')
            await s.shown('BEHINDMOOD')
            const done = s.expect()
            await s.menu('Append a note')
            await s.dialog('requesting permission to modify your database', () => s.choose('YES'))
            await s.shown('PLUGINNOTE')
            await done()
            s.provider.release()
            await s.idle()
            await s.stored('scripted', 'scripted-short', value => value.length === before.length + 3 && value.some(({ data }) => data.startsWith('BEHINDMOOD') && data.trim().endsWith('end.')), 'the reply and the note')
        })
        await watched('a new chat', async () => {
            await s.do('clickText', 'New Chat')
            await until(async () => (await s.rows()).every(({ index }) => index < 0) && (await s.rows()).some(({ text }) => text.includes('mood is kind')), 'the greeting')
        })
        await watched('the playground', async () => {
            await s.do('click', '.menu-toggle')
            await until(() => s.app.evaluate(() => __appRun.all('.menu-popup button').length > 2), 'the menu')
            await s.do('click', '.menu-popup button:has(.lucide-shell)')
            await until(() => s.app.evaluate(() => __appRun.all('button').some(element => __appRun.text(element) === 'Embedding')), 'the playground')
            await s.app.evaluate(() => __appRun.all('button').find(element => __appRun.text(element) === 'Chat').click())
            await s.idle()
            s.plans.push({ parts: ['PLAYGROUNDREPLY ', '[[preset]] ', ...words('', 20).slice(1)], delayMs: 40 })
            await s.submit('PLAYGROUNDQUESTION [[preset]]')
            await s.shown('PLAYGROUNDREPLY')
            await s.idle()
            await until(async () => (await s.rows()).filter(({ text }) => text.includes('of the preset')).length === 2, 'the rule of the preset')
        }, String.raw`\[\[preset\]\]`, '')
        assert.ok(found['a question and its reply'].shown.includes(7), 'the reply was seen while it streamed')
        const raw = Object.entries(found).flatMap(([name, { spans }]) => spans.filter(({ state }) => state === 'raw').map(span => ({ name, ...span })))
        assert.equal(raw.length, 0, `messages without their display scripts: ${JSON.stringify(raw).slice(0, 1200)}`)
        return found
    }],
]

/** Each answer to a message of this chat has a picture and waits for its release. Returns how often each message was asked for. */
function translates(s, prefix) {
    const name = record => record.text.match(/[A-Z]\d{4}(?=z)/)?.[0]
    s.translation = record => ({ parts: [`[ko:${name(record)}] of a harbour.`], images: [picture], ...(name(record)?.startsWith(prefix) ? { holdAfter: 0 } : {}) })
    return () => {
        const counts = {}
        for (const record of s.provider.requests) if (record.kind === 'translate' && name(record)?.startsWith(prefix)) counts[name(record)] = (counts[name(record)] ?? 0) + 1
        return counts
    }
}
/**
 * Waits until this many messages of the chat show their translation, none of them asked for twice.
 * The app prepares two messages at a time. When it draws the chat again and both of them wait for an answer, the others show after it.
 */
async function translated(s, asked, prefix, count) {
    const again = () => Object.values(asked()).some(times => times > 1)
    const taken = () => {
        const own = s.provider.requests.filter(({ kind, text }) => kind === 'translate' && text.includes(`${prefix}000`))
        return own.filter(({ finished }) => finished).length === count && own.filter(({ held }) => held).length === 2
    }
    await until(async () => again() || taken() || await s.do('count', `[ko:${prefix}`) === count, `${count} translations`)
    await delay(1_000)
    assert.ok(!again(), `a message is asked for again: ${JSON.stringify(asked())}`)
}
/** Answers one message after the other until all four show their translation. The app asks for some at once, and for the next after an answer. */
async function answersFrom(s, asked, prefix, first) {
    for (let shown = first; shown <= 4; shown++) {
        await until(() => s.provider.requests.some(({ held }) => held), 'a request that waits')
        s.provider.release(1)
        await translated(s, asked, prefix, shown)
    }
    assert.deepEqual(asked(), Object.fromEntries(Array.from({ length: 4 }, (_, index) => [token(prefix, index).slice(0, -1), 1])))
}

// Every request costs, so a message that leaves the screen must not be asked for again.
const translations = [
    ['11.1 the picture of a translation draws the messages again that still wait for theirs', async s => {
        const asked = translates(s, 'N')
        await s.at('translated', 'translated-here')
        await delay(3_000)
        const atOnce = Object.keys(asked()).length
        assert.ok(atOnce > 1, 'a message waits while another is answered')
        await s.do('watchRows', 4)
        await answersFrom(s, asked, 'N', 1)
        const { message } = await s.conversation('translated', 'translated-here')
        assert.ok(message.every(({ data }, index) => data.startsWith(token('N', index))), 'the stored texts stay')
        return { atOnce, asked: asked(), rows: await s.do('builtRows') }
    }],
    ['11.2 the chat is left while its messages wait for a translation', async s => {
        const asked = translates(s, 'Q')
        await s.at('translated', 'translated-away')
        await delay(3_000)
        const atOnce = Object.keys(asked()).length
        assert.ok(atOnce > 1, 'a message waits while another is answered')
        await s.openChat('One between', '[ko:R0000]')
        // One answer comes while the chat is away, and the other after it is back.
        s.provider.release(1)
        await delay(2_000)
        await s.pressChat('Four away')
        await translated(s, asked, 'Q', 1)
        await answersFrom(s, asked, 'Q', 2)
        await s.openChat('One between', '[ko:R0000]')
        await s.pressChat('Four away')
        await translated(s, asked, 'Q', 4)
        return { atOnce, asked: asked() }
    }],
]

const edits = [
    ['4.1 an edit of an old message', async s => {
        await s.openCharacter('long', token('A', 1999))
        const before = (await s.conversation('long', 'long-a')).message
        await scrollUp(s, 1900)
        const { message } = await editMessage(s, 1900, 'EDITEDTEXT of an old message.')
        assert.deepEqual(message.map(({ data }, index) => index === 1900 ? '' : data), before.map(({ data }, index) => index === 1900 ? '' : data))
        return {}
    }],
    ['4.2 deleting an old message', async s => {
        await s.at('long', 'long-a')
        if (!(await s.rows()).some(({ index }) => index === 1901)) await scrollUp(s, 1901)
        const done = s.expect()
        await s.press(1901, '.button-icon-remove')
        await s.dialog('Remove this message?', () => s.choose('YES'))
        await done()
        const { message } = await s.stored('long', 'long-a', value => value.length === 1999, 'one message less')
        assert.deepEqual([message[1900].data, message[1901].chatId], ['EDITEDTEXT of an old message.', 'a-1902'])
        await until(async () => (await s.rows()).find(({ index }) => index === 1901)?.text.includes(token('A', 1902)), 'the next message in its place')
        await scrollDown(s)
        return {}
    }],
    ['4.3 the character tabs with the chat open', async s => {
        await s.at('long', 'long-a')
        await s.do('clickText', 'Character')
        const area = () => s.app.evaluate(() => __appRun.all('.risu-sidebar textarea, .rs-sidebar textarea, textarea').findIndex(element => element.value === 'Long Talk speaks plainly.'))
        await until(async () => await area() >= 0, 'the description')
        await s.app.evaluate(() => {
            const element = __appRun.all('textarea').find(entry => entry.value === 'Long Talk speaks plainly.')
            element.focus()
            Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(element, 'Long Talk speaks at length.')
            for (const type of ['input', 'change', 'blur']) element.dispatchEvent(new Event(type, { bubbles: true }))
        })
        await until(async () => (await s.character('long')).desc === 'Long Talk speaks at length.', 'the stored description')
        const at = JSON.stringify((await s.app.evaluate(() => __appRun.rows().at(-1))))
        const from = s.main().length
        await s.do('clickText', 'Chat')
        const result = await exchange(s, { question: 'After the edits.', label: 'EDITSREPLY' })
        const prompt = JSON.stringify(s.main()[from].body.messages)
        assert.ok(prompt.includes('Long Talk speaks at length.'), 'the next send uses the new description')
        return { at, ...result }
    }],
    ['4.5 a command that works on the whole chat', async s => {
        await s.at('long', 'long-a')
        const before = (await s.conversation('long', 'long-a')).message
        const from = s.main().length
        const mark = s.mark()
        await s.submit('/send COMMANDNOTE without a reply.')
        const { message } = await s.stored('long', 'long-a', value => value.length === before.length + 1, 'the message of the command')
        unchanged(message, before)
        assert.deepEqual([last(message).role, last(message).data], ['user', 'COMMANDNOTE without a reply.'])
        await s.shown('COMMANDNOTE')
        await s.idle()
        const wholeReads = s.app.ipc.slice(mark).filter(({ command }) => command === 'pds_read_conversation').length
        await delay(5_000)
        const after = await held(s, 'A')
        holdsLittle(s, after, 'after the command')
        assert.equal(s.main().length, from, 'no provider request')
        return { wholeReads, ...after }
    }],
    ['4.4 everything is there after a restart', async s => {
        await delay(1_000)
        const before = await s.conversation('long', 'long-a')
        const exit = await s.app.restart()
        await s.ready()
        assert.deepEqual(await s.conversation('long', 'long-a'), before)
        assert.equal((await s.character('long')).desc, 'Long Talk speaks at length.')
        await s.openCharacter('long', 'EDITSREPLY')
        await scrollUp(s, 1900)
        await s.shown('EDITEDTEXT')
        assert.equal(await s.do('count', token('A', 1901)), 0)
        return { exit, messages: before.message.length }
    }],
]

/**
 * Types letter by letter into the open text field of a message, then composes a Korean syllable in the middle.
 * The browser inserts each letter, and the field that was opened has to stay. Returns the text of the field.
 */
async function types(s, field, text) {
    await until(() => s.app.evaluate(value => __appRun.all(value).length === 1, field), 'the text field')
    await s.app.evaluate(value => {
        const [element] = __appRun.all(value)
        globalThis.__appRunField = element
        element.focus()
        element.select()
    }, field)
    const holds = async value => assert.deepEqual(await s.app.evaluate(async () => {
        await new Promise(resolve => setTimeout(resolve, 30))
        const element = globalThis.__appRunField
        return { open: element.isConnected, focused: document.activeElement === element, value: element.value }
    }), { open: true, focused: true, value })
    for (let end = 1; end <= text.length; end++) {
        await s.app.evaluate(letter => { document.execCommand('insertText', false, letter) }, text[end - 1])
        await holds(text.slice(0, end))
    }
    const middle = text.indexOf(' ') + 1
    await s.app.evaluate(at => { globalThis.__appRunField.setSelectionRange(at, at) }, middle)
    const typed = syllable => text.slice(0, middle) + syllable + text.slice(middle)
    for (const syllable of ['ㅎ', '하', '한']) {
        await s.app.send('Input.imeSetComposition', { text: syllable, selectionStart: 1, selectionEnd: 1 })
        await delay(100)
        await holds(typed(syllable))
    }
    await s.app.send('Input.insertText', { text: '한' })
    await delay(100)
    await holds(typed('한'))
    return typed('한')
}
const typesWhole = (name, text, grows) => [name, async s => {
    await s.openCharacter('second', token('C', 29))
    const before = (await s.conversation('second', 'second-c')).message
    await s.press(28, '.button-icon-edit')
    const line = await types(s, '[data-chat-index="28"] textarea', text)
    const heights = await s.app.evaluate(async () => {
        const element = globalThis.__appRunField
        const before = element.clientHeight
        element.setSelectionRange(element.value.length, element.value.length)
        for (const letter of '\n1\n2\n3\n4\n5\n6') document.execCommand('insertText', false, letter)
        await new Promise(resolve => setTimeout(resolve, 100))
        return { before, after: element.clientHeight, open: element.isConnected && document.activeElement === element }
    })
    assert.ok(heights.open && (!grows || heights.after > heights.before + 60), `the field grows: ${JSON.stringify(heights)}`)
    await s.press(28, '.button-icon-edit')
    await s.shown(text.split(' ')[0])
    const { message } = await s.stored('second', 'second-c', value => value[28].data === `${line}\n1\n2\n3\n4\n5\n6`, 'the typed message')
    unchanged(message.toSpliced(28, 1), before.toSpliced(28, 1))
    return { heights, data: message[28].data }
}]

const typing = [
    typesWhole('12.1 a message is typed anew', 'TYPEDWHOLE in one field.', true),
    ['12.2 a part of a message is typed anew', async s => {
        await s.at('second', 'second-c')
        const before = (await s.conversation('second', 'second-c')).message
        const over = () => s.app.evaluate(() => {
            const { x, y, width, height } = document.querySelector('[data-chat-index="29"] .chattext p').getBoundingClientRect()
            document.dispatchEvent(new MouseEvent('mousemove', { clientX: x + Math.min(width / 2, 40), clientY: y + Math.min(height / 2, 8), bubbles: true }))
            return __appRun.all('.partial-edit-btn-edit').length === 1
        })
        await until(over, 'the button of the part')
        await s.do('click', '.partial-edit-btn-edit')
        const line = await types(s, '.partial-edit-textarea', 'TYPEDPART in one field.')
        await s.do('click', '.partial-edit-save-btn')
        await s.shown('TYPEDPART')
        const { message } = await s.stored('second', 'second-c', value => value[29].data.includes(line), 'the typed part')
        unchanged(message.toSpliced(29, 1), before.toSpliced(29, 1))
        return { data: message[29].data }
    }],
]

const memory = [
    ['5.1 a HypaV3 summary', async s => {
        const result = await exchange(s, { character: 'memory', chat: 'memory-g', question: 'What do you remember?', label: 'MEMORYREPLY' })
        const chat = await s.conversation('memory', 'memory-g')
        const kinds = {}
        for (const { kind } of s.provider.requests) kinds[kind] = (kinds[kind] ?? 0) + 1
        assert.ok(chat.hypaV3Data?.summaries?.length > 0, 'the summaries are stored')
        assert.ok(JSON.stringify(s.main().at(-1).body.messages).includes('Synthetic summary'), 'the send uses a summary')
        return { ...result, kinds, summaries: chat.hypaV3Data.summaries.length }
    }],
    ['5.2 a second send keeps the summaries', async s => {
        const before = (await s.conversation('memory', 'memory-g')).hypaV3Data.summaries.length
        const result = await exchange(s, { character: 'memory', chat: 'memory-g', question: 'And now?', label: 'SECONDMEMORY' })
        const after = (await s.conversation('memory', 'memory-g')).hypaV3Data.summaries.length
        assert.ok(after >= before)
        return { ...result, before, after }
    }],
    ['5.3 a Lua trigger with dialogs', async s => {
        await s.at('dialogs', 'dialogs-chat')
        const mark = s.mark()
        const done = s.expect()
        s.plans.push({ parts: words('LUAREPLY', 4), delayMs: 40 })
        await s.submit('Ask me something.')
        await s.dialog('Keep the synthetic reply?', () => s.choose('YES'), 60_000)
        await s.dialog('Name the synthetic reply', async () => { await s.do('fill', '#alert-input', 'Beacon'); await s.choose('OK') })
        await done()
        await s.idle()
        const chat = await s.stored('dialogs', 'dialogs-chat', value => value.length === 8 && last(value).data.includes('(named Beacon)'), 'the reply that the trigger changed')
        assert.deepEqual([chat.scriptstate.$kept, chat.scriptstate.$named], ['true', 'Beacon'])
        await s.shown('(named Beacon)')
        const { counts, reserved } = await s.evidence(mark)
        return { stored: last(chat.message).data, counts, reserved }
    }],
    ['5.4 memory and variables after a restart', async s => {
        await delay(1_000)
        const before = [await s.conversation('memory', 'memory-g'), await s.conversation('dialogs', 'dialogs-chat')]
        await s.app.restart()
        await s.ready()
        assert.deepEqual([await s.conversation('memory', 'memory-g'), await s.conversation('dialogs', 'dialogs-chat')], before)
        return {}
    }],
]

/** The picture beside the chat, once it is the expected one. */
const view = (s, source, label) => until(() => s.app.evaluate(value => __appRun.all('.box .image-container img').some(image => value.startsWith('data:')
    ? image.src === value && image.naturalWidth === 1 : image.src.endsWith(`/${value}`)), source), label)
/** What the plugin with hooks added to a request. */
export const hooked = ({ body }) => body.messages.filter(({ content }) => String(content).startsWith('HOOKED-')).map(({ content }) => content)
const followUps = s => s.provider.requests.filter(({ kind }) => kind === 'emotion' || kind === 'image prompt' || kind === 'image')

const views = [
    ['6.1 a plugin with hooks and an emotion view', async s => {
        await until(() => s.app.evaluate(() => document.querySelectorAll('iframe[data-risu-plugin-frame]').length === 1), 'the plugin')
        await s.at('emotive', 'emotive-chat')
        await view(s, emotions.neutral, 'the first emotion')
        const result = await exchange(s, { character: 'emotive', chat: 'emotive-chat', question: 'How do you feel?', label: 'EMOTIVEREPLY' })
        await view(s, emotions.happy, 'the emotion that the hook answered')
        assert.deepEqual(followUps(s).map(({ kind }) => kind), ['emotion'])
        assert.deepEqual([hooked(s.main().at(-1)), hooked(followUps(s)[0])], [['HOOKED-model'], ['HOOKED-emotion']])
        return { ...result, consents: s.consents }
    }],
    ['6.2 a plugin with hooks and an image view', async s => {
        const from = followUps(s).length
        const result = await exchange(s, { character: 'painted', chat: 'painted-chat', question: 'What do you see?', label: 'PAINTEDREPLY' })
        await view(s, `data:image/png;base64,${picture}`, 'the picture')
        const [prompt, image, ...more] = followUps(s).slice(from)
        assert.deepEqual([prompt.kind, image.kind, more.length], ['image prompt', 'image', 0])
        assert.deepEqual([hooked(s.main().at(-1)), hooked(prompt)], [['HOOKED-model'], ['HOOKED-submodel']])
        assert.equal(image.body.prompt, 'painting of a hooked harbour')
        return result
    }],
    ['6.3 the replies are stored and nothing is requested again after a restart', async s => {
        await delay(1_000)
        const requests = s.provider.requests.length
        const before = [await s.conversation('emotive', 'emotive-chat'), await s.conversation('painted', 'painted-chat')]
        await s.app.restart()
        await s.ready()
        await s.at('painted', 'painted-chat')
        await s.shown('PAINTEDREPLY')
        await s.at('emotive', 'emotive-chat')
        await s.shown('EMOTIVEREPLY')
        await delay(2_000)
        assert.deepEqual([await s.conversation('emotive', 'emotive-chat'), await s.conversation('painted', 'painted-chat')], before)
        assert.equal(s.provider.requests.length, requests)
        return { consents: s.consents }
    }],
]

const images = [
    ['9.1 a reply with images', async s => {
        await s.at('second', 'second-c')
        const before = (await s.conversation('second', 'second-c')).message
        const mark = s.mark()
        s.plans.push({ parts: ['IMAGEREPLY '], images: [picture, pixel(200, 0, 0)] })
        await s.submit('What does it look like?')
        await s.shown('IMAGEREPLY')
        await s.idle()
        const { message } = await s.stored('second', 'second-c', value => value.length === before.length + 2, 'the stored reply')
        unchanged(message, before)
        assert.match(last(message).data, /^IMAGEREPLY(?:\s+\{\{inlayeddata::[^}]+\}\}){2}$/)
        await imagesOf(s, 'IMAGEREPLY', 2)
        const { counts } = await s.ranOnRoute(mark)
        return { stored: last(message).data, counts }
    }],
    ['9.2 the images are there after a restart', async s => {
        await s.app.restart()
        await s.ready()
        await s.at('second', 'second-c')
        return { sources: await imagesOf(s, 'IMAGEREPLY', 2) }
    }],
]
/** The images that the message with this text shows, once all are drawn. */
export const imagesOf = (s, text, count) => until(() => s.app.evaluate((value, wanted) => {
    const shown = __appRun.all('.chattext').filter(element => element.textContent.includes(value)).flatMap(element => __appRun.all('img', element))
    return shown.length === wanted && shown.every(image => image.complete && image.naturalWidth === 1) && shown.map(image => image.currentSrc.slice(0, 60))
}, text, count), `${count} images in ${text}`)

/** A reply that asks for a tool once. `approve` answers the question that a program on this computer brings. */
async function toolReply(s, tool, result, marker, approve) {
    await s.at('second', 'second-c')
    const before = (await s.conversation('second', 'second-c')).message
    const mark = s.mark()
    const from = s.main().length
    s.plans.push({ tool: { name: tool, arguments: { harbour: 'north' } } }, { parts: words(marker, 6) })
    await s.do('watch', marker)
    await s.submit('How deep is it?')
    const notice = await approve?.()
    await s.request(from, 2)
    await s.shown(marker)
    await s.idle()
    const { message } = await s.stored('second', 'second-c', value => value.length === before.length + 2 && last(value).data.includes('end.'), 'the stored reply')
    unchanged(message, before)
    assert.equal(total(message, marker), 1)
    const [first, second, ...more] = s.main().slice(from)
    assert.equal(more.length, 0)
    assert.deepEqual(first.body.tools?.map(({ function: { name } }) => name), [tool])
    // The request also holds the calls of earlier replies.
    const results = ({ body }) => body.messages.filter(({ role }) => role === 'tool').map(({ content }) => content)
    assert.deepEqual(results(second), [...results(first), result])
    const seen = await s.do('watched')
    assert.ok(seen.every(({ count }) => count <= 1), `the reply is never shown twice: ${JSON.stringify(seen)}`)
    const { counts } = await s.ranOnRoute(mark)
    return { stored: last(message).data, notice, counts }
}

const cards = [
    ['7.1 a Lua button of a card', async s => {
        await s.at('pressed', 'pressed-chat')
        await s.shown('A card')
        const mark = s.mark()
        await s.do('click', '[risu-btn="ring"]')
        const chat = await s.stored('pressed', 'pressed-chat', (value, whole) => whole.scriptstate.$rung === 'ring' && value[0].data.endsWith('(rung)'), 'what the button changed')
        assert.equal(chat.message.length, 7)
        await s.shown('rung ring')
        return { counts: (await s.evidence(mark)).counts }
    }],
    ['7.2 a trigger button of a card', async s => {
        const mark = s.mark()
        await s.do('click', '[risu-trigger="tap"]')
        await s.stored('pressed', 'pressed-chat', (_, whole) => whole.scriptstate.$tapped === 'yes', 'the variable of the trigger')
        await s.shown('tapped yes')
        return { counts: (await s.evidence(mark)).counts }
    }],
    ['7.3 a form of a card', async s => {
        const mark = s.mark()
        await s.do('click', '[risu-form="note"] button')
        await s.stored('pressed', 'pressed-chat', (_, whole) => whole.scriptstate.$noted === 'note-anchor', 'the variable of the form')
        await s.shown('noted note-anchor')
        return { counts: (await s.evidence(mark)).counts }
    }],
    ['7.4 a reply that calls an MCP tool', async s => {
        const evidence = await toolReply(s, 'depth', 'SOUNDED north', 'SOUNDINGREPLY')
        assert.equal(s.provider.requests.filter(({ kind, body }) => kind === 'mcp' && body?.method === 'tools/call').length, 1, 'the tool ran once')
        return evidence
    }],
    ['7.5 buttons and the reply after a restart', async s => {
        await delay(1_000)
        const before = [await s.conversation('pressed', 'pressed-chat'), await s.conversation('second', 'second-c')]
        await s.app.restart()
        await s.ready()
        await s.at('pressed', 'pressed-chat')
        await s.shown('rung ring tapped yes noted note-anchor')
        assert.deepEqual([await s.conversation('pressed', 'pressed-chat'), await s.conversation('second', 'second-c')], before)
        return {}
    }],
    ['7.8 a button and a form of a reply that is still written', async s => {
        await s.at('pressed', 'pressed-chat')
        const { message: before } = await s.conversation('pressed', 'pressed-chat')
        const question = 'Another card, please.', parts = ['WRITTENCARD ', 'with [[buttons]] ', ...words('and', 6)]
        const from = s.main().length, mark = s.mark()
        s.plans.push({ parts, holdAfter: 4 })
        await s.submit(question)
        const request = await s.request(from)
        await until(() => request.held, 'the held stream')
        const press = (selector, word) => until(() => s.app.evaluate((control, text) => {
            const [row] = __appRun.all('.chattext').filter(element => element.textContent.includes('WRITTENCARD'))
            const [found] = row ? __appRun.all(control, row) : []
            if (found && text) row.querySelector('input[name="word"]').value = text
            found?.click()
            return !!found
        }, selector, word), `the control ${selector} in the reply`)
        await press('[risu-btn="ring"]')
        await s.stored('pressed', 'pressed-chat', value => value[0].data === `${before[0].data} (rung)`, 'what the button changed')
        await press('[risu-form="note"] button', 'lantern')
        await s.stored('pressed', 'pressed-chat', (_, whole) => whole.scriptstate.$noted === 'note-lantern', 'the variable of the form')
        const both = () => until(async () => await s.do('count', 'noted note-lantern') === 2, 'the word of the form on both cards')
        await both()
        assert.ok(request.held && !request.closed, 'the reply is still written')
        s.provider.release()
        await s.idle()
        const { message } = await s.stored('pressed', 'pressed-chat', value => value.length === before.length + 2 && last(value).data.trim() === parts.join('').trim(), 'the whole reply')
        unchanged(message.slice(1), [...before.slice(1), { ...message.at(-2), data: question }])
        assert.equal(message[0].data, `${before[0].data} (rung)`)
        await both()
        return { counts: (await s.ranOnRoute(mark)).counts }
    }],
    ['7.9 a card works on a question while another chat is written', async s => {
        if (s.route !== 'native') return { skipped: true }
        const { message } = await s.conversation('second', 'second-c')
        await s.at('working', 'working-chat')
        const mark = s.mark()
        const writes = async () => {
            const stage = await until(() => s.app.ipc.slice(mark).find(({ command }) => command === 'native_script_input'), 'the card at work')
            const { revision } = await s.app.invoke('pds_commit', { assetAliases: [], commit: { expectedRevision: await s.app.invoke('pds_read_revision'),
                conversations: [{ type: 'replace-range', characterId: 'second', conversationId: 'second-c', start: message.length, deleteCount: 0,
                    messages: [{ role: 'user', data: 'WRITTENASIDE without a reply.', chatId: 'c-aside', time: 1 }] }] } })
            assert.equal(stage.answer, undefined, 'the card still works on the question')
            return revision
        }
        const [result, written] = await Promise.all([exchange(s, { character: 'working', chat: 'working-chat', question: 'What did you work on?', label: 'WORKEDREPLY' }), writes()])
        assert.equal((await s.conversation('working', 'working-chat')).scriptstate.$asked, 'xx', 'the card worked once')
        const aside = await s.conversation('second', 'second-c')
        unchanged(aside.message, message)
        assert.equal(aside.message.length, message.length + 1)
        await s.at('second', 'second-c')
        await s.shown('WRITTENASIDE')
        return { written, counts: result.counts }
    }],
]

const localTools = [
    ['7.6 a reply that calls a tool of a local program', s => toolReply(s, 'tide', 'TIDE north', 'TIDEREPLY', async () => {
        const done = s.expect()
        const notice = await s.dialog('Registering this MCP runs the program', () => s.choose('YES'))
        await s.noDialog()
        await done()
        return notice
    })],
    ['7.7 the program keeps its approval after a restart', async s => {
        await delay(1_000)
        await s.app.restart()
        await s.ready()
        return toolReply(s, 'tide', 'TIDE north', 'AGAINREPLY')
    }],
]

/**
 * The process ends inside a receive, which the reply of a send starts for a row that waits. The next start finishes it,
 * stores an edit and closes.
 */
async function interrupted(s, command, answered, question, name, whileEnded) {
    await s.at('second', 'second-c')
    const from = s.main().length
    s.plans.push({ parts: words(`${name}BEFORE`, 4), holdAfter: 2 })
    const done = s.expect()
    await s.submit(question)
    const request = await s.request(from)
    await until(() => request.held, 'the held stream')
    leaveReceivedRow(s)
    const { reached } = await s.app.endAt(command, answered)
    s.provider.release()
    await reached
    whileEnded?.()
    const mark = s.mark()
    await s.app.launch()
    await s.ready()
    const open = ({ state, damaged }) => damaged || receiving.includes(state.phase)
    await until(async () => !(await s.app.invoke('pds_native_receive_recover')).some(open), 'no open receive')
    await done()
    const calls = s.app.ipc.slice(mark)
    const found = calls.find(({ command }) => command === 'pds_native_receive_recover')?.result
    const busy = calls.filter(({ answer, result }) => answer === 'error' && ['commit-busy', 'library-operation-busy'].includes(result?.code)).map(({ command }) => command)
    const { message } = await s.conversation('second', 'second-c')
    const reply = total(message, `${name}BEFORE`)
    // An edit is stored, and still there after an ordinary close.
    await s.at('second', 'second-c')
    await exchange(s, { character: 'second', chat: 'second-c', question: `${question} Again.`, label: `${name}AFTER` })
    const before = await conversations(s)
    await delay(1_000)
    const exit = await s.app.restart()
    await s.ready()
    assert.deepEqual(await conversations(s), before)
    return { found: found?.map(({ state, finished, damaged }) => ({ phase: state.phase, outcome: state.outcome, finished, damaged })), busy, reply, exit,
        messages: Object.fromEntries(Object.entries(before).map(([id, messages]) => [id, messages.length])) }
}
const receiving = ['admitting', 'producing', 'finalizing']
async function conversations(s) {
    const found = {}
    for (const { chaId, chats } of s.library.characters) for (const { id } of chats) found[id] = (await s.conversation(chaId, id)).message
    return found
}

const receives = [
    ['8.1 the process ends right after a receive began', async s => {
        const seeded = Object.fromEntries(s.library.characters.flatMap(({ chats }) => chats.map(({ id, message }) => [id, message.length])))
        const result = await interrupted(s, 'pds_native_receive_begin', true, 'Question before the end.', 'FIRST')
        assert.ok(result.found?.some(({ phase }) => receiving.includes(phase)), `the receive was open: ${JSON.stringify(result.found)}`)
        const { 'second-c': changed, ...others } = result.messages
        const { 'second-c': first, ...expected } = seeded
        assert.deepEqual(others, expected, 'every other chat keeps its messages')
        assert.equal(changed, first + 4)
        assert.equal(result.reply, 1)
        return result
    }],
    ['8.2 the process ends between two steps of a receive', async s => {
        const result = await interrupted(s, 'pds_native_receive_advance', true, 'Question between two steps.', 'SECOND')
        assert.ok(result.found?.some(({ phase }) => receiving.includes(phase)), `the receive was open: ${JSON.stringify(result.found)}`)
        return result
    }],
    ['8.3 the process ends while a receive begins', s => interrupted(s, 'pds_native_receive_begin', false, 'Question at the beginning.', 'THIRD')],
    ['8.4 the records of an open receive are damaged while the app is closed', async s => {
        const result = await interrupted(s, 'pds_native_receive_begin', true, 'Question before the open damage.', 'FOURTH', () => damageReceive(s))
        assert.ok(result.found?.some(({ damaged }) => damaged), `the receive was damaged: ${JSON.stringify(result.found)}`)
        return result
    }],
    ['8.5 the records of a closed receive are damaged while the app is closed', async s => {
        const result = await interrupted(s, 'pds_native_receive_acknowledge_delivery', true, 'Question before the closed damage.', 'FIFTH', () => damageReceive(s))
        assert.ok(result.found?.some(({ damaged }) => damaged), `the receive was damaged: ${JSON.stringify(result.found)}`)
        return result
    }],
]
/** Leaves a row of an earlier receive to clear away, because the app receives nothing when no row waits. */
function leaveReceivedRow(s) {
    const library = new DatabaseSync(join(s.app.data, 'persistent', 'persistent.sqlite'), { timeout: 10_000 })
    try {
        library.prepare(`INSERT INTO lww_receive_rows VALUES('earlier','["root","language"]','{}','{}','done')`).run()
    } finally {
        library.close()
    }
}
/** Takes the library's own record of the kept receive away, as a damaged file would. */
function damageReceive(s) {
    const library = new DatabaseSync(join(s.app.data, 'persistent', 'persistent.sqlite'))
    try {
        const { changes } = library.prepare("DELETE FROM app_kv WHERE key GLOB '__risunest_receive_v1__:operation:*:manifest'").run()
        assert.equal(changes, 1)
    } finally { library.close() }
}

/** Each write works on the whole chat, which the page must let go of again. */
const writes = [
    ['10.1 commands and a plugin write to a chat of 2,000 messages, without and with an emotion view', async s => {
        await until(() => s.app.evaluate(() => document.querySelectorAll('iframe[data-risu-plugin-frame]').length === 1), 'the plugin')
        const kinds = [
            ['/send', () => s.submit('/send COMMANDNOTE without a reply.'), texts => [...texts, 'COMMANDNOTE without a reply.']],
            ['/cut', () => s.submit('/cut 1-9999'), texts => texts.slice(1)],
            ['/del', () => s.submit('/del 1500'), texts => texts.slice(-1500)],
            ['a plugin', () => s.menu('Append a note'), texts => [...texts, 'PLUGINNOTE without a reply.']],
        ]
        const found = {}
        for (const [character, chat, prefix] of [['long', 'long-a', 'A'], ['feeling', 'feeling-long', 'L']]) for (const [kind, write, expected] of kinds) {
            await s.at('second', 'second-c')
            await s.at(character, chat)
            await atRest(s)
            const texts = expected((await s.conversation(character, chat)).message.map(({ data }) => data))
            const opened = await held(s, prefix)
            const done = s.expect()
            await write()
            if (kind === 'a plugin' && character === 'long') await s.dialog('requesting permission to modify your database', () => s.choose('YES'))
            const { message } = await s.stored(character, chat, value => value.length === texts.length && last(value).data === texts.at(-1), `the write of ${kind}`)
            await done()
            assert.deepEqual(message.map(({ data }) => data), texts)
            await s.shown(texts.at(-1))
            await s.idle()
            await atRest(s)
            found[`${character}, ${kind}`] = { opened, written: await held(s, prefix) }
        }
        const counts = Object.entries(found).map(([name, { opened, written }]) => `${name}: ${opened.held} opened, ${written.held} written`)
        const by = Object.values(found).flatMap(({ opened, written }) => [opened.by?.[0], written.by?.[0]]).filter(Boolean)
        if (s.route === 'native') assert.equal(by.length, 0, `the page still holds a chat (${counts.join('; ')}): ${by.join(' | ')}`)
        return found
    }],
    ['10.2 a command beside the pictures of the character', async s => {
        await s.at('second', 'second-c')
        await s.at('feeling', 'feeling-long')
        await s.do('clickText', 'Character')
        const tab = 'button:has(> svg.lucide-smile)'
        await until(() => s.app.evaluate(selector => __appRun.all(selector).length === 1, tab), 'the tabs of the character')
        await s.do('click', tab)
        // The portrait, the other picture and the button that adds one.
        await until(() => s.app.evaluate(() => __appRun.all('.h-24.w-24').length === 3), 'the pictures')
        await atRest(s)
        const { message } = await s.conversation('feeling', 'feeling-long')
        const opened = await held(s, 'L')
        await s.submit('/send PICTURENOTE without a reply.')
        await s.stored('feeling', 'feeling-long', value => value.length === message.length + 1, 'the note')
        await s.shown('PICTURENOTE')
        await s.idle()
        await atRest(s)
        const written = await held(s, 'L')
        await s.do('clickText', 'Chat')
        await atRest(s)
        const closed = await held(s, 'L')
        for (const [when, found] of [['with the pictures', opened], ['after the command beside them', written], ['after they were closed', closed]]) holdsLittle(s, found, when)
        return { opened, written, closed }
    }],
    ['10.3 a command that leaves no message', async s => {
        await s.at('second', 'second-c')
        await s.at('long', 'long-a')
        await atRest(s)
        // The range names what stays, up to and without its end.
        await s.submit('/cut 0-0')
        await s.stored('long', 'long-a', value => value.length === 0, 'the chat without messages')
        await until(async () => (await s.rows()).every(({ index }) => index < 0), 'the greeting alone')
        await s.idle()
        await atRest(s)
        const after = await held(s, 'A')
        holdsLittle(s, after, 'after the command')
        await s.submit('/send FIRSTNOTE without a reply.')
        const { message } = await s.stored('long', 'long-a', value => value.length === 1, 'the first message')
        assert.equal(message[0].data, 'FIRSTNOTE without a reply.')
        await s.shown('FIRSTNOTE')
        assert.equal((await s.conversation('long', 'long-b')).message.length, 40, 'the other chat stays')
        return after
    }],
]

export const hypa = origin => ({
    hypaV3: true, hypaV3PresetId: 0, hypaModel: 'custom', hypaCustomSettings: { url: `${origin}/v1/embeddings`, key: 'sk-synthetic', model: 'app-run-embedding' },
    hypaV3Presets: [{ name: 'Synthetic memory', settings: { summarizationModel: 'subModel', summarizationPrompt: 'SUMMARY-PROMPT: summarize the history.',
        reSummarizationPrompt: '', memoryTokensRatio: 0.3, extraSummarizationRatio: 0, maxChatsPerSummary: 6, recentMemoryRatio: 0.5, similarMemoryRatio: 0.5,
        enableSimilarityCorrection: false, preserveOrphanedMemory: false, processRegexScript: false, doNotSummarizeUserMessage: false,
        summaryChunkSeparator: '\n\n', useExperimentalImpl: false, summarizationRequestsPerMinute: 1000, summarizationMaxConcurrent: 1,
        embeddingRequestsPerMinute: 1000, embeddingMaxConcurrent: 1, alwaysToggleOn: true, queryChatCount: 3 } }],
})

const presetRegex = [{ comment: 'preset', type: 'editdisplay', in: '\\[\\[preset\\]\\]', out: 'of the preset', flag: 'g', ableFlag: true }]

/**
 * Runs the export `act` beside a reply, on the page of the sidebar that `open` shows before the send. The reply still
 * arrives after the export, or its last commit comes `between` the preparations of the page and the start of the job.
 * It ends stored as it was sent, and what `act` asked of the app was not refused.
 */
async function besideStream(s, label, act, open, between) {
    await s.at('kept', 'kept-chat')
    await open?.()
    const { message: before } = await s.conversation('kept', 'kept-chat')
    const question = `Question ${before.length} beside an export.`
    const plan = { parts: words(label, 600), delayMs: 250 }
    const from = s.main().length, mark = s.mark()
    s.plans.push(plan)
    await s.submit(question)
    const request = await s.request(from)
    await s.shown(label)
    const whole = () => s.stored('kept', 'kept-chat', value => value.length === before.length + 2 && last(value).data.trim() === plan.parts.join('').trim(), 'the whole reply')
    const parts = [request.sent]
    const done = s.expect()
    let result, stored = [...before, { data: question }]
    const step = 'native_file_job_start', hold = between ? await s.app.holdAt([step]) : undefined
    s.beforeJob = hold && (async () => {
        await hold.held(step)
        plan.delayMs = 0
        stored = (await whole()).message
        await hold.release(step)
    })
    try {
        result = await act({ label, texts: () => stored.map(({ data }) => data) })
        parts.push(request.sent)
        if (!between) assert.ok(parts[1] > parts[0] && !request.finished && !request.closed, 'the reply still arrives after the export')
    } catch (error) {
        await hold?.release(step).catch(() => {})
        throw error
    } finally { plan.delayMs = 0; s.beforeJob = undefined }
    await s.idle()
    const { message } = await whole()
    unchanged(message.slice(0, -1), [...before, { ...message.at(-2), data: question }])
    await done()
    const refused = s.app.ipc.slice(mark).filter(({ answer }) => answer === 'error').map(({ command, result: reason }) => ({ command, reason }))
    // The page asks for a revision and writes a commit again when a commit of the reply came first.
    const raced = refused.filter(({ command, reason }) => /^pds_(acquire_revision|commit)$/.test(command) && reason?.code === 'revision-conflict')
    assert.deepEqual(refused.filter(call => !raced.includes(call)), [])
    return { ...result, parts: parts.join(' to '), raced: raced.length, counts: (await s.ranOnRoute(mark)).counts }
}

/** What `start` presses asks where to save. Cancelled there, no export starts, and nothing on the screen says that one ended. */
async function dismissed(s, { start, ended }) {
    const from = s.mark()
    await start()
    const noted = await s.app.evaluate(() => __appRun.dialogs.length)
    await s.app.saveDialog({ cancel: true })
    await delay(1_000)
    assert.deepEqual(s.app.ipc.slice(from).filter(({ command, args }) => command === 'native_file_job_start' && args.request.destination).map(({ args }) => args.request.kind), [])
    assert.deepEqual(await s.app.evaluate((first, value) => __appRun.dialogs.slice(first).filter(({ text }) => text.includes(value)), noted, ended), [])
}

/** The file that the app writes for what `start` presses on the screen. It goes away again. */
async function exported(s, { start, ended, button }) {
    const from = s.mark()
    await start()
    await s.app.saveDialog()
    await s.beforeJob?.()
    await s.dialog(ended, button && (() => s.choose(button)), 60_000)
    const calls = s.app.ipc.slice(from).filter(({ command, args }) => command === 'native_file_job_start' && args.request.destination)
    assert.equal(calls.length, 1, `one export: ${JSON.stringify(calls.map(({ args }) => args.request.kind))}`)
    const { kind, destination } = calls[0].args.request
    const bytes = readFileSync(destination)
    rmSync(destination)
    return { bytes, file: { kind, name: basename(destination).replace(/\d/g, '0'), bytes: bytes.length } }
}

/** Presses a button of the dialog that shows this text. Another dialog can lie under it. */
const chooseIn = (s, text, label) => s.app.evaluate((value, name) => __appRun.clickText(name, __appRun.modals().filter(modal => __appRun.text(modal).includes(value)).at(-1)), text, label)

const exportedChat = (s, format) => exported(s, {
    ended: 'Successfuly exported', button: 'OK',
    start: async () => {
        await s.app.evaluate(() => {
            const rows = __appRun.all('button[data-risu-chat-idx]').filter(element => __appRun.text(element).includes('Kept chat'))
            if (rows.length !== 1) throw new Error(`${rows.length} rows of the chat`)
            rows[0].querySelector('[role="button"][aria-label="Chat Options"]').click()
        })
        await s.dialog('Export', () => s.choose('Export'))
        await s.dialog(`Export as ${format}`, () => s.choose(`Export as ${format}`))
    },
})

const sidebarTab = (s, name) => s.app.evaluate(value => __appRun.clickText(value, document.querySelector('.risu-sidebar-tabs')), name)
/** The settings of the character open only before a reply starts. They stay open while it arrives. */
const characterPage = (s, icon) => async () => {
    await sidebarTab(s, 'Character')
    await until(() => s.app.evaluate(() => __appRun.all('.risu-charconfig-tabs').length === 1), 'the settings of the character')
    await s.do('click', `.risu-charconfig-tabs button:has(> svg.lucide-${icon})`)
}

const exportedCard = (s, format) => exported(s, {
    ended: 'Export completed.', button: 'Close',
    start: async () => {
        await s.do('clickText', 'Export Character')
        await s.dialog('Character Card V3', () => s.choose('Character Card V3'))
        await until(() => s.app.evaluate(value => {
            const select = __appRun.modals().flatMap(modal => __appRun.all('select', modal))[0]
            if (!select) return false
            select.value = value
            select.dispatchEvent(new Event('change', { bubbles: true }))
            return select.value === value
        }, format), 'the format of the card')
        await s.choose('Export')
    },
})
const isKept = ({ spec, data }) => assert.deepEqual([spec, data.name, data.description, data.first_mes],
    ['chara_card_v3', 'Keeper', 'Keeper speaks plainly.', 'Greeting of Keeper.'])

/** Each export: what it does, a name for its replies, the export with its proof, and the page that it needs. */
const kinds = [
    ['a chat is exported as JSON', 'JSON', async (s, { texts }) => {
        const { bytes, file } = await exportedChat(s, 'JSON')
        const { type, data } = JSON.parse(bytes.toString('utf8'))
        assert.equal(type, 'risuChat')
        // The reply is in the file once it is whole.
        assert.deepEqual(data.message.map(value => value.data), texts())
        return { file }
    }],
    ['a chat is exported as text', 'TEXT', async (s, { label, texts }) => {
        const { bytes, file } = await exportedChat(s, 'TXT')
        const text = bytes.toString('utf8')
        let at = 0
        for (const data of texts()) {
            at = text.indexOf(data, at)
            assert.ok(at >= 0, `the text has ${data.slice(0, 40)}`)
            at += data.length
        }
        assert.equal(text.includes(label), last(texts()).includes(label), 'the text has the reply once it is whole')
        return { file }
    }],
    ['a character is exported as a JSON card', 'CARD', async s => {
        const { bytes, file } = await exportedCard(s, 'json')
        isKept(JSON.parse(bytes.toString('utf8')))
        await sidebarTab(s, 'Chat')
        return { file }
    }, s => characterPage(s, 'share-2')],
    ['a character is exported as a PNG card', 'PNG', async s => {
        const { bytes, file } = await exportedCard(s, 'png')
        isKept(pngCard(bytes))
        const image = value => pngChunks(value).filter(({ type }) => type !== 'tEXt').map(({ type, data }) => [type, data.toString('hex')])
        assert.deepEqual(image(bytes), image(Buffer.from(pictures.portrait.data, 'base64')), 'the portrait of the character')
        await sidebarTab(s, 'Chat')
        return { file }
    }, s => characterPage(s, 'share-2')],
    ['the open preset is exported', 'PRESET', async s => {
        await openSettings(s)
        await s.do('clickText', 'Change')
        await until(() => s.app.evaluate(() => __appRun.all('button[title="Preset actions"]').length === 1), 'the preset in the list')
        await s.do('click', 'button[title="Preset actions"]')
        const way = {
            ended: 'Successfuly exported', button: 'OK',
            start: async () => {
                await s.choose('Export')
                await s.dialog('Risupreset', () => chooseIn(s, 'Risupreset', 'Risupreset'))
                await chooseIn(s, 'Risupreset', 'Export')
            },
        }
        await dismissed(s, way)
        const { bytes, file } = await exported(s, way)
        await s.app.evaluate(() => __appRun.modals().at(-1).querySelector('button[title="Cancel"]').click())
        await s.noDialog()
        await closeSettings(s)
        const { name, mainPrompt, proxyKey } = await risupPreset(bytes)
        assert.deepEqual([name, mainPrompt, proxyKey], ['Synthetic preset', 'Synthetic main prompt.', ''])
        return { file }
    }],
    ['a module is exported', 'MODULE', async s => {
        await openSettings(s, 'Modules')
        const { bytes, file } = await exported(s, {
            ended: 'Export completed.', button: 'Close',
            start: async () => {
                await s.do('click', `[data-item="${keptModule.id}"] button[aria-label="${keptModule.name} More"]`)
                await until(() => s.app.evaluate(() => { __appRun.clickText('Download', document.querySelector('dialog[open]')); return true }), 'the export in the menu of the module')
                await s.dialog('RisuM (Legacy)', () => s.choose('CharX (Recommended)'))
            },
        })
        await closeSettings(s)
        const { card, module } = charxModule(bytes)
        assert.equal(card.data.name, keptModule.name)
        assert.deepEqual(module.lorebook.map(({ comment, content }) => [comment, content]), keptModule.lorebook.map(({ comment, content }) => [comment, content]))
        return { file }
    }],
    ['a picture of the gallery is saved', 'PICTURE', async s => {
        await s.app.evaluate(() => __appRun.clickText('Gallery', document.querySelector('.risu-charconfig-tabs').parentElement))
        await until(() => s.app.evaluate(() => __appRun.all('.asset-tabs button').length === 3), 'the gallery')
        await s.do('click', '.asset-tabs button:nth-child(2)')
        await until(() => s.app.evaluate(() => __appRun.all('[data-gallery-index]').map(element => element.ariaLabel).join() === 'glad'), 'the picture')
        await s.do('click', '[data-gallery-index]')
        await until(() => s.app.evaluate(() => __appRun.all('.viewer').length === 1), 'the open picture')
        const { bytes, file } = await exported(s, { ended: 'The file was saved.', start: () => s.do('clickText', 'Download') })
        assert.equal(bytes.toString('base64'), pictures.glad.data)
        await s.do('click', '.viewer button[aria-label="Close"]')
        await s.do('click', '.asset-close')
        await s.noDialog()
        await sidebarTab(s, 'Chat')
        return { file }
    }, s => characterPage(s, 'smile')],
]
const exports = [
    ...[['BESIDE', 'while a reply arrives', false], ['STORED', 'as a reply is stored', true]].flatMap(([prefix, when, between], round) =>
        kinds.map(([what, name, act, open], index) => [`13.${round * kinds.length + index + 1} ${what} ${when}`,
            s => besideStream(s, `${prefix}${name}`, beside => act(s, beside), open?.(s), between)])),
    ['13.15 all chats are exported as a dataset', async s => {
        const done = s.expect()
        await openSettings(s, 'Account & Files')
        const way = { ended: 'Export completed.', button: 'Close', start: () => s.do('clickText', 'Export Save as Dataset') }
        await dismissed(s, way)
        await s.noDialog()
        const { bytes, file } = await exported(s, way)
        await s.noDialog()
        await closeSettings(s)
        await done()
        const { message } = await s.conversation('kept', 'kept-chat')
        const entries = JSON.parse(bytes.toString('utf8'))
        assert.equal(entries.length, s.library.characters.flatMap(({ chats }) => chats).length, 'one entry for each chat')
        const [{ description, chats }] = entries.filter(({ name }) => name === 'Keeper')
        assert.deepEqual([description, chats.map(({ data }) => data)], ['Keeper speaks plainly.', message.map(({ data }) => data)])
        return { file, entries: entries.length, messages: chats.length }
    }],
]

/** The plugin works on the first words of the reply from before its chat is left, and does not come back. */
const stalled = [
    ['15.1 a reply is stopped from another chat while a plugin does not answer', async s => {
        await until(() => s.app.evaluate(() => document.querySelectorAll('iframe[data-risu-plugin-frame]').length === 1), 'the plugin')
        const expected = label => `${words(label, 6).join('')} [edited]`
        await exchange(s, { question: 'Question before the stall.', label: 'BEFORESTALL', expected: expected('BEFORESTALL') })
        const stopped = await stopBeside(s, { question: 'Question for a stalled plugin.', label: 'STOPSTALLED', after: 60 })
        const { request } = await exchange(s, { question: 'Question after the stall.', label: 'AFTERSTALL', expected: expected('AFTERSTALL') })
        return { stopped, request }
    }],
    ['15.2 the process ends in another chat while a plugin does not answer', async s => {
        const { before, beside, request } = await leaveReply(s, { question: 'Question before the end.', label: 'KILLEDSTALLED', after: 60 })
        const older = request.sent
        // The text is kept once a second and stored every other one.
        await delay(5_000)
        const { exited } = s.app, done = s.expect()
        s.app.kill()
        await exited
        s.app.exits.pop()
        await s.app.launch()
        await s.ready()
        await done()
        const { message } = await s.conversation('long', 'long-a')
        assert.equal(message.length, before.message.length + 2)
        const { kept } = keptPart(message, before.message, 'KILLEDSTALLED', older)
        assert.deepEqual(await s.conversation('long', 'long-b'), beside, 'the other chat stays as it was')
        return { kept, older, sent: request.sent }
    }],
]

/** How often the jumps through a long chat are repeated. */
const jumps = Number(process.env.APP_RUN_JUMPS ?? 3)
/** Goes from the end of the long chat to a message, which stays at the upper edge while the rows around it get their heights. */
async function jumpFar(s, index, text, go) {
    await jump(s, 'last')
    await s.shown(token('V', 3999))
    await until(() => atEnd(s), 'the end of the chat')
    await atRest(s)
    // The frame of the jump before stays for two seconds.
    await until(async () => !(await s.do('framed')).length, 'the end of the last frame', 5_000)
    await s.do('watchMarks')
    const from = Date.now()
    await go()
    const seen = async () => (await places(s)).find(row => row.index === index && row.visible && Math.abs(row.top) < 10)
    const nearest = async () => JSON.stringify((await places(s)).slice(0, 4))
    await until(seen, `message ${index} at the upper edge`, 10_000).catch(async error => { throw new Error(`${error.message}: ${await nearest()}`) })
    const ms = Date.now() - from
    await atRest(s)
    const rest = await seen()
    assert.ok(rest, `message ${index} stays at the upper edge: ${await nearest()}`)
    assert.equal(await s.do('count', text), 1)
    return { index, ms, top: rest.top, marked: await s.do('marked') }
}

const far = [
    ['14.1 the first message from the end of a long chat', async s => {
        await s.at('distant', 'distant-long')
        const rounds = []
        for (let round = 0; round < jumps; round++) {
            rounds.push(await jumpFar(s, -1, 'Greeting of Distant.', () => jump(s, 'first')))
            assert.ok((await places(s)).some(({ index, visible }) => index === 0 && visible), 'the first message is below the greeting')
        }
        return { rounds: rounds.map(({ ms, top }) => `${ms} ms ${top}`) }
    }],
    ['14.2 bookmarks far from the end of a long chat', async s => {
        await s.at('distant', 'distant-long')
        const rounds = []
        for (let round = 0; round < jumps; round++) {
            const index = farBookmarks[round % farBookmarks.length]
            const result = await jumpFar(s, index, token('V', index), async () => {
                await s.do('click', 'button:has(> svg.lucide-bookmark-check)')
                await until(() => s.app.evaluate(name => {
                    const found = __appRun.all('[role="button"]').filter(element => __appRun.text(element).replace(/\s/g, '') === name)
                    found[0]?.querySelector('button[title="Go to Chat"]').click()
                    return found.length === 1
                }, `#${index}Mark${index}`), 'the bookmark in the list')
            })
            assert.deepEqual(result.marked.shown, [index], `the frame around the message of the bookmark ${JSON.stringify(result.marked)}`)
            rounds.push(result)
        }
        return { rounds: rounds.map(({ index, ms, top, marked }) => `${index}: ${ms} ms ${top}, frame ${JSON.stringify(marked.times)}`) }
    }],
    ['14.3 a new message names one from the beginning of a chat of 36 MiB', async s => {
        await s.at('distant', 'distant-long')
        await s.openChat('Heavy', token('U', 359))
        const index = 18, { data } = s.library.characters.find(({ chaId }) => chaId === 'distant').chats[1].message[index]
        const from = s.main().length, mark = s.mark()
        s.plans.push({ parts: words('RECALLINGREPLY', 6) })
        await s.submit(`Of old: {{previouschatlog::${index}}} And by a rule: [[old]]`)
        const request = await s.request(from)
        await s.shown('RECALLINGREPLY')
        await s.idle()
        await atRest(s)
        assert.equal((await s.rows()).find(({ text }) => text.startsWith('Of old:'))?.text, `Of old: ${data} And by a rule: ${data}`)
        assert.ok(request.body.messages.some(({ content }) => content === `Of old: ${data} And by a rule: [[old]]`), 'the request has the old text')
        const { counts, display } = await s.ranOnRoute(mark)
        return { counts, display }
    }],
]

/** Each group runs on a library of its own. `short` marks what also runs with the native routes off. */
export const groups = [
    { id: 'send', short: true, options: () => ({ root: { requestInfoInsideChat: true }, more: [edited(), foldered()] }), checks: [...start, ...sends] },
    { id: 'ollama', short: true, options: () => ({ preset: { aiModel: 'ollama-hosted' } }), checks: ollama },
    { id: 'display', options: () => ({ root: { translator: 'ko', plugins: [notePlugin], presetRegex }, preset: { regex: presetRegex }, more: [templated()] }), checks: display },
    { id: 'translations', options: origin => ({ root: { useStreaming: false, translator: 'ko', autoTranslate: true }, preset: { customAPIFormat: 5, forceReplaceUrl: `${origin}/gemini`,
        customProxyRequestModel: 'gemini-app-run' }, more: [translatedChats()] }), checks: translations },
    { id: 'edits', checks: edits },
    { id: 'typing', short: true, options: () => ({ root: { enableBlockPartialEdit: true } }), checks: typing },
    { id: 'cardboard', short: true, options: () => ({ root: { theme: 'cardboard' } }), checks: [typesWhole('12.3 a message is typed anew on cardboard', 'TYPEDCARD in one field.')] },
    { id: 'views', short: true, options: origin => ({ root: { plugins: [hookPlugin], emotionPrompt2: 'EMOTION-PROMPT: choose one word.', emotionProcesser: 'submodel',
        sdProvider: 'openai-compat', openaiCompatImage: { url: `${origin}/v1/images/generations`, key: 'sk-synthetic', model: 'app-run-image', size: '1024x1024', quality: 'auto' } } }), checks: views },
    { id: 'images', short: true, options: origin => ({ root: { useStreaming: false }, preset: { customAPIFormat: 5, forceReplaceUrl: `${origin}/gemini`,
        customProxyRequestModel: 'gemini-app-run', outputImageModal: true } }), checks: images },
    { id: 'cards', short: true, options: origin => ({ root: { modules: [toolModule(origin)], enabledModules: ['app-run-tools'] }, more: [working()] }), checks: cards },
    { id: 'local', options: () => ({ root: { modules: [localToolModule], enabledModules: ['app-run-tools'] } }), checks: localTools },
    { id: 'stalled', options: () => ({ root: { plugins: [stalledPlugin] } }), checks: stalled },
    { id: 'receive', checks: receives },
    { id: 'writes', options: () => ({ root: { plugins: [notePlugin] }, more: [feeling()] }), checks: writes },
    { id: 'memory', options: origin => ({ root: hypa(origin), preset: { maxContext: 1200 } }), checks: memory },
    { id: 'exports', options: () => ({ root: { modules: [keptModule] }, more: [kept()], stored: Object.values(pictures) }), checks: exports },
    { id: 'far', options: () => ({ more: [distant()] }), checks: far },
]
