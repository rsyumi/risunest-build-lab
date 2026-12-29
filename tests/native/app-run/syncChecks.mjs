import assert from 'node:assert/strict'
import { mkdtempSync, rmSync } from 'node:fs'
import { connect as open, createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { isDeepStrictEqual } from 'node:util'
import { syntheticPluginSyncServer } from '../../../benchmarks/device-backup/plugin-sync-driver.mjs'
import { until } from './app.mjs'
import { editMessage, exchange, imagesOf, last, leaveSettings, openSettings, stillSaves, words } from './checks.mjs'
import { crowned, pixel } from './fixture.mjs'
import { Session } from './session.mjs'

/** A way to the server that can be closed, or stay open and bring nothing. */
async function startWay(port) {
    const pairs = new Set()
    let state = 'open'
    const server = createServer(client => {
        if (state === 'closed') { client.destroy(); return }
        const upstream = open(port, '127.0.0.1'), pair = [client, upstream]
        pairs.add(pair)
        for (const [from, to] of [pair, pair.toReversed()]) {
            from.on('error', () => {})
            from.on('data', bytes => { if (state === 'open') to.write(bytes) })
            from.on('close', () => {
                if (state === 'silent') return
                to.destroy()
                pairs.delete(pair)
            })
        }
    })
    const listen = at => new Promise((accept, reject) => { server.once('error', reject); server.listen(at, '127.0.0.1', accept) })
    await listen(0)
    const own = server.address().port
    const drop = () => { for (const pair of pairs) for (const socket of pair) socket.destroy(); pairs.clear() }
    return {
        endpoint: `http://127.0.0.1:${own}`,
        /** `open`, `closed` or `silent`. What was lost on the way does not come later. */
        set(next) {
            const before = state
            state = next
            if (before === 'silent' || next === 'closed') drop()
        },
        /** Nobody listens at the address until the returned call. */
        async leave() {
            const left = new Promise(accept => server.close(accept))
            drop()
            await left
            return () => listen(own)
        },
        close() { drop(); server.close() },
    }
}

/** The app under test and a second one that syncs with it over a server of its own. */
export class SyncSession extends Session {
    get others() { return [this.peerApp] }

    async start(options) {
        await super.start(options)
        this.peer = new Session(this.peerApp, this.route)
        try {
            this.directory = mkdtempSync(join(tmpdir(), 'app-run-sync-'))
            this.server = await syntheticPluginSyncServer(this.syncServer, join(this.directory, 'server'))
            this.way = await startWay(this.server.port)
            await this.peer.start(options)
        } catch (error) {
            await this.peerApp.screenshot('start').catch(() => {})
            await this.peer.provider?.close()
            await this.end()
            throw error
        }
        // The library of the first app names this provider, and the second one receives it.
        await this.peer.provider.close()
        this.peer.provider = this.provider
        this.peer.plans = this.plans
    }

    async close() {
        try {
            // An app that cannot send what it holds asks before it closes, so the server is the last to go.
            const exit = await this.app.close()
            if (this.peerApp.child) await this.peerApp.close()
            assert.ok(this.peerApp.exits.every(({ code }) => code === 0), `the second app ended with ${JSON.stringify(this.peerApp.exits)}`)
            return exit
        } finally {
            await this.end()
            await this.provider?.close()
        }
    }

    /** Ends what this session runs beside the app under test. */
    async end() {
        for (const app of [this.app, ...this.others]) hide(app)
        this.peerApp.kill()
        this.way?.close()
        await this.server?.stop()
        if (this.directory) rmSync(this.directory, { recursive: true, force: true, maxRetries: 5 })
    }
}
/** The registration stays out of what a run writes down. */
function hide(app) {
    for (const call of app.ipc) if (JSON.stringify(call.args ?? null).includes('token')) call.args = { hidden: true }
}

const connected = s => s.app.evaluate(() => __appRun.all('#risunest-server-sync [data-tone="connected"]').length === 1)
const syncPage = async s => {
    await openSettings(s, 'RisuNest')
    await until(() => s.do('click', '[data-risunest-tab="sync"]').then(() => true), 'the page for sync')
}
async function register(s, config, replaces) {
    const done = s.expect()
    await syncPage(s)
    await until(() => s.app.evaluate(() => __appRun.all('#server-registration').length === 1), 'the field for the code')
    const { endpoint, libraryId, deviceId, token } = config
    try {
        await s.do('fill', '#server-registration', `risunestlocal://sync-server/register#${Buffer.from(JSON.stringify({ endpoint, libraryId, deviceId, token })).toString('base64url')}`)
        await until(() => s.do('clickText', 'Read code').then(() => true), 'the button that reads the code')
        await until(() => s.do('clickText', 'Connect and sync').then(() => true), 'the button that connects')
    } catch (error) {
        await s.do('fill', '#server-registration', '').catch(() => {})
        throw error
    }
    if (replaces) {
        await s.dialog('Replace the data on this device?', () => s.app.evaluate(() => { __appRun.modals()[0].querySelector('input[type="checkbox"]').closest('label').click() }))
        await until(() => s.choose('Replace').then(() => true), 'the confirmation')
    }
    await until(() => connected(s), 'the connection', 180_000)
    hide(s.app)
    await leaveSettings(s)
    await s.ready()
    await done()
}

/** Every chat of the library as this app has stored it. */
async function chatsOf(s, { characters }) {
    const found = {}
    for (const { chaId, chats } of characters) for (const { id } of chats) found[id] = (await s.conversation(chaId, id)).message
    return found
}
/** How many messages both sides have, and the first fields that are not the same. */
function difference(mine, others) {
    const fields = mine.flatMap((messages, index) => messages.flatMap((message, at) => [...new Set([...Object.keys(message), ...Object.keys(others[index][at] ?? {})])]
        .filter(key => !isDeepStrictEqual(message[key], others[index][at]?.[key])).map(key => [index, at, key, message[key], others[index][at]?.[key]])))
    return { lengths: [mine, others].map(found => found.map(({ length }) => length)), fields: fields.slice(0, 3) }
}
/** Waits until both apps have the same chats, also those of the given places. */
async function same(s, ...more) {
    let mine, others
    await until(async () => {
        const used = [['second', 'second-c'], ['long', 'long-b'], ...more]
        mine = []
        others = []
        for (const place of used) { mine.push((await s.conversation(...place)).message); others.push((await s.peer.conversation(...place)).message) }
        return isDeepStrictEqual(mine, others)
    }, 'the same chats in both apps', 120_000).catch(error => { throw new Error(`${error.message}: ${JSON.stringify(difference(mine, others))}`) })
    assert.deepEqual(await chatsOf(s, s.library), await chatsOf(s.peer, s.library))
}
/** Waits until an app has nothing to send or to receive any more. */
const quiet = s => until(() => Date.now() - (s.app.ipc.findLast(({ command }) => /^(?:server_sync_lww_|pds_native_receive_)/.test(command))?.at ?? 0) > 5_000, 'an app that syncs nothing', 120_000)

let shade = 0
/** A reply with a new picture in the second app, which sends both to the server. */
async function pictureReply(s, label) {
    await s.at('second', 'second-c')
    const { message: before } = await s.conversation('second', 'second-c')
    s.plans.push({ parts: [`${label} `], images: [pixel(10, 200, shade += 20)] })
    await s.submit('What does it look like there?')
    await s.shown(label)
    await s.idle()
    await s.stored('second', 'second-c', value => value.length === before.length + 2 && last(value).data.includes('{{inlayeddata::'), 'the reply with a picture')
}
/** Sends, edits and changes a setting right away, and says how long each took. */
async function works(s, name) {
    const times = {}
    const timed = async (what, run) => { const from = Date.now(); await run(); times[what] = Date.now() - from }
    await timed('send', () => exchange(s, { character: 'long', chat: 'long-b', question: `Still there, ${name}?`, label: `${name}ANSWER`, plan: { parts: words(`${name}ANSWER`, 6) } }))
    const { message } = await s.conversation('long', 'long-b')
    await timed('edit', () => editMessage(s, message.length - 2, `${name}EDITED while the server is away.`, 'long', 'long-b'))
    await timed('setting', () => stillSaves(s))
    return times
}
const unavailable = 'The sync server is unavailable.'
const quick = times => assert.ok(Object.values(times).every(ms => ms < 12_000), `everything works at once: ${JSON.stringify(times)}`)
const syncNow = async s => {
    await syncPage(s)
    await until(() => s.do('clickText', 'Sync now').then(() => true), 'the button Sync now')
    await until(() => connected(s), 'the connection', 60_000)
    await leaveSettings(s)
}

/** The way to the server breaks while the app stores a page of the other one with a new picture. */
async function broken(s, state, name) {
    await s.at('long', 'long-b')
    await quiet(s)
    const done = s.expect()
    const step = 'pds_native_receive_advance', hold = await s.app.holdAt([step])
    try {
        await pictureReply(s.peer, `${name}PICTURE`)
        await hold.held(step)
        s.way.set(state)
        const got = async () => (await s.conversation('second', 'second-c')).message.some(({ data }) => data.includes(`${name}PICTURE`))
        assert.equal(await got(), false, 'the page was not stored yet')
        const from = Date.now()
        await hold.release(step)
        const times = await works(s, name)
        quick(times)
        await until(got, 'the rest of the page without the server', 20_000)
        const awayMs = Date.now() - from
        await s.noDialog()
        s.way.set('open')
        const at = Date.now()
        await syncNow(s)
        await same(s)
        const equalMs = Date.now() - at
        await s.at('second', 'second-c')
        await imagesOf(s, `${name}PICTURE`, 1)
        return { times, awayMs, equalMs }
    } catch (error) {
        await hold.release(step).catch(() => {})
        throw error
    } finally {
        s.way.set('open')
        await done()
    }
}

const receives = [
    ['19.1 two apps get the same library over a server', async s => {
        const [own, other] = s.server.configs
        await register(s, { ...own, endpoint: s.way.endpoint }, false)
        await quiet(s)
        await register(s.peer, other, true)
        const done = s.expect()
        await same(s)
        await done()
        const visible = [await s.app.evaluate('document.visibilityState'), await s.peer.app.evaluate('document.visibilityState')]
        return { visible, chats: Object.fromEntries(Object.entries(await chatsOf(s, s.library)).map(([id, { length }]) => [id, length])) }
    }],
    ['19.2 a send, an edit and a setting work at once when the server goes silent inside a page', s => broken(s, 'silent', 'SILENT')],
    ['19.3 the same when the server is gone inside a page', s => broken(s, 'closed', 'GONE')],
    ['19.4 the app ends inside a page and starts beside a silent server', async s => {
        await s.at('long', 'long-b')
        await quiet(s)
        const done = s.expect()
        try {
            const { reached } = await s.app.endAt('pds_native_receive_advance', true)
            await Promise.all([reached, pictureReply(s.peer, 'ENDEDPICTURE')])
            s.way.set('silent')
            const mark = s.mark(), from = Date.now()
            await s.app.launch()
            await s.ready()
            const startMs = Date.now() - from
            // The new window can cover the other app, and a page that is not seen syncs nothing.
            await s.peer.app.placed?.()
            const calls = s.app.ipc.slice(mark), found = calls.find(({ command }) => command === 'pds_native_receive_recover')?.result
            assert.ok(found?.some(({ state }) => ['admitting', 'producing', 'finalizing'].includes(state.phase)), `the page was open: ${JSON.stringify(found)}`)
            // The start asks the server and goes on after 4 s without an answer. What it does with the page comes before that and needs no server.
            const asked = calls.findIndex(({ command }) => command === 'server_sync_lww_activate'), ended = calls.findLast(({ command }, index) => index < asked && command === 'pds_native_receive_retire')
            assert.ok(ended, 'the page ends before the start asks the server')
            const pageMs = ended.at - calls[0].at
            // The request itself ends after 30 s. A start that waits for it takes longer than that.
            assert.ok(pageMs < 10_000 && startMs < 15_000, `the page took ${pageMs} ms and the start ${startMs} ms`)
            const times = await works(s, 'ENDED')
            quick(times)
            await s.dialog(unavailable, () => s.choose('OK'), 40_000)
            const toldMs = Date.now() - from
            s.way.set('open')
            await syncNow(s)
            await same(s)
            await s.at('second', 'second-c')
            await imagesOf(s, 'ENDEDPICTURE', 1)
            return { pageMs, startMs, times, toldMs }
        } finally {
            s.way.set('open')
            await done()
        }
    }],
    ['19.5 the app ends without sync beside a silent server and keeps what it did not send', async s => {
        await s.at('long', 'long-b')
        await quiet(s)
        const done = s.expect()
        try {
            s.way.set('silent')
            const { message } = await s.conversation('long', 'long-b'), index = message.length - 2, text = 'UNSENTEDITED just before the end.'
            await editMessage(s, index, text, 'long', 'long-b')
            const ended = s.app.close()
            ended.catch(() => {})
            await s.dialog('Synchronization is taking longer than usual.', () => s.choose('Exit without syncing'))
            const from = Date.now()
            await ended
            const endMs = Date.now() - from
            // A request that waits for the server ends after 30 s.
            assert.ok(endMs < 10_000, `the app took ${endMs} ms to end`)
            s.way.set('open')
            await s.app.launch()
            await s.ready()
            await s.peer.app.placed?.()
            assert.equal((await s.conversation('long', 'long-b')).message[index].data, text, 'the edit is still there')
            await syncNow(s)
            await same(s)
            return { endMs }
        } finally {
            s.way.set('open')
            await done()
        }
    }],
    ['19.6 the app starts beside a server that refuses the connection', async s => {
        await s.at('long', 'long-b')
        await quiet(s)
        const done = s.expect()
        await s.app.close()
        const back = await s.way.leave()
        try {
            const from = Date.now()
            await s.app.launch()
            await s.ready([[unavailable, 'OK']])
            const startMs = Date.now() - from
            assert.ok(startMs < 15_000, `the start took ${startMs} ms`)
            await until(async () => {
                await s.clear([[unavailable, 'OK']])
                return s.app.evaluate(text => __appRun.dialogs.some(dialog => dialog.text.includes(text)), unavailable)
            }, 'the notice about the server')
            const times = await works(s, 'REFUSED')
            quick(times)
            await back()
            await s.peer.app.placed?.()
            await syncNow(s)
            await same(s)
            return { startMs, times }
        } finally {
            await back().catch(() => {})
            await done()
        }
    }],
    ['19.7 Sync now during the last step of a page leaves the app usable', async s => {
        await s.at('long', 'long-b')
        await quiet(s)
        const done = s.expect()
        const step = 'pds_lww_finish_receive', hold = await s.app.holdAt([step])
        try {
            await pictureReply(s.peer, 'LASTSTEPPICTURE')
            await hold.held(step)
            const mark = s.mark()
            await syncPage(s)
            await until(() => s.do('clickText', 'Sync now').then(() => true), 'the button Sync now')
            await until(() => s.app.ipc.slice(mark).some(({ command }) => command === 'server_sync_notify_stop'), 'the stop of the running sync')
            await hold.release(step)
            await until(() => connected(s), 'the connection', 60_000)
            await s.noDialog()
            await leaveSettings(s)
            const times = await works(s, 'LASTSTEP')
            quick(times)
            await same(s)
            return { times }
        } finally {
            await hold.release(step).catch(() => {})
            await done()
        }
    }],
]

/** A question whose reply is stored in full and shown, also while the other app sends. */
async function says(s, place, name, plan) {
    // Only the app under test has its dialogs in the evidence of a check.
    try { await said(s, place, name, plan) }
    catch (error) {
        const seen = await s.app.evaluate(() => ({
            dialogs: __appRun.modals().map(__appRun.text),
            loading: __appRun.all('[data-chat-load-error]').map(__appRun.text),
            composer: document.querySelector('.text-input-area')?.value,
        }))
        const rows = (await s.rows()).sort((a, b) => b.index - a.index).slice(0, 3).map(({ index, text }) => [index, text.slice(0, 60)])
        throw new Error(`${error.message}; that app shows ${JSON.stringify({ ...seen, rows })}`)
    }
}
async function said(s, [character, chat], name, plan = {}) {
    const { message: before } = await s.conversation(character, chat)
    const question = `Question of ${name}.`, parts = words(name, plan.count ?? 6)
    s.plans.push({ parts, ...plan, question })
    await s.submit(question)
    await s.shown(name)
    await s.idle()
    await s.stored(character, chat, value => value.length === before.length + 2 && last(value).data.trim() === parts.join('').trim(), `the reply ${name}`)
}
/** The last messages on the screen are the stored ones. */
async function shows(s, character, chat, count) {
    await s.at(character, chat)
    const wanted = (await s.conversation(character, chat)).message.map(({ data }, index) => [index, data.trim()]).slice(-count)
    await onScreen(s, wanted)
}
/** The open chat shows these messages, without being opened again. */
async function onScreen(s, wanted) {
    let rows
    await until(async () => {
        rows = await s.rows()
        return wanted.every(([index, text]) => rows.some(row => row.index === index && row.text === text))
    }, 'the stored messages on the screen').catch(error => {
        throw new Error(`${error.message}: ${JSON.stringify({ stored: wanted, shown: rows.map(({ index, text }) => [index, text.slice(0, 60)]) })}`)
    })
}
/** The same for the messages with these texts, each of which is stored once. */
async function storedOnScreen(s, place, ...texts) {
    const { message } = await s.conversation(...place)
    await onScreen(s, texts.map(text => {
        const at = message.flatMap(({ data }, index) => data.trim() === text ? [index] : [])
        assert.equal(at.length, 1, `${text} is stored once`)
        return [at[0], text]
    }))
}
const mine = ['long', 'long-b'], theirs = ['second', 'second-c']
const reloads = Number(process.env.APP_RUN_RELOADS ?? 3)
const conflicts = (s, mark) => s.app.ipc.slice(mark).filter(({ answer, result }) => answer === 'error' && result?.code === 'revision-conflict').map(({ command }) => command)

/** A message without a reply. */
async function notes(s, place, text) {
    await s.at(...place)
    await s.submit(`/send ${text}`)
    await s.stored(...place, value => last(value).data === text, `the message ${text}`)
}
/** Gives a chat another name in the list on the left. */
async function renames(s, place, name) {
    await s.at(...place)
    const { name: before } = await s.conversation(...place)
    const pencil = () => s.app.evaluate(() => {
        const found = __appRun.all('button svg.lucide-pencil').filter(element => !element.closest('[data-chat-index]'))
        if (found.length !== 1) throw new Error(`${found.length} pencils beside the chats`)
        found[0].closest('button').click()
    })
    await pencil()
    const field = await until(() => s.app.evaluate(value => {
        const found = __appRun.all('button[data-risu-chat-idx] input').find(element => element.value === value)
        return found && `button[data-risu-chat-idx="${found.closest('button').dataset.risuChatIdx}"] input`
    }, before), 'the field for the name')
    await s.do('fill', field, name)
    await until(async () => (await s.conversation(...place)).name === name, 'the stored name')
    await pencil()
}
const editorAt = index => `[data-chat-index="${index}"] textarea`
async function typeOver(s, index, text) {
    await s.press(index, '.button-icon-edit')
    await until(() => s.app.evaluate(value => __appRun.all(value).length === 1, editorAt(index)), 'the editor')
    await s.do('fill', editorAt(index), text)
}
/** Saves the only open editor, wherever its message is now, and expects its text to be stored without a notice. */
async function saveOpen(s, place, text) {
    const open = await s.app.evaluate(() => __appRun.all('[data-chat-index] textarea').map(element => ({ index: Number(element.closest('[data-chat-index]').dataset.chatIndex), text: element.value })))
    assert.deepEqual(open.map(value => value.text), [text], 'the typed text stays in the editor')
    const from = await s.app.evaluate(() => __appRun.dialogs.length), notices = () => s.app.evaluate(start => __appRun.dialogs.slice(start).map(dialog => dialog.text), from)
    await s.press(open[0].index, '.button-icon-edit')
    const saved = async () => (await s.conversation(...place)).message.filter(({ data }) => data === text).length === 1
    await until(async () => (await notices()).length || saved(), 'the end of the save', 20_000).catch(() => {})
    assert.deepEqual({ notices: await notices(), stored: await saved() }, { notices: [], stored: true })
    return open[0].index
}

/**
 * A chat whose reply is still running is opened while the page of the other app is taken over: the app has noted what it
 * holds, and has not stored the page yet.
 */
async function openedMeanwhile(s, { replying, beside, label, there, open, meanwhile = () => {} }) {
    await s.at(...beside)
    await s.at(...replying)
    await s.peer.at(...theirs)
    await quiet(s)
    const { message: before } = await s.conversation(...replying), other = await s.conversation(...beside)
    const parts = words(label, 6), reply = parts.join('').trim(), from = s.main().length
    s.plans.push({ parts, holdAfter: 4 })
    await s.submit('What is written beside the page?')
    await until(() => s.main()[from]?.held, 'the held stream')
    await s.shown(label)
    await open(other)
    await until(() => s.opened(last(other.message)), 'the other chat')
    await quiet(s)
    const read = 'pds_read_conversation', look = 'pds_read_native_receive_evidence', mark = s.mark(), hold = await s.app.holdAt([read, look])
    try {
        await open({ name: (await s.peer.conversation(...replying)).name }, replying)
        // The app first reads the whole chat that it leaves. The record of a call can come after the call is held.
        for (let count = 0; ; count++) {
            await hold.held(read)
            const call = await until(() => s.app.ipc.slice(mark).filter(({ command }) => command === read)[count], 'the record of the held read')
            if (call.args.conversationId === replying[1]) break
            await hold.pass(read)
        }
        await there(s.peer)
        await hold.held(look)
        await hold.release(read)
        await s.shown(label)
        await meanwhile(before)
    } finally {
        await hold.release(read).catch(() => {})
        await hold.release(look).catch(() => {})
    }
    await quiet(s)
    s.provider.release()
    await s.stored(...replying, value => value.some(({ data }) => data.trim() === reply), 'the whole reply')
    await s.idle()
    await s.noDialog()
    return { reply, calls: s.app.ipc.slice(mark).map(({ command }) => command).filter(command => /^pds_(?:native_receive_|read_native_receive_|read_conversation$|commit)/.test(command)) }
}
/** Restarts both apps, because macOS hides the second window behind the new one of the first app, and its page then stops to sync. */
async function restart(s) {
    for (const { app } of [s, s.peer]) await app.close()
    for (const each of [s, s.peer]) {
        await each.app.launch()
        await each.ready()
    }
}

/** The core stores the replies of a chat by itself, also in the middle of what the app does with a page of the other one. */
const pages = [
    ['19.8 two apps whose replies stream get the same library', receives[0][1]],
    ['19.9 a reply ends between the two looks at the store for a received page', async s => {
        await s.at(...mine)
        await s.peer.at(...theirs)
        await quiet(s)
        const step = 'pds_read_native_receive_evidence', from = s.main().length, parts = words('ENDSBESIDE', 6)
        const { message: before } = await s.conversation(...mine)
        s.plans.push({ parts, holdAfter: 4 })
        await s.submit('What ends beside a page?')
        await until(() => s.main()[from]?.held, 'the held stream')
        await s.shown('ENDSBESIDE')
        const mark = s.mark(), hold = await s.app.holdAt([step])
        let between = false
        try {
            await says(s.peer, theirs, 'RECEIVEDPAGE')
            // The second look after the last step of the page comes right before the page goes to the screen. An app without it has nothing to hold here.
            while (!between && await hold.held(step, 20_000).then(() => true, () => false)) {
                const calls = s.app.ipc.slice(mark).map(({ command }) => command), stored = calls.lastIndexOf('pds_native_receive_advance')
                between = stored >= 0 && calls.slice(stored).filter(command => command === step).length > 1
                if (!between) await hold.pass(step)
            }
            s.provider.release()
            await s.stored(...mine, value => value.length === before.length + 2 && last(value).data.trim() === parts.join('').trim(), 'the whole reply')
        } finally { await hold.release(step).catch(() => {}) }
        await s.idle()
        await s.noDialog()
        await shows(s, ...mine, 2)
        await shows(s, ...theirs, 2)
        await same(s)
        const times = await works(s, 'BESIDEPAGE')
        quick(times)
        return { between, conflicts: conflicts(s, mark), times }
    }],
    ['19.10 replies are stored while pages keep arriving', async s => {
        await s.at(...mine)
        await s.peer.at(...theirs)
        await quiet(s)
        const noted = app => app.evaluate(() => __appRun.bars.length), barsBefore = [await noted(s.app), await noted(s.peer.app)]
        const mark = s.mark(), others = s.peer.mark(), each = async (app, place, names, plan) => { for (const name of names) await says(app, place, name, plan) }
        // One long reply beside the pages, then short ones, of which each is stored in several steps.
        await Promise.all([says(s, mine, 'LONGBESIDE', { count: 250, delayMs: 50 }), each(s.peer, theirs, ['PAGEA', 'PAGEB', 'PAGEC', 'PAGED', 'PAGEE'])])
        await Promise.all([each(s, mine, ['SHORTA', 'SHORTB', 'SHORTC', 'SHORTD', 'SHORTE']), each(s.peer, theirs, ['PAGEF', 'PAGEG', 'PAGEH', 'PAGEI', 'PAGEJ'])])
        await s.noDialog()
        await s.peer.noDialog()
        // The bar over a chat whose rows did not come stays until its button is pressed.
        const bars = () => Promise.all([s.app, s.peer.app].map((app, index) => app.evaluate(count => __appRun.bars.slice(count).map(({ at }) => at), barsBefore[index])))
        for (const [name, { app }] of [['first', s], ['second', s.peer]]) {
            await until(() => app.evaluate(() => __appRun.all('[data-chat-load-error]').length === 0), `a loaded chat in the ${name} app, bars at ${JSON.stringify(await bars())}`, 5_000)
        }
        await same(s)
        await shows(s, ...mine, 4)
        await shows(s, ...theirs, 4)
        return { bars: await bars(), conflicts: [conflicts(s, mark), conflicts(s.peer, others)], received: s.app.ipc.slice(mark).filter(({ command, answer }) => command === 'server_sync_lww_ack' && answer === 'ok').length }
    }],
    ['19.11a a message is edited in a chat that was opened while a page was taken over', async s => {
        const place = mine, text = 'EDITEDMEANWHILE in the opened chat.'
        let index
        const { reply, calls } = await openedMeanwhile(s, { replying: place, beside: ['long', 'long-a'], label: 'OPENEDCHAT', there: peer => notes(peer, theirs, 'A row beside the opened chat.'), open: ({ name }) => s.pressChat(name),
            meanwhile: async before => {
                index = before.length - 2
                await typeOver(s, index, text)
                // The app stores no edit of a message during a reply.
                const done = s.expect()
                await s.notice('Wait until the current response finishes.', () => s.press(index, '.button-icon-edit'))
                await done()
            } })
        await saveOpen(s, place, text)
        await storedOnScreen(s, place, text, reply)
        await same(s)
        await restart(s)
        assert.equal((await s.conversation(...place)).message[index].data, text, 'the edited text after a restart')
        return { calls }
    }],
    // The core keeps received messages of this chat back until its reply has ended, but not its name.
    ['19.11b a received name shows in a character that was opened while a page was taken over', async s => {
        const name = 'Named meanwhile', shown = () => s.app.evaluate(() => __appRun.all('button[data-risu-chat-idx]').map(element => __appRun.text(element)))
        let early
        const { reply, calls } = await openedMeanwhile(s, { replying: theirs, beside: mine, label: 'OPENEDCHARACTER', there: peer => renames(peer, theirs, name),
            open: (_, [character] = mine) => s.app.evaluate(id => { document.querySelector(`[data-char-id="${id}"]`).click() }, character) })
        await until(async () => (await s.conversation(...theirs)).name === name, 'the received name in the store')
        await until(async () => (early = await shown()).some(text => text.includes(name)), 'the received name in the list').catch(error => { throw new Error(`${error.message}: ${JSON.stringify(early)}`) })
        await storedOnScreen(s, theirs, reply)
        await same(s)
        const times = await works(s, 'AFTEROPENING')
        quick(times)
        await same(s)
        for (const each of [s, s.peer]) assert.equal((await each.conversation(...theirs)).name, name)
        return { calls, times }
    }],
    ['19.12a a message is edited here and in the other app while its editor is open', async s => {
        const place = mine, text = 'TYPEDHERE over the received edit.', received = 'RECEIVEDEDIT of the same message.'
        await s.at(...place)
        await s.peer.at(...place)
        await quiet(s)
        const { message: before } = await s.conversation(...place), index = before.length - 2
        await typeOver(s, index, text)
        await editMessage(s.peer, index, received, ...place)
        await s.stored(...place, value => value[index].data === received, 'the received edit')
        await quiet(s)
        await saveOpen(s, place, text)
        const { message } = await s.conversation(...place)
        assert.deepEqual(message.map(({ data }) => data), before.map(({ data }, at) => at === index ? text : data))
        await storedOnScreen(s, place, text)
        await same(s)
    }],
    ['19.12b a message is added above the one whose editor is open', async s => {
        const place = ['crowned', 'crowned-chat'], text = 'TYPEDBELOW a received message.'
        await s.at(...place)
        await s.peer.at(...place)
        await quiet(s)
        const { message: before } = await s.conversation(...place), index = before.length - 2
        await typeOver(s, index, text)
        await s.peer.do('click', '[risu-btn="crown"]')
        await s.stored(...place, value => value.length === before.length + 1, 'the received message')
        await quiet(s)
        const at = await saveOpen(s, place, text)
        const { message } = await s.conversation(...place)
        assert.deepEqual(message.map(({ data }) => data), ['A message above all others.', ...before.map(({ data }, row) => row === index ? text : data)])
        await storedOnScreen(s, place, text)
        await same(s, place)
        return { from: index, at }
    }],
    // The new page takes the received page up again. The end of the reply, which the core goes on with, moves the store between the looks of that start.
    ['19.13 the page is loaded again inside a received page while a reply ends', async s => {
        const step = 'pds_native_receive_advance', tries = []
        await s.peer.at(...theirs)
        for (let count = 0; count < reloads; count++) {
            const label = `RELOADED${count}X`, parts = words(label, 6), note = `A row beside reload ${count}.`, from = s.main().length
            await s.at(...mine)
            await quiet(s)
            const { message: before } = await s.conversation(...mine)
            s.plans.push({ parts, holdAfter: 4 })
            await s.submit(`What ends beside reload ${count}?`)
            await until(() => s.main()[from]?.held, 'the held stream')
            await s.shown(label)
            const mark = s.mark(), hold = await s.app.holdAt([step])
            try {
                await notes(s.peer, theirs, note)
                await hold.held(step)
            } finally { await hold.release(step) }
            // From before the reload until after the new page has begun.
            const wait = (count % 8) * 150 - 450, done = s.expect()
            const released = delay(Math.max(0, wait)).then(() => s.provider.release())
            await delay(Math.max(0, -wait))
            await s.app.reload()
            // What the new page does counts.
            await done()
            await released
            await s.ready()
            await s.stored(...mine, value => value.length === before.length + 2 && last(value).data.trim() === parts.join('').trim(), 'the whole reply')
            await s.stored(...theirs, value => last(value).data === note, 'the received row')
            await s.at(...mine)
            await s.shown(label)
            await s.idle()
            await s.noDialog()
            tries.push({ wait, conflicts: conflicts(s, mark) })
        }
        await same(s)
        const times = await works(s, 'AFTERRELOADS')
        quick(times)
        await same(s)
        return { tries, times }
    }],
    // The check before this one meets that moment only by chance, so here the looks at the store wait for the end of the reply.
    ['19.14 a reply ends between the looks of a start that takes a received page up again', async s => {
        if (process.platform === 'win32') return { skipped: true }
        const step = 'pds_native_receive_advance', look = 'pds_read_native_receive_evidence', tries = []
        const since = (calls, command) => calls.includes(command) ? calls.slice(calls.lastIndexOf(command)).filter(value => value === look).length : 0
        const moments = {
            first: () => true,
            second: calls => since(calls, step) === 1,
            third: calls => since(calls, step) === 2,
            // The start takes the next page right after this one.
            next: calls => since(calls, 'pds_lww_finish_receive') === 1,
        }
        await s.peer.at(...theirs)
        for (const [which, here] of Object.entries(moments)) {
            const label = `TAKENUP${which.toUpperCase()}`, parts = words(label, 6), note = `A row before the ${which} look.`, from = s.main().length
            await s.at(...mine)
            await quiet(s)
            const { message: before } = await s.conversation(...mine)
            const whole = value => value.length === before.length + 2 && last(value).data.trim() === parts.join('').trim()
            s.plans.push({ parts, holdAfter: 4 })
            await s.submit(`What ends at the ${which} look?`)
            await until(() => s.main()[from]?.held, 'the held stream')
            await s.shown(label)
            const open = await s.app.holdAt([step])
            let looks
            try {
                await notes(s.peer, theirs, note)
                await open.held(step)
                looks = await s.app.holdAt([look], { reload: true })
            } finally { await open.release(step) }
            const done = s.expect()
            await s.app.reload()
            // What the new page does counts.
            await done()
            const mark = s.mark()
            let reached = false, ended = false
            try {
                while (!reached && await looks.held(look, 20_000).then(() => true, () => false)) {
                    reached = here(s.app.ipc.slice(mark).map(({ command }) => command))
                    if (!reached) await looks.pass(look)
                }
                s.provider.release()
                // A page that stores the end only after the received page has nothing between its looks.
                ended = await until(async () => whole((await s.conversation(...mine)).message), 'the end of the reply', 10_000).then(() => true, () => false)
            } finally { await looks.release(look) }
            await s.ready()
            await s.stored(...mine, whole, 'the whole reply')
            await s.stored(...theirs, value => last(value).data === note, 'the received row')
            await s.at(...mine)
            await s.shown(label)
            await s.idle()
            await s.noDialog()
            tries.push({ which, reached, ended, conflicts: conflicts(s, mark) })
        }
        await same(s)
        const times = await works(s, 'AFTERLOOKS')
        quick(times)
        await same(s)
        return { tries, times }
    }],
]

/** Only with a server to run. */
export const syncGroups = [
    { id: 'sync', session: SyncSession, options: origin => ({ root: { useStreaming: false }, preset: { customAPIFormat: 5, forceReplaceUrl: `${origin}/gemini`,
        // A model that takes pictures. For any other the page describes them with a model that it fetches first.
        customProxyRequestModel: 'gemini-app-run', outputImageModal: true, enableCustomFlags: true, customFlags: [0, 8] } }), checks: receives },
    { id: 'pages', session: SyncSession, options: () => ({ more: [crowned()] }), checks: pages },
]
