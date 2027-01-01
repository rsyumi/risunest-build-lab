import assert from 'node:assert/strict'
import { setTimeout as delay } from 'node:timers/promises'
import { DEFAULT_PLUGIN_NAMES } from '../../../src/ts/plugins/defaultPlugins.ts'
import { until } from './app.mjs'
import { hookConsent, library } from './fixture.mjs'
import { startProvider } from './provider.mjs'

const stopButton = 'button[aria-labelledby="cancel"]'
const composer = 'textarea.text-input-area'

/** Runs in the page: one sound file of noise, sent to the store in parts as the app does. */
async function putSound(sessionId, size, seed) {
    const { invoke } = globalThis.__TAURI_INTERNALS__, uploadId = crypto.randomUUID(), part = 64 * 1024
    const header = new DataView(new ArrayBuffer(44))
    for (const [at, text] of [[0, 'RIFF'], [8, 'WAVEfmt '], [36, 'data']]) for (let index = 0; index < text.length; index++) header.setUint8(at + index, text.charCodeAt(index))
    for (const [at, value] of [[4, size - 8], [16, 16], [24, 44_100], [28, 176_400], [40, size - 44]]) header.setUint32(at, value, true)
    for (const [at, value] of [[20, 1], [22, 2], [32, 4], [34, 16]]) header.setUint16(at, value, true)
    const noise = crypto.getRandomValues(new Uint8Array(part))
    await invoke('asset_cas_job_upload_open', { uploadId, sessionId, role: 'direct-object', totalBytes: size, binary: false, document: null, probe: 'app-run' })
    for (let offset = 0; offset < size; offset += part) {
        const data = Array.from(noise.subarray(0, Math.min(part, size - offset)))
        data.splice(60, 2, seed, (offset / part) & 255)
        if (!offset) data.splice(0, 44, ...new Uint8Array(header.buffer))
        await invoke('asset_cas_job_upload_chunk', { uploadId, offset, data, probe: 'app-run' })
    }
    return invoke('asset_cas_job_upload_finish', { uploadId, probe: 'app-run' })
}

/** Runs in the page: one file of any size, sent to the store in parts as the app does. */
async function putLarge(sessionId, base64) {
    const { invoke } = globalThis.__TAURI_INTERNALS__, uploadId = crypto.randomUUID(), part = 64 * 1024, data = Uint8Array.from(atob(base64), char => char.charCodeAt(0))
    await invoke('asset_cas_job_upload_open', { uploadId, sessionId, role: 'direct-object', totalBytes: data.length, binary: false, document: null, probe: 'app-run' })
    for (let offset = 0; offset < data.length; offset += part) await invoke('asset_cas_job_upload_chunk', { uploadId, offset, data: Array.from(data.subarray(offset, offset + part)), probe: 'app-run' })
    return invoke('asset_cas_job_upload_finish', { uploadId, probe: 'app-run' })
}

/** Puts pictures and sounds into the store with a library that names them by their keys. */
async function putFiles(app, stagingId, files) {
    const sessionId = await app.invoke('asset_cas_job_begin', { kind: 'direct-asset-or-inlay-write' })
    const aliases = []
    for (const [index, file] of files.entries()) {
        const { key, data, sound } = file
        if (sound) {
            const { contentHash, byteSize } = await app.evaluate(putSound, sessionId, sound, index)
            file.hash = contentHash
            aliases.push({ key, objectHash: contentHash, kind: 'inlay', inlayType: 'audio', size: byteSize, mime: 'audio/wav', name: `${key}.wav`, ext: 'wav' })
            continue
        }
        const bytes = Buffer.from(data, 'base64')
        // The core takes no more than this in one call.
        const { contentHash, byteSize } = bytes.length > 64 * 1024 ? await app.evaluate(putLarge, sessionId, data) : await app.invoke('asset_cas_job_prepare', { sessionId, role: 'direct-object', data: [...bytes] })
        aliases.push({ key, objectHash: contentHash, kind: 'asset', size: byteSize, mime: 'image/png', name: key.split('/').at(-1), ext: 'png' })
    }
    await app.invoke('asset_cas_job_seal', { sessionId })
    await app.invoke('pds_replace_put_asset_aliases', { stagingId, aliases })
    return sessionId
}

/** One synthetic library in one app, driven through what the screen offers and read back from the store. */
export class Session {
    constructor(app, route) {
        this.app = app
        this.route = route
        /** The screen of a phone, which shows the sidebar over the chat only when it is asked for. */
        this.narrow = false
        this.plans = []
        this.expected = []
    }

    async start(options) {
        this.provider = await startProvider(record => this.answer(record))
        // The first start finds its library replaced under it.
        const done = this.expect()
        await this.app.launch()
        const app = this.app
        await app.invoke('native_startup_status')
        await until(() => app.invoke('pds_open'), 'the store', 60_000)
        this.library = library(this.provider.origin, options(this.provider.origin))
        const { root, presets, characters, stored } = this.library
        // The page stores its empty library during this start. A commit that runs at that moment is refused, and the replacement begins again.
        for (let left = 3, seeded = false; !seeded; left--) {
            const { stagingId } = await app.invoke('pds_replace_begin')
            await app.invoke('pds_replace_put_root', { stagingId, root })
            await app.invoke('pds_replace_put_presets', { stagingId, presets })
            for (const character of characters) await app.invoke('pds_replace_add_characters', { stagingId, characters: [character] })
            const files = stored.length && await putFiles(app, stagingId, stored)
            try {
                await app.invoke('pds_replace_commit', { stagingId, expectedRevision: null })
                seeded = true
            } catch (error) {
                if (!left || !error.message.includes('"code":"revision-conflict"')) throw error
                await app.invoke('pds_replace_abort', { stagingId })
            }
            if (files) await app.invoke('asset_cas_job_release', { sessionId: files, outcome: seeded ? 'committed' : 'aborted' })
        }
        const setting = async (key, value) => {
            await app.invoke('pds_set_device_setting', { key, value })
            assert.equal(await app.invoke('pds_get_device_setting', { key }), value)
        }
        await setting('risuNestDefaultPluginsAttempted', JSON.stringify(DEFAULT_PLUGIN_NAMES))
        for (const key of ['risuNestNativeOllamaGeneration', 'risuNestNativeDisplayRender']) {
            // An app with one route only refuses these settings by name. Which route it has shows in what a send runs.
            try { await setting(key, String(this.route === 'native')) }
            catch (error) { if (!error.message.includes('is not a device setting')) throw error }
        }
        // The onboarding keeps the first start open, and an unfinished start leads to the recovery screen.
        await app.invoke('boot_attempt_complete')
        // The page still runs on the empty library, which an ordinary close would save over the seeded one.
        app.kill()
        await app.exited
        app.exits.length = 0
        await done()
        await app.launch()
        await this.ready()
        assert.equal((await this.conversation('long', 'long-a')).message.length, 2000, 'the seeded library is the live one')
    }

    answer(record) {
        const last = record.body?.messages?.at(-1)?.content ?? ''
        if (record.text.includes('TRANSLATE-PROMPT')) { record.kind = 'translate'; return this.translation?.(record) ?? { parts: [String(last).replace(/\b([A-Z]\d{4})z/g, '[ko:$1]')] } }
        if (record.text.includes('SUMMARY-PROMPT')) { record.kind = 'summary'; return { parts: [`Synthetic summary ${++this.summaries || (this.summaries = 1)}.`] } }
        if (record.text.includes('EMOTION-PROMPT')) { record.kind = 'emotion'; return { parts: ['glad'], delayMs: 300 } }
        if (record.text.includes('IMAGE-PROMPT')) { record.kind = 'image prompt'; return { parts: ['a plain harbour'], delayMs: 300 } }
        record.kind = 'main'
        // Two apps can send at the same time, so a plan can name its question.
        const [plan] = this.plans.splice(Math.max(0, this.plans.findIndex(({ question }) => question && record.text.includes(question))), 1)
        if (!plan) record.unplanned = true
        return plan ?? { parts: ['An unplanned reply.'] }
    }

    /** The sidebar is there, the terms are accepted and nothing else covers the screen. `answers` names the button for the text of a dialog that may come. */
    async ready(answers = []) {
        const width = await this.app.evaluate('innerWidth')
        if (this.narrow) {
            await until(() => this.app.evaluate(() => __appRun.all('button[aria-label="Menu"]').length === 1), 'the menu button', 60_000)
            await this.do('click', 'button[aria-label="Menu"]')
        } else assert.ok(width > 1024, `the window is ${width} px wide; the sidebar needs a display wider than 1024 px`)
        await until(() => this.app.evaluate(() => __appRun.all('[data-char-id]').length > 0), 'the character list', 60_000)
        await this.clear(answers)
    }

    /** Accepts the terms and the plugin of the library, and presses what `answers` names. */
    async clear(answers = []) {
        await delay(500)
        await until(async () => {
            // The terms can come after the question of a plugin.
            await this.app.evaluate(() => {
                const own = __appRun.modals().filter(modal => __appRun.text(modal).includes('To use RisuNest, accept'))
                for (const button of own[0]?.querySelectorAll('button') ?? []) if (__appRun.text(button) === 'Accept') button.click()
            })
            // The plugin of the library asks for its hooks once.
            if (await this.app.evaluate(value => __appRun.modals().some(modal => __appRun.text(modal).includes(value)), hookConsent)) {
                this.consents = (this.consents ?? 0) + 1
                await this.choose('YES')
                await delay(500)
            }
            for (const [text, button] of answers) if (await this.app.evaluate(value => __appRun.modals().some(modal => __appRun.text(modal).includes(value)), text)) {
                await this.choose(button)
                await delay(500)
            }
            // On a slow start the terms come some time after the character list.
            this.accepted ||= await this.app.invoke('pds_get_device_setting', { key: 'risunest_tos_v1' }) === 'true'
            return this.accepted && this.app.evaluate(() => __appRun.modals().length === 0)
        }, 'a screen without dialogs')
    }

    do(name, ...values) { return this.app.evaluate((method, args) => __appRun[method](...args), name, values) }

    async openCharacter(id, shown) {
        const from = Date.now()
        await this.app.evaluate(value => { document.querySelector(`[data-char-id="${value}"]`).click() }, id)
        await this.shown(shown)
        return Date.now() - from
    }

    /** Whether the chat of this message is open. A loading screen can still cover its rows, also until a translation comes. */
    opened({ chatId }) {
        return this.app.evaluate(id => __appRun.all(`[data-chat-id="${id}"]`).length > 0, chatId)
    }

    /** Opens a chat unless its last message is on the screen already. */
    async at(characterId, chatId) {
        const { name, message } = await this.conversation(characterId, chatId)
        const there = () => this.opened(message.at(-1))
        if (await there()) return
        await this.app.evaluate(id => document.querySelector(`[data-char-id="${id}"]`).click(), characterId)
        await this.pressChat(name)
        await until(there, `the last message of ${name}`, 60_000)
        await this.idle()
    }

    /** Only a phone covers the chat with its sidebar. */
    async openSidebar() {}
    async closeSidebar() {}

    /** Runs something in the list of the chats, which only a phone has to open first. */
    async inChatList(run) { return run() }

    /** Presses a chat in the list, which can still be on its way after another screen. */
    pressChat(name) {
        return until(() => this.app.evaluate(value => {
            const found = __appRun.all('button[data-risu-chat-idx]').filter(element => __appRun.text(element).includes(value))
            if (found.length > 1) throw new Error(`${found.length} chats named ${value}`)
            found[0]?.click()
            return found.length === 1
        }, name), `the chat ${name} in the list`)
    }

    async openChat(name, shown) {
        const from = Date.now()
        await this.pressChat(name)
        await this.shown(shown)
        return Date.now() - from
    }

    /** Waits until exactly one visible message shows the text. */
    shown(text, timeoutMs = 60_000) {
        return until(async () => {
            const count = await this.do('count', text)
            if (count > 1) throw new Error(`${count} messages show ${text}`)
            return count === 1
        }, `one message that shows ${JSON.stringify(text)}`, timeoutMs)
    }

    rows() { return this.do('rows') }
    idle(timeoutMs = 60_000) {
        return until(() => this.app.evaluate(stop => __appRun.all(stop).length === 0 && __appRun.all('.button-icon-send').length === 1, stopButton),
            'an idle composer', timeoutMs)
    }
    generating() { return until(() => this.app.evaluate(stop => __appRun.all(stop).length === 1, stopButton), 'the stop button') }
    stop() { return this.do('click', stopButton) }

    async submit(text) {
        await this.idle()
        await this.do('fill', composer, text)
        await this.do('click', '.button-icon-send')
    }

    /** Waits until this many more main requests than `from` arrived. */
    request(from, count = 1) {
        return until(() => this.main().length >= from + count && this.main()[from + count - 1], 'the provider request', 60_000)
    }
    main() { return this.provider.requests.filter(({ kind }) => kind === 'main') }

    async menu(item) {
        const open = () => this.app.evaluate(() => __appRun.all('.button-icon-send + button, button[aria-labelledby="cancel"] + button').at(-1).click())
        const there = () => this.app.evaluate(value => __appRun.all('span').some(element => __appRun.text(element) === value), item)
        if (!await there()) { await open(); await until(there, `the menu entry ${item}`) }
        await this.do('clickText', item)
        await delay(100)
        if (await there()) await open()
    }

    /** Presses a control in the message at this index, which can still be on its way there. */
    press(index, selector) {
        return until(() => this.app.evaluate((row, control) => {
            const rows = __appRun.all(`[data-chat-index="${row}"]`).filter(element => element.querySelector('.chattext, textarea'))
            const found = [...new Set(rows.flatMap(element => __appRun.all(control, element)))].filter(element => !element.disabled)
            if (found.length !== 1) throw new Error(`${found.length} of ${control} in message ${row}`)
            found[0].click()
            return true
        }, index, selector), `the control ${selector} in message ${index}`)
    }

    /** Dialogs, errors and refusals from here to the returned call belong to the check. */
    expect() {
        const span = { from: Date.now(), to: Infinity }
        this.expected.push(span)
        return async () => { await delay(300); span.to = Date.now() }
    }

    async dialog(text, act, timeoutMs = 30_000) {
        await until(() => this.app.evaluate(value => __appRun.modals().some(modal => __appRun.text(modal).includes(value)), text), `the dialog ${JSON.stringify(text)}`, timeoutMs)
        const shown = await this.app.evaluate(value => __appRun.text(__appRun.modals().find(modal => __appRun.text(modal).includes(value))), text)
        await act?.()
        return shown.slice(0, 400)
    }
    /** Acts and waits for a notice. The app takes it away after a second, which a busy machine can miss, so what the page noted counts. */
    async notice(text, act, timeoutMs = 30_000) {
        const from = await this.app.evaluate(() => __appRun.dialogs.length)
        await act()
        const shown = await until(() => this.app.evaluate((value, start) => __appRun.dialogs.slice(start).find(dialog => dialog.text.includes(value))?.text, text, from),
            `the notice ${JSON.stringify(text)}`, timeoutMs)
        return shown.slice(0, 400)
    }
    choose(value) {
        return this.app.evaluate(label => {
            const buttons = [...new Set(__appRun.modals().flatMap(modal => __appRun.all('button', modal)))].filter(element => __appRun.text(element) === label && !element.disabled)
            if (buttons.length !== 1) throw new Error(`${buttons.length} dialog buttons ${label}`)
            buttons[0].click()
        }, value)
    }
    noDialog() { return until(() => this.app.evaluate(() => __appRun.modals().length === 0), 'no dialog') }

    async conversation(characterId, conversationId) {
        const read = await this.app.invoke('pds_read_conversation', { characterId, conversationId, lease: null })
        return read.value
    }
    character(id) { return this.app.invoke('pds_read_character', { id, lease: null }).then(read => read.value) }

    /** Waits until the stored chat satisfies the condition, which gets its messages and the chat. */
    async stored(characterId, conversationId, condition, label) {
        let last
        try {
            await until(async () => {
                last = await this.conversation(characterId, conversationId)
                return condition(last.message, last)
            }, label, 20_000)
        } catch (error) {
            const tail = last?.message.slice(-4).map(({ role, data }) => ({ role, data: data.slice(0, 200) }))
            throw new Error(`${error.message}; ${last?.message.length} stored, the last: ${JSON.stringify(tail)}`)
        }
        return last
    }

    /** What ran in the app since the mark: the evidence of the route and of what the page read. */
    mark() { return this.app.ipc.length }
    async evidence(mark) {
        await delay(300)
        const calls = this.app.ipc.slice(mark)
        const counts = {}
        for (const { command } of calls) counts[command] = (counts[command] ?? 0) + 1
        const of = pattern => calls.filter(({ command }) => pattern.test(command))
        const reserved = of(/^native_generation_reserve_ollama$/).map(({ result }) => result)
        const reads = of(/^pds_read_(conversation|generation|character)/).map(({ command, args, bytes }) => ({ command, bytes,
            query: JSON.stringify(args ?? {}).slice(0, 160) }))
        const declined = {}
        for (const { result } of of(/^render_display_(start|resume)$/)) {
            const reason = result?.declined ?? result?.failed ?? result?.step?.value?.declined
            if (reason) declined[reason] = (declined[reason] ?? 0) + 1
        }
        return { counts, reserved, reads, display: { started: counts.render_display_start ?? 0, declined },
            errors: calls.filter(({ answer }) => answer === 'error').map(({ command, result }) => ({ command, result })) }
    }

    /** Fails unless the send since the mark ran on the route under test. */
    async ranOnRoute(mark) {
        const evidence = await this.evidence(mark)
        const tickets = evidence.reserved.filter(value => value?.ticket)
        if (this.route === 'native') {
            assert.ok(tickets.length, `the send ran natively: ${JSON.stringify(evidence.reserved)}`)
        } else {
            assert.equal(tickets.length, 0, 'the send ran in the page')
        }
        return evidence
    }

    async close() {
        try { return await this.app.close() }
        finally { await this.provider?.close() }
    }
}
