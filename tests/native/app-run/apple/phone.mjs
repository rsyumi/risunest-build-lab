import assert from 'node:assert/strict'
import { setTimeout as delay } from 'node:timers/promises'
import { until } from '../app.mjs'
import { continues, exchange, groups, heldReply, last, total, unchanged, words } from '../checks.mjs'
import { edited, foldered, templated, token } from '../fixture.mjs'
import { Session } from '../session.mjs'

const menu = 'button[aria-label="Menu"]'
const backdrop = '[role="button"].sidebar-dark-animation'

/** The same library on a phone, whose sidebar covers the chat and opens from a button. */
export class PhoneSession extends Session {
    narrow = true

    async openSidebar() {
        if (await this.app.evaluate(() => __appRun.all('[data-char-id]').length > 0)) return
        // A finger beside a text field closes the keyboard, a click from a script does not.
        await this.app.evaluate(() => { document.activeElement?.blur() })
        await this.do('click', menu)
        await until(() => this.app.evaluate(() => __appRun.all('[data-char-id]').length > 0), 'the character list', 60_000)
        await delay(500)
    }

    async closeSidebar() {
        if (!await this.app.evaluate(selector => __appRun.all(selector).length > 0, backdrop)) return
        await this.do('click', backdrop)
        // The page can stay enlarged after a small text field, so the composer need not be in view.
        await until(() => this.app.evaluate(() => __appRun.all('.sidebar-dark-animation, .sidebar-dark-close-animation, [data-char-id]').length === 0
            && __appRun.all('textarea.text-input-area').length === 1), 'the closed sidebar')
    }

    async ready() {
        await until(() => this.app.evaluate(selector => __appRun.all(selector).length > 0 || __appRun.all('[data-char-id]').length > 0, menu), 'the menu button', 60_000)
        await this.clear()
    }

    async openCharacter(id, shown) {
        await this.openSidebar()
        const ms = await super.openCharacter(id, shown)
        await this.closeSidebar()
        return ms
    }

    /** The sidebar opens on the characters. The button beside its menu shows the chats of the open one. */
    async inChatList(run) {
        if (!await this.app.evaluate(selector => __appRun.all(selector).length > 0, backdrop)) await this.openSidebar()
        await until(() => this.app.evaluate(selector => {
            if (__appRun.all('button[data-risu-chat-idx]').length) return true
            __appRun.all(selector).at(0)?.click()
            return false
        }, '.menu-toggle + button'), 'the list of the chats')
        const result = await run()
        await this.closeSidebar()
        return result
    }

    pressChat(name) { return this.inChatList(() => super.pressChat(name)) }

    async at(characterId, chatId) {
        const { message } = await this.conversation(characterId, chatId)
        if (await this.opened(message.at(-1))) return
        await this.openSidebar()
        await super.at(characterId, chatId)
        await this.closeSidebar()
    }
}

/** Leaves the app during a reply and comes back while it still arrives, or once the provider has sent all of it. */
async function away(s, { question, label, whole, ms }) {
    const before = await heldReply(s, question, label)
    const from = s.main().length
    const request = s.main().at(-1)
    s.app.background()
    await delay(2_000)
    if (whole) s.provider.release()
    await delay(ms)
    const inBackground = { sent: request.sent, finished: request.finished, closed: request.closed }
    s.app.foreground()
    if (!whole) { await delay(1_000); s.provider.release() }
    const { message } = await s.stored('long', 'long-a', value => value.length === before.length + 2 && last(value).data.trim().endsWith('end.'), 'the whole reply')
    unchanged(message, before)
    assert.equal(last(message).data.trim(), words(label, 12).join('').trim())
    assert.equal(total(message, label), 1)
    assert.equal(s.main().length, from, 'no second provider request')
    await s.shown(label)
    await s.idle()
    return { inBackground, exits: s.app.exits.length }
}

/** Checks of the desktop groups whose controls a phone shows as well, by their numbers. */
const shared = pattern => groups.flatMap(({ checks }) => checks).filter(([id]) => pattern.test(id))

const checks = [
    ['1.1 the app starts on the seeded library', async s => {
        const { width, height } = await s.app.act('info')
        assert.ok(width < 500, `a phone is ${width} wide`)
        return { width, height }
    }],
    ['1.2 a chat of 2,000 messages opens', async s => ({ ms: await s.openCharacter('long', token('A', 1999)) })],
    ...shared(/^1\.[78] /),
    ['2.1 streamed reply', s => exchange(s, { question: 'Question one.', label: 'STREAMED', plan: { parts: words('STREAMED', 20), delayMs: 60 } })],
    ...shared(/^2\.27 /),
    ['2.28 the request information of a streamed reply that the token limit cut', shared(/^2\.28 /)[0][1]],
    ...shared(/^2\.29 /),
    ['2.9 reroll', async s => {
        const before = (await s.conversation('long', 'long-a')).message
        const mark = s.mark()
        const from = s.main().length
        s.plans.push({ parts: words('REROLLED', 6), delayMs: 40 })
        await s.press(before.length - 1, '.button-icon-reroll')
        await s.request(from)
        await s.shown('REROLLED')
        await s.idle()
        const { message } = await s.stored('long', 'long-a', value => value.length === before.length && last(value).data.startsWith('REROLLED'), 'the new reply')
        unchanged(message.slice(0, -1), before.slice(0, -1))
        const { counts } = await s.ranOnRoute(mark)
        return { counts }
    }],
    ['2.8 continue', async s => {
        const mark = s.mark()
        const { data } = await continues(s, 'CONTINUED')
        await s.ranOnRoute(mark)
        return { data }
    }],
    ['10.1 background and return in the middle of a reply', s => away(s, { question: 'Question away.', label: 'RETURNED', whole: false, ms: 8_000 })],
    ['10.2 a reply ends while the app is in the background', s => away(s, { question: 'Question further away.', label: 'BACKGROUND', whole: true, ms: 20_000 })],
    ['10.3 a send after the return', s => exchange(s, { question: 'Question after it.', label: 'AFTERWARDS' })],
    ['2.16 a reload in the middle of a reply', async s => {
        const before = await heldReply(s, 'Question sixteen.', 'RELOADED')
        const done = s.expect()
        await s.app.reload()
        await done()
        await s.ready()
        // Without the native route the reply ends with its page.
        const native = s.route === 'native'
        await s.openCharacter('long', native ? 'RELOADED' : 'Question sixteen.')
        s.provider.release()
        const { message } = await s.stored('long', 'long-a', value => value.length === before.length + (native ? 2 : 1)
            && (!native || last(value).data.trim().endsWith('end.')), native ? 'the whole reply' : 'the question')
        unchanged(message, before)
        if (native) await s.shown('RELOADED')
        await s.idle()
        return {}
    }],
    ['3.1 display regex, CBS over the history and a Lua listener', async s => {
        await s.openCharacter('scripted', token('D', 1999))
        const { text } = (await s.rows()).find(({ index }) => index === 1999)
        assert.match(text, /mood is calm\s+1999 of 1999 bright/)
        assert.ok(text.includes('lua 2000'), text)
        return { text: text.slice(-80) }
    }],
    ...shared(/^3\.11 /),
    // The app has no close button here, so it goes to the background and is ended there.
    ...shared(/^2\.(?:2[3-6]|3[0-2]) /),
    ['2.12 everything is there after a restart', async s => {
        await s.at('long', 'long-a')
        await s.idle()
        await delay(1_000)
        const before = await s.conversation('long', 'long-a')
        s.app.background()
        await delay(3_000)
        s.app.kill()
        await s.app.exited
        await s.app.launch()
        await s.ready()
        assert.deepEqual(await s.conversation('long', 'long-a'), before)
        await s.at('long', 'long-a')
        return { messages: before.message.length }
    }],
]

export const phone = { id: 'phone', options: () => ({ root: { requestInfoInsideChat: true }, more: [templated(), edited(), foldered()] }), checks }
