import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createDecipheriv, createHash } from 'node:crypto'
import { mkdtempSync, readFileSync, writeFileSync } from 'node:fs'
import { request as forward } from 'node:http'
import { createServer } from 'node:https'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { crc32, inflateSync } from 'node:zlib'
import { PhoneSession } from './apple/phone.mjs'
import { atEnd, atRest, closeSettings, exchange, heldReply, jump, last, openSettings, places, total, unchanged, words } from './checks.mjs'
import { until } from './app.mjs'
import { marked, marks, pixel, token } from './fixture.mjs'

const added = (message, before) => message.slice(before.length).map(({ role, data }) => ({ role, data }))

/** Leaves the app behind two others, as the system freezes only what is not the previous app. */
async function leave(s) {
    s.app.socket.close()
    await s.app.shell('am start -W -a android.settings.SETTINGS')
    await delay(1_000)
    await s.app.shell('am start -W -a android.settings.DATE_SETTINGS')
    await s.app.shell('am start -W -a android.intent.action.DIAL')
}
const front = s => s.app.shell('am start -W -n io.github.rsyumi.risunest/.MainActivity', 120_000)
/** The process that runs after the former one ended by itself. */
async function followed(s, former) {
    const { exited } = s.app
    await s.app.adopt(former)
    const exit = await exited
    // The end of the former process was the point of the check.
    s.app.exits.splice(s.app.exits.indexOf(exit), 1)
    await s.ready()
    return exit.reason
}

/** The text that a reply had for longer than the pause between two saves outlives its process, and the chat answers again. */
async function afterInterruption(s, before, question, label, next) {
    const requests = s.main().length
    s.provider.release()
    await delay(3_000)
    const { message } = await s.conversation('long', 'long-a')
    unchanged(message, before)
    assert.equal(message[before.length]?.data, question)
    assert.ok(message.length === before.length + 2 && last(message).data.startsWith(label), `stored: ${JSON.stringify(added(message, before))}`)
    assert.equal(s.main().length, requests, 'nothing is requested again')
    await s.at('long', 'long-a')
    await s.shown(label)
    const result = await exchange(s, { question: `After ${label}.`, label: next })
    return { stored: added(message, before), request: result.request }
}

const android = [
    ['9.1 a chat is exported through the file dialog', async s => {
        await s.at('second', 'second-c')
        const done = s.expect()
        const options = await exportChat(s, 'Thirty')
        await s.app.saveFile()
        await s.dialog('exported', () => s.choose('OK'), 60_000)
        await done()
        const files = (await s.app.shell('ls /sdcard/Download')).split('\n').filter(name => name.endsWith('.json'))
        assert.equal(files.length, 1)
        const file = JSON.parse(await s.app.shell(`cat '/sdcard/Download/${files[0]}'`))
        const { message } = await s.conversation('second', 'second-c')
        assert.deepEqual(file.data.message.map(({ data }) => data), message.map(({ data }) => data))
        await s.app.shell(`rm '/sdcard/Download/${files[0]}'`)
        return { options, name: files[0].replace(/\d/g, '0'), type: file.type, messages: file.data.message.length }
    }],
    ['9.2 a reply goes on while other apps are in front', async s => {
        const before = await heldReply(s, 'Question from behind.', 'BEHIND')
        const request = s.main().at(-1), requests = s.main().length
        const pid = s.app.child.pid
        await s.app.collect()
        await leave(s)
        const standing = []
        for (const wait of [5_000, 30_000, 40_000]) { await delay(wait); standing.push(await s.app.standing()) }
        s.provider.release()
        await until(() => request.finished || request.closed, 'the end of the reply')
        await delay(5_000)
        standing.push(await s.app.standing())
        await delay(30_000)
        standing.push(await s.app.standing())
        assert.ok(request.finished, 'the app read the reply to its end')
        await front(s)
        assert.equal(await s.app.pid(), pid, 'the app was not ended')
        await s.app.attach(s.app.port)
        await s.shown('BEHIND')
        await s.idle()
        const { message } = await s.stored('long', 'long-a', value => value.length === before.length + 2 && last(value).data.trim().endsWith('end.'), 'the whole reply')
        unchanged(message, before)
        assert.equal(s.main().length, requests)
        const { request: next } = await exchange(s, { question: 'After the return.', label: 'RETURNED' })
        return { standing, stored: last(message).data, next }
    }],
    ['9.3 the page is lost during a reply', async s => {
        const before = await heldReply(s, 'Question of the lost page.', 'LOSTPAGE')
        await delay(4_000)
        const done = s.expect(), former = s.app.child.pid, from = Date.now()
        await s.app.collect()
        await s.app.shell(`kill -9 ${await s.app.renderer()}`)
        const reason = await followed(s, former)
        const ms = Date.now() - from
        const result = await afterInterruption(s, before, 'Question of the lost page.', 'LOSTPAGE', 'AFTERLOSS')
        await done()
        return { ms, reason, ...result }
    }],
    ['9.4 the page is lost behind other apps during a reply', async s => {
        const before = await heldReply(s, 'Question of the hidden page.', 'HIDDENPAGE')
        await delay(4_000)
        const done = s.expect(), former = s.app.child.pid
        await s.app.collect()
        await leave(s)
        await delay(3_000)
        await s.app.shell(`kill -9 ${await s.app.renderer()}`)
        await delay(5_000)
        const alive = await s.app.pid() === former, standing = await s.app.standing()
        // The reply could still end in the process that stays until the user returns.
        s.provider.release()
        await delay(5_000)
        await front(s)
        const reason = await followed(s, former)
        const result = await afterInterruption(s, before, 'Question of the hidden page.', 'HIDDENPAGE', 'AFTERHIDDEN')
        await done()
        return { alive, standing, reason, ...result }
    }],
    ['9.5 the process is ended during a reply', async s => {
        const before = await heldReply(s, 'Question of the ended process.', 'ENDEDPROCESS')
        await delay(4_000)
        const done = s.expect(), { exited, child } = s.app
        await s.app.collect()
        await s.app.shell(`kill -9 ${child.pid}`)
        await exited
        s.app.exits.pop()
        await until(async () => !await s.app.pid() || await s.app.pid() !== child.pid, 'the end of the process')
        await s.app.launch()
        await s.ready()
        const result = await afterInterruption(s, before, 'Question of the ended process.', 'ENDEDPROCESS', 'AFTERENDING')
        await done()
        return result
    }],
    ['9.6 everything is there after leaving with Back', async s => {
        await delay(1_000)
        const before = await s.conversation('long', 'long-a')
        const exit = await s.app.restart()
        await s.ready()
        assert.deepEqual(await s.conversation('long', 'long-a'), before)
        return { exit, messages: before.message.length }
    }],
]

const securePort = 14_443
/** The synthetic provider behind a certificate of a new authority, which the emulator does not know yet. */
async function secure(s) {
    const directory = mkdtempSync(join(tmpdir(), 'app-run-tls-'))
    const openssl = (...args) => execFileSync('openssl', args, { cwd: directory, stdio: 'pipe', encoding: 'utf8' }).trim()
    openssl('req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-keyout', 'authority.key', '-out', 'authority.pem', '-days', '30', '-subj', '/CN=App Run Authority')
    openssl('req', '-newkey', 'rsa:2048', '-nodes', '-keyout', 'server.key', '-out', 'server.csr', '-subj', '/CN=localhost', '-addext', 'subjectAltName=DNS:localhost')
    openssl('x509', '-req', '-in', 'server.csr', '-CA', 'authority.pem', '-CAkey', 'authority.key', '-CAcreateserial', '-out', 'server.pem', '-days', '30', '-copy_extensions', 'copy')
    const server = createServer({ key: readFileSync(join(directory, 'server.key')), cert: readFileSync(join(directory, 'server.pem')) }, (request, response) => {
        const inner = forward(new URL(request.url, s.provider.origin), { method: request.method, headers: request.headers }, answer => {
            response.writeHead(answer.statusCode, answer.headers)
            answer.pipe(response)
        })
        request.pipe(inner)
    })
    await new Promise((accept, reject) => { server.once('error', reject); server.listen(securePort, '127.0.0.1', accept) })
    await s.app.adb(['reverse', `tcp:${securePort}`, `tcp:${securePort}`])
    const refusals = []
    server.on('tlsClientError', error => refusals.push(error.code ?? error.message))
    return {
        refusals,
        close: () => { server.closeAllConnections(); server.close() },
        /** Puts the authority where the system keeps the ones that a user installed. */
        async trust() {
            await s.app.adb(['push', join(directory, 'authority.pem'), '/data/local/tmp/authority.pem'])
            const name = `${openssl('x509', '-in', 'authority.pem', '-noout', '-subject_hash_old')}.0`, store = '/data/misc/user/0/cacerts-added'
            await s.app.shell(`set -e; mkdir -p ${store}; cp /data/local/tmp/authority.pem ${store}/${name}; chown -R system:system ${store}; chmod 755 ${store}; chmod 644 ${store}/${name}; restorecon -R ${store}`)
        },
    }
}

const encrypted = [
    ['9.7 the system decides whether a provider is trusted', async s => {
        const server = await secure(s)
        try {
            await s.at('second', 'second-c')
            const before = (await s.conversation('second', 'second-c')).message
            const done = s.expect()
            await s.submit('Question to a stranger.')
            await until(() => s.app.evaluate(() => __appRun.modals().length > 0), 'the refusal')
            await s.choose('Show Error Details')
            const refusal = await s.app.evaluate(() => __appRun.modals().map(__appRun.text).join(' | ').slice(0, 600))
            await s.choose('OK')
            await s.idle()
            await done()
            assert.equal(s.main().length, 0, 'nothing reached the provider')
            assert.ok(server.refusals.length, `the app met the certificate: ${refusal}`)
            assert.equal((await s.conversation('second', 'second-c')).message.length, before.length + 1)
            await server.trust()
            await s.app.restart()
            await s.app.adb(['reverse', `tcp:${securePort}`, `tcp:${securePort}`])
            await s.ready()
            const { request, steps } = await exchange(s, { character: 'second', chat: 'second-c', question: 'Question to a friend.', label: 'ENCRYPTED' })
            return { refusal, refusals: server.refusals, request, steps }
        } catch (error) {
            throw new Error(`${error.message}; refused handshakes: ${server.refusals.join(' ')}`)
        } finally { server.close() }
    }],
]

/** The picture of the message and its size once it is decoded. */
const pictured = s => s.app.evaluate(() => __appRun.all('.chattext img').map(image => ({ width: image.naturalWidth, source: image.src.slice(0, 40) })))
const inline = [
    ['9.9 a picture in the reply', async s => {
        await s.at('second', 'second-c')
        const before = (await s.conversation('second', 'second-c')).message, mark = s.mark(), from = s.main().length
        s.plans.push({ parts: ['PICTUREREPLY of a harbour.'], picture: true })
        await s.submit('Draw the harbour.')
        const request = await s.request(from)
        await s.shown('PICTUREREPLY of a harbour.')
        await s.idle()
        const { message } = await s.stored('second', 'second-c', value => value.length === before.length + 2, 'the stored reply')
        assert.match(last(message).data, /^\{\{inlayeddata::[^{}]+\}\}\s+PICTUREREPLY of a harbour\.$/)
        const shown = await until(async () => { const images = await pictured(s); return images.some(({ width }) => width > 0) && images }, 'the picture')
        assert.equal(shown.length, 1)
        await s.app.screenshot('picture')
        await s.ranOnRoute(mark)
        await s.app.restart()
        await s.ready()
        await s.at('second', 'second-c')
        await s.shown('PICTUREREPLY of a harbour.')
        const again = await until(async () => { const images = await pictured(s); return images.some(({ width }) => width > 0) && images }, 'the picture after a restart')
        assert.deepEqual([again.length, last((await s.conversation('second', 'second-c')).message).data], [1, last(message).data])
        return { path: request.path, stored: last(message).data.replace(/::[^}]+/, '::id'), shown, again }
    }],
    ['9.10 a picture in a second variant and in a continued reply', async s => {
        await s.at('second', 'second-c')
        const before = (await s.conversation('second', 'second-c')).message, mark = s.mark()
        const answered = async (label, press) => {
            const from = s.main().length
            s.plans.push({ parts: [`${label} of a harbour.`], picture: true })
            await press()
            await s.request(from)
            await s.shown(label)
            await s.idle()
            const { message } = await s.stored('second', 'second-c', value => value.length === before.length && last(value).data.endsWith(`${label} of a harbour.`), label)
            return last(message).data
        }
        const variant = await answered('PICTUREREROLL', () => s.press(before.length - 1, '.button-icon-reroll'))
        assert.match(variant, /^\{\{inlayeddata::[^{}]+\}\}\s+PICTUREREROLL of a harbour\.$/)
        // The chat goes to a new reply once, some time after it is there.
        const resting = () => until(async () => {
            const look = () => s.app.evaluate(index => ({ at: Math.round(document.querySelector(`[data-chat-index="${index}"]`).getBoundingClientRect().top),
                end: Math.round(-document.querySelector('.default-chat-screen').scrollTop) }), before.length - 1)
            const from = await look()
            await delay(1_000)
            const to = await look()
            return from.at === to.at && from.end === to.end && to
        }, 'a chat at rest')
        const { at, end } = await resting()
        assert.ok(Math.abs(end) <= 1, `the chat stands ${end} px above its end after the second variant`)
        const continued = await answered('PICTURECONTINUED', () => s.menu('Continue Response'))
        assert.ok(continued.startsWith(variant), 'the first part stays')
        assert.match(continued.slice(variant.length), /^\s*\{\{inlayeddata::[^{}]+\}\}\s+PICTURECONTINUED of a harbour\.$/)
        const moved = (await resting()).at - at
        assert.ok(Math.abs(moved) <= 1, `the message that grew moved by ${moved} px`)
        const shown = await until(async () => { const images = await pictured(s); return images.filter(({ width }) => width > 0).length === 2 && images }, 'both pictures')
        await s.ranOnRoute(mark)
        return { continued: continued.replace(/::[^}]+/g, '::id'), shown }
    }],
    ['9.11 a picture in the reply to a translation', async s => {
        await s.at('second', 'second-c')
        const asked = () => s.provider.requests.filter(({ kind }) => kind === 'translate')
        s.translation = () => ({ parts: ['PICTURETRANSLATION of a harbour.'], picture: true })
        const { message } = await s.conversation('second', 'second-c')
        await s.press(message.length - 1, '.button-icon-translate')
        await s.shown('PICTURETRANSLATION')
        await s.idle()
        await delay(1_000)
        assert.equal(asked().length, 1, 'one paid request')
        // A translation is shown as it came, so its picture stays the name of the stored file.
        const { text } = (await s.rows()).find(({ text }) => text.includes('PICTURETRANSLATION'))
        assert.match(text, /\{\{inlayeddata::[^{}]+\}\}/)
        return { path: asked()[0].path, text: text.replace(/::[^}]+/g, '::id') }
    }],
]

/** Asks the page for the end as the second press of Back does, also while a dialog of the page is open. */
async function leaves(s) {
    await s.app.collect()
    s.app.wanted = true
    const { exited } = s.app, from = Date.now()
    await s.app.evaluate(() => { window.dispatchEvent(new CustomEvent('risu-native-lifecycle', { detail: { reason: 'exit', ackToken: 'app-run' } })) })
    if (!await Promise.race([exited, delay(40_000)])) {
        const dialogs = await s.app.evaluate(() => __appRun.modals().map(__appRun.text)).catch(String)
        s.app.kill()
        await exited
        throw new Error(`the app stays open: ${JSON.stringify(dialogs)}`)
    }
    const ms = Date.now() - from
    s.app.socket.close()
    s.provider.release()
    await s.app.launch()
    await s.ready()
    return ms
}
async function leftReply(s, before, question, label, next) {
    const { message } = await s.conversation('long', 'long-a')
    unchanged(message, before)
    assert.equal(message[before.length]?.data, question)
    assert.ok(message.length <= before.length + 2 && total(message, label) <= 1, `stored: ${JSON.stringify(added(message, before))}`)
    const { request } = await exchange(s, { question: `After ${label}.`, label: next })
    return { stored: added(message, before), request }
}

const closing = [
    ['9.16 the app closes right after Stop', async s => {
        const before = await heldReply(s, 'Question to stop.', 'STOPPEDCLOSE')
        const done = s.expect()
        await s.stop()
        const ms = await leaves(s)
        await done()
        return { ms, ...await leftReply(s, before, 'Question to stop.', 'STOPPEDCLOSE', 'AFTERSTOPCLOSE') }
    }],
    ['9.17 the app closes while a script of the reply waits for an answer', async s => {
        await s.at('dialogs', 'dialogs-chat')
        const before = (await s.conversation('dialogs', 'dialogs-chat')).message
        s.plans.push({ parts: ['WAITINGSCRIPT ', 'and ', 'end.'], delayMs: 40 })
        const done = s.expect()
        await s.submit('Ask me and wait.')
        await s.dialog('Keep the synthetic reply?', undefined, 60_000)
        const ms = await leaves(s)
        await done()
        const { message } = await s.conversation('dialogs', 'dialogs-chat')
        unchanged(message, before)
        assert.deepEqual(added(message, before).map(({ data }) => data.trim()), ['Ask me and wait.', 'WAITINGSCRIPT and end.'])
        const { request } = await exchange(s, { character: 'second', chat: 'second-c', question: 'After the script.', label: 'AFTERSCRIPT' })
        return { ms, request }
    }],
    ['9.18 the app closes during a reply on a busy device', async s => {
        const before = await heldReply(s, 'Question of the busy device.', 'BUSYDEVICE')
        const done = s.expect()
        const busy = s.app.shell(`for i in 1 2 3 4 5 6; do timeout 60 sh -c 'while :; do :; done' & done
            for i in 1 2; do timeout 60 sh -c "while :; do dd if=/dev/zero of=/data/local/tmp/app-run-$i bs=1M count=200 conv=fsync 2>/dev/null; done" & done; wait; rm -f /data/local/tmp/app-run-*`, 0).catch(() => {})
        await delay(3_000)
        const ms = await leaves(s)
        await busy
        await done()
        return { ms, ...await leftReply(s, before, 'Question of the busy device.', 'BUSYDEVICE', 'AFTERBUSY') }
    }],
]

const phone = [
    ['9.8 a send, a reroll and a stop on the screen of a phone', async s => {
        const width = await s.app.evaluate('innerWidth')
        assert.ok(width < 600, `${width} px`)
        await s.app.evaluate(() => document.querySelector('[data-char-id="second"]').click())
        await s.shown('C0029z')
        // The sidebar stays over the chat until its backdrop is pressed.
        await s.app.evaluate(() => __appRun.all('[role="button"].sidebar-dark-animation')[0]?.click())
        const composer = () => s.app.evaluate(() => {
            const element = document.querySelector('textarea.text-input-area'), { left, top, width, height } = element.getBoundingClientRect()
            return document.elementFromPoint(left + width / 2, top + height / 2) === element
        })
        await until(composer, 'the composer without the sidebar over it')
        const { request, steps } = await exchange(s, { character: 'second', chat: 'second-c', question: 'Question from a phone.', label: 'PHONEREPLY', plan: { parts: ['PHONEREPLY ', 'and ', 'end.'], delayMs: 60 } })
        await s.app.screenshot('phone')
        s.plans.push({ parts: ['PHONEREROLL ', 'and ', 'end.'], delayMs: 60 })
        await s.press(31, '.button-icon-reroll')
        await s.shown('PHONEREROLL')
        await s.idle()
        await s.stored('second', 'second-c', value => value.length === 32 && last(value).data.startsWith('PHONEREROLL'), 'the second variant')
        const from = s.main().length
        s.plans.push({ parts: ['PHONESTOP ', 'one ', 'two ', 'never.'], delayMs: 40, holdAfter: 3 })
        await s.submit('Stop this one.')
        const held = await s.request(from)
        await until(() => held.held, 'the held stream')
        await s.shown('PHONESTOP one two')
        await s.stop()
        await s.idle(15_000)
        s.provider.release()
        const { message } = await s.stored('second', 'second-c', value => value.length === 34, 'the partial reply')
        return { width, request, steps, stored: last(message).data }
    }],
]

const activity = 'io.github.rsyumi.risunest/.MainActivity'
/** Asks for a page as another app does. The system refuses to pass the right to read a file on for root. */
const view = (s, data) => s.app.shell(`su 2000 am start -W -a android.intent.action.VIEW ${data} --grant-read-uri-permission -n ${activity}`, 120_000)
/** Puts a card where other apps find it and returns its address. */
async function card(s, name) {
    const file = join(mkdtempSync(join(tmpdir(), 'app-run-')), `${name}.png`)
    writeFileSync(file, Buffer.from(pixel(40, 90, 160, { spec: 'chara_card_v2', spec_version: '2.0', data: { name, description: 'Synthetic.', personality: '', scenario: '',
        first_mes: `${name} says hello.`, mes_example: '', creator_notes: '', system_prompt: '', post_history_instructions: '', alternate_greetings: [], tags: [], creator: '', character_version: '', extensions: {} } }), 'base64'))
    await s.app.adb(['push', file, `/sdcard/Download/${name}.png`])
    await s.app.shell(`content call --uri content://media --method scan_file --arg /storage/emulated/0/Download/${name}.png`)
    const id = await until(async () => /_id=(\d+)/.exec(await s.app.shell(`content query --uri content://media/external/images/media --projection _id --where "_display_name='${name}.png'"`))?.[1], 'the file in the list of the system')
    return `-d content://media/external/images/media/${id} -t image/png`
}
const characters = s => s.app.evaluate(() => __appRun.all('[data-char-id]').map(element => element.dataset.charId))
const imported = [['Import completed', 'Close']]
/** The character of an opened card is the one that is added, with its greeting. */
async function openedCard(s, before, name) {
    const id = await until(async () => (await characters(s)).find(value => !before.includes(value)), 'the character of the card', 60_000)
    await delay(1_000)
    await s.ready(imported)
    await s.app.evaluate(value => document.querySelector(`[data-char-id="${value}"]`).click(), id)
    await s.shown(`${name} says hello.`)
    return id
}
const scanner = (s, command, args = {}) => s.app.evaluate((name, values) => Promise.race([
    window.__TAURI_INTERNALS__.invoke(`plugin:barcode-scanner|${name}`, values).then(value => ({ value }), error => ({ error })),
    new Promise(resolve => setTimeout(resolve, 5_000, 'waiting')),
]), command, args)

const starts = [
    ['9.12 the QR scanner answers', async s => {
        const permission = await scanner(s, 'check_permissions')
        assert.ok(permission.value?.camera, JSON.stringify(permission))
        await s.app.shell('pm grant io.github.rsyumi.risunest android.permission.CAMERA')
        const granted = await scanner(s, 'check_permissions')
        assert.deepEqual(granted, { value: { camera: 'granted' } })
        // The preview goes behind the page, so a scan needs the page's own view.
        const done = s.expect()
        const scan = await scanner(s, 'scan', { windowed: true, formats: ['QR_CODE'] })
        await s.app.screenshot('scan')
        assert.equal(scan, 'waiting', JSON.stringify(scan))
        const cancelled = await scanner(s, 'cancel')
        assert.ok(!cancelled.error && cancelled !== 'waiting', JSON.stringify(cancelled))
        await done()
        await s.at('second', 'second-c')
        return { permission, cancelled }
    }],
    ['9.13 a card is opened from another app while the app runs', async s => {
        const before = await characters(s), pid = s.app.child.pid, done = s.expect()
        await view(s, await card(s, 'Warmcard'))
        const id = await openedCard(s, before, 'Warmcard')
        await done()
        assert.equal(await s.app.pid(), pid)
        return { characters: before.length, added: Boolean(id) }
    }],
    ['9.14 a card is opened from another app and starts the app', async s => {
        const before = await characters(s), address = await card(s, 'Coldcard'), done = s.expect()
        await s.app.close()
        const from = Date.now()
        await view(s, address)
        await s.app.adopt()
        await s.ready(imported)
        const ms = Date.now() - from
        await openedCard(s, before, 'Coldcard')
        await done()
        return { ms }
    }],
    ['9.15 a link starts the app', async s => {
        await s.app.close()
        // The answer of a sign-in that this process did not ask for. The app says that it cannot use it.
        const refused = [['Error onedrive', 'OK']], done = s.expect()
        const link = 'risunestlocal://oauth/onedrive?error=access_denied&state=app-run'
        await view(s, `-d '${link}'`)
        await s.app.adopt()
        await s.ready(refused)
        await delay(2_000)
        await s.ready(refused)
        await done()
        const current = await s.app.invoke('plugin:deep-link|get_current')
        assert.deepEqual(current, [link])
        const result = await exchange(s, { character: 'second', chat: 'second-c', question: 'After the link.', label: 'AFTERLINK' })
        return { current, request: result.request }
    }],
]

const downloads = '/sdcard/Download'
/** Asks for the JSON file of a chat in the list of the open character. */
async function exportChat(s, name) {
    await s.app.evaluate(value => {
        const rows = __appRun.all('button[data-risu-chat-idx]').filter(element => __appRun.text(element).includes(value))
        if (rows.length !== 1) throw new Error(`${rows.length} rows of the chat`)
        rows[0].querySelector('[role="button"]').click()
    }, name)
    const options = await until(() => s.app.evaluate(() => {
        const buttons = __appRun.modals().flatMap(modal => __appRun.all('button', modal)).map(__appRun.text)
        return buttons.length > 3 && buttons
    }), 'the options of the chat')
    await s.choose(options[3])
    await until(() => s.app.evaluate(() => __appRun.modals().some(modal => __appRun.text(modal).includes('Export as JSON'))), 'the formats')
    await s.choose('Export as JSON')
    return options
}
/** Picks a type in the export dialog, which opens on another one, and presses its button. */
async function exportAs(s, type, format) {
    const press = label => s.app.evaluate((kind, value) => {
        const dialogs = __appRun.modals().filter(modal => __appRun.all('button', modal).some(button => __appRun.text(button) === kind))
        if (dialogs.length !== 1) throw new Error(`${dialogs.length} export dialogs with ${kind}`)
        __appRun.clickText(value, dialogs[0])
        return true
    }, type, label)
    await until(() => press(type), 'the export dialog')
    if (format) await until(() => s.app.evaluate(value => {
        const [select, ...more] = __appRun.modals().flatMap(modal => __appRun.all('select', modal))
        if (!select || more.length) throw new Error('not one list of formats')
        select.value = value
        select.dispatchEvent(new Event('change', { bubbles: true }))
        return select.value === value
    }, format), `the format ${format}`)
    await until(() => press('Export'), 'the button of the export dialog')
}
/** Shows the page of the open character with its export. It cannot be opened during a reply, but it stays open. */
async function openSharing(s) {
    await s.do('clickText', 'Character')
    await until(async () => { await s.do('click', '.risu-charconfig-tabs button:has(> svg.lucide-share-2)'); return true }, 'the tab for sharing')
}
/** Asks for the PNG card of the character whose page is open. */
async function exportCharacter(s) {
    // A press from a script would also reach a page that takes none from a person.
    await until(() => s.app.evaluate(() => { const tabs = document.querySelector('.risu-charconfig-tabs'); return tabs && !tabs.closest('[inert]') }), 'a page that takes input')
    await until(async () => { await s.do('clickText', 'Export Character'); return true }, 'the button for the export')
    await exportAs(s, 'Character Card V3', 'png')
}
/** Asks for the file of the only preset. */
async function exportPreset(s) {
    await openSettings(s)
    await until(async () => { await s.do('clickText', 'Change'); return true }, 'the button for the presets')
    await until(async () => { await s.do('click', 'button[title="Preset actions"]'); return true }, 'the preset')
    await until(() => s.app.evaluate(() => { __appRun.clickText('Export', document.querySelector('[role="dialog"] [role="listitem"]')); return true }), 'the export of the preset')
    await exportAs(s, 'Risupreset')
}

/**
 * Exports through the file dialog under the suggested name, waits until the app says `text` and returns the file.
 * `reply` is the provider request of a reply that is written meanwhile, `saved` runs once the name is confirmed.
 */
async function exported(s, ask, text, button, { reply, saved } = {}) {
    const files = async () => (await s.app.shell(`ls ${downloads}`)).split('\n').filter(Boolean)
    const look = async () => ({ at: Date.now(), revision: await s.app.invoke('pds_read_revision'), sent: reply?.sent })
    const there = await files(), mark = s.mark(), done = s.expect(), looks = [await look()]
    await ask()
    await s.app.saveFile()
    looks.push(await look())
    saved?.()
    await s.dialog(text, () => s.choose(button), 60_000)
    looks.push(await look())
    await done()
    const refused = s.app.ipc.slice(mark).filter(({ answer }) => answer === 'error').map(({ command, result }) => ({ command, result }))
    assert.deepEqual(refused, [], 'no command was refused')
    const [from, , to] = looks
    if (reply) {
        assert.ok(!reply.finished && !reply.closed, 'the reply is still written')
        assert.ok(to.sent > from.sent, `the reply went on: ${JSON.stringify(looks)}`)
    }
    const names = (await files()).filter(name => !there.includes(name))
    assert.equal(names.length, 1, `new files: ${JSON.stringify(names)}`)
    const local = join(mkdtempSync(join(tmpdir(), 'app-run-')), 'file')
    await s.app.adb(['pull', `${downloads}/${names[0]}`, local])
    await s.app.shell(`rm '${downloads}/${names[0]}'`)
    const file = readFileSync(local)
    return { file, evidence: { name: names[0].replace(/\d/g, '0'), bytes: file.length, ms: to.at - from.at, afterDialogMs: to.at - looks[1].at,
        revisions: looks.map(({ revision }) => revision), ...(reply ? { sent: looks.map(({ sent }) => sent) } : {}) } }
}

const texts = messages => messages.map(({ data }) => ({ data }))
/** The chat as it was, and with `question` the question and the part of `reply` that was there. */
function readChat(file, before, question, reply) {
    const { type, data: { message } } = JSON.parse(file)
    unchanged(texts(message.slice(0, before.length)), texts(before))
    const more = message.slice(before.length)
    if (!question) assert.equal(more.length, 0)
    else assert.ok(more.length <= 2 && more[0]?.data === question && (!more[1] || reply.startsWith(more[1].data.trimEnd())), `behind the chat: ${JSON.stringify(more).slice(0, 400)}`)
    return { type, messages: message.length, partOfReply: more[1]?.data.length ?? 0 }
}
/** The character in a PNG card and the size of its picture. */
function readCard(file) {
    assert.deepEqual([...file.subarray(0, 8)], [137, 80, 78, 71, 13, 10, 26, 10])
    const chunks = []
    for (let at = 8; at < file.length;) {
        const length = file.readUInt32BE(at), body = file.subarray(at + 4, at + 8 + length)
        assert.equal(file.readUInt32BE(at + 8 + length), crc32(body), `the checksum at ${at}`)
        chunks.push({ type: body.toString('latin1', 0, 4), data: body.subarray(4) })
        at += length + 12
    }
    assert.equal(chunks.at(-1).type, 'IEND')
    const of = type => chunks.filter(chunk => chunk.type === type).map(({ data }) => data)
    const [header] = of('IHDR'), pixels = inflateSync(Buffer.concat(of('IDAT')))
    const cards = of('tEXt').map(data => data.toString('latin1')).filter(value => value.startsWith('ccv3\0'))
    assert.equal(cards.length, 1)
    return { card: JSON.parse(Buffer.from(cards[0].slice(5), 'base64').toString('utf8')), width: header.readUInt32BE(0), height: header.readUInt32BE(4), pixels }
}
/** The preset in a `.risup` file. */
async function readPreset(file) {
    const [{ decompressSync }, { unpack }] = await Promise.all([import('fflate'), import('msgpackr')])
    const map = readFileSync(new URL('../../../src/ts/rpack/rpack_map.bin', import.meta.url)).subarray(256, 512)
    const { type, preset } = unpack(decompressSync(Uint8Array.from(file, byte => map[byte])))
    assert.equal(type, 'preset')
    const sealed = Buffer.from(preset), cipher = createDecipheriv('aes-256-gcm', createHash('sha256').update('risupreset').digest(), Buffer.alloc(12))
    cipher.setAuthTag(sealed.subarray(-16))
    return unpack(Buffer.concat([cipher.update(sealed.subarray(0, -16)), cipher.final()]))
}

/** The character, whose page is open, then its chat and the preset. */
async function exportAll(s, before, { question, whole, request: reply } = {}) {
    const character = await exported(s, () => exportCharacter(s), 'Export completed.', 'Close', { reply })
    const { card, width, height, pixels } = readCard(character.file)
    assert.deepEqual([card.spec, card.data.name, card.data.description, card.data.first_mes], ['chara_card_v3', 'Long Talk', 'Long Talk speaks plainly.', 'Greeting of Long Talk.'])
    assert.ok(width > 0 && pixels.length > width * height, `${width} x ${height}, ${pixels.length} bytes`)
    await s.do('clickText', 'Chat')
    const chat = await exported(s, () => exportChat(s, 'Two thousand'), 'exported', 'OK', { reply })
    const read = readChat(chat.file, before, question, whole)
    const { file, evidence } = await exported(s, () => exportPreset(s), 'exported', 'OK', { reply })
    await isPreset(file)
    await leavePresets(s)
    return { character: { ...character.evidence, width, height }, chat: { ...chat.evidence, ...read }, preset: evidence }
}
async function isPreset(file) {
    const preset = await readPreset(file)
    assert.deepEqual([preset.name, preset.mainPrompt, preset.maxContext, preset.proxyKey, preset.forceReplaceUrl], ['Synthetic preset', 'Synthetic main prompt.', 4000, '', ''])
}
async function leavePresets(s) {
    await s.do('click', '[role="dialog"] button[title="Cancel"]')
    await closeSettings(s)
}

/** Runs beside a reply that is written word by word, and then checks that all of the reply is stored. */
async function besideSlowReply(s, { character = 'long', chat = 'long-a', question, label }, run) {
    const before = (await s.conversation(character, chat)).message, from = s.main().length, mark = s.mark()
    const plan = { parts: words(label, 2_000), delayMs: 150 }, whole = plan.parts.join('').trim()
    s.plans.push(plan)
    await s.submit(question)
    const request = await s.request(from)
    let result
    try {
        await until(() => request.sent > 20, 'the first words')
        result = await run({ before, question, whole, request })
    } finally { plan.delayMs = 0 }
    await until(() => request.finished || request.closed, 'the end of the reply', 60_000)
    assert.ok(request.finished, 'the app read the reply to its end')
    const { message } = await s.stored(character, chat, value => value.length === before.length + 2 && last(value).data.trim() === whole, 'the whole reply')
    unchanged(message, before)
    assert.equal(message.at(-2).data, question)
    assert.equal(s.main().length, from + 1, 'one provider request')
    await s.shown(label)
    await s.idle()
    await s.ranOnRoute(mark)
    return { ...result, end: { parts: request.sent, stored: last(message).data.length } }
}

const exports = [
    ['9.19 a character, its chat and the preset are exported', async s => {
        await s.at('long', 'long-a')
        await openSharing(s)
        return exportAll(s, (await s.conversation('long', 'long-a')).message)
    }],
    ['9.20 the same while a reply is written in the chat', async s => {
        await s.at('long', 'long-a')
        await openSharing(s)
        return besideSlowReply(s, { question: 'Question beside the exports.', label: 'BESIDEEXPORT' }, reply => exportAll(s, reply.before, reply))
    }],
    ['9.21 a character with a picture is exported while a reply is written in its chat', async s => {
        const before = await characters(s), arrival = s.expect()
        await view(s, await card(s, 'Exportcard'))
        const id = await openedCard(s, before, 'Exportcard')
        await arrival()
        await s.app.shell(`rm ${downloads}/Exportcard.png`)
        const { items: [chat] } = await s.app.invoke('pds_query_conversations', { query: { characterId: id, order: 'configured', limit: 1 } })
        await openSharing(s)
        return besideSlowReply(s, { character: id, chat: chat.id, question: 'Question to the card.', label: 'BESIDECARD' }, async ({ request }) => {
            const { file, evidence } = await exported(s, () => exportCharacter(s), 'Export completed.', 'Close', { reply: request })
            const { card: { data }, width, height, pixels } = readCard(file)
            assert.deepEqual([data.name, data.first_mes, width, height, [...pixels]], ['Exportcard', 'Exportcard says hello.', 1, 1, [0, 40, 90, 160]])
            await s.do('clickText', 'Chat')
            return { character: evidence }
        })
    }],
]

/** The files that a chat, its character and the preset give, with what opens the screen before the question and leaves it. */
const kinds = {
    chat: { ask: s => exportChat(s, 'Thirty'), text: 'exported', button: 'OK' },
    character: { open: openSharing, ask: exportCharacter, text: 'Export completed.', button: 'Close', leave: s => s.do('clickText', 'Chat'),
        read: file => assert.equal(readCard(file).card.data.name, 'Second') },
    preset: { ask: exportPreset, text: 'exported', button: 'OK', leave: leavePresets, read: isPreset },
}
const pictures = Array.from({ length: 8 }, (_, index) => pixel(index * 20, 0, 200))
/** The reply comes when the name of the file is confirmed, and each of its pictures is stored in a step of its own. */
const besidePictures = Object.keys(kinds).map((kind, at) => [`9.24${'abc'[at]} the ${kind} is exported while a reply stores its pictures, 4 times`, async s => {
    const { open, ask, text, button, read, leave } = kinds[kind], rounds = []
    for (let round = 0; round < 4; round++) {
        await s.at('second', 'second-c')
        const before = (await s.conversation('second', 'second-c')).message, from = s.main().length, label = `PICTURES${kind.toUpperCase()}${round}`
        await open?.(s)
        s.plans.push({ parts: [`${label} `], images: pictures, holdAfter: 0 })
        await s.submit(`Question ${label.toLowerCase()}.`)
        const request = await s.request(from)
        await until(() => request.held, 'the held reply')
        const { file, evidence } = await exported(s, () => ask(s), text, button, { saved: () => s.provider.release() })
        if (read) await read(file)
        else {
            // The file has the chat as it was at one moment of the send.
            const { data: { message } } = JSON.parse(file)
            unchanged(texts(message.slice(0, before.length)), texts(before))
            assert.ok(message.length > before.length && message.length <= before.length + 2, `${message.length} messages`)
        }
        await leave?.(s)
        const { message } = await s.stored('second', 'second-c', value => value.length === before.length + 2 && last(value).data.startsWith(label), 'the stored reply')
        unchanged(message, before)
        assert.equal(last(message).data.match(/\{\{inlayeddata::[^}]+\}\}/g)?.length, pictures.length)
        await s.idle()
        rounds.push(evidence)
    }
    return { rounds }
}])

/** The index of the greeting. */
const greeting = -1
/** Goes to a far message again and again and names each round that does not end with it at the upper edge of the chat. */
async function jumps(s, rounds, target, press) {
    const wrong = [], times = []
    const near = row => row?.visible && Math.abs(row.top) < 10
    await s.at('marked', 'marked-long')
    for (let round = 0; round < rounds; round++) {
        await jump(s, 'last')
        await until(() => atEnd(s), 'the end of the chat')
        await atRest(s)
        const index = target(round), there = async () => (await places(s)).find(row => row.index === index)
        const from = Date.now()
        await press(index)
        const arrived = await until(async () => { const row = await there(); return near(row) && row }, 'the message at the upper edge', 20_000).catch(() => null)
        const ms = Date.now() - from
        await atRest(s)
        await delay(1_500)
        const rest = await there(), rows = (await places(s)).filter(({ visible }) => visible).map(({ index }) => index).sort((a, b) => a - b)
        const shown = (await s.rows()).filter(row => rows.includes(row.index) && row.index >= 0)
        const own = shown.every(row => row.text.includes(token('U', row.index)))
        const gapless = rows.every((value, at) => !at || value === rows[at - 1] + 1)
        if (!arrived || !near(rest) || !own || !gapless) wrong.push({ round, index, arrived, rest, rows, own })
        times.push(ms)
    }
    assert.equal(wrong.length, 0, `${wrong.length} of ${rounds} jumps went wrong: ${JSON.stringify(wrong).slice(0, 900)}`)
    times.sort((a, b) => a - b)
    return { rounds, ms: { least: times[0], middle: times[times.length >> 1], most: times.at(-1) } }
}
/** Presses "Go to Chat" beside a bookmark in the list of the chat. */
async function goToBookmark(s, index) {
    await s.openSidebar()
    // On a phone the sidebar opens on the characters, and the button beside its menu shows the chats of the open one.
    await until(() => s.app.evaluate(() => {
        const [open] = __appRun.all('button:has(> svg.lucide-bookmark-check)')
        if (!open) __appRun.all('.menu-toggle + button')[0]?.click()
        open?.click()
        return Boolean(open)
    }), 'the button for the bookmarks')
    await until(() => s.app.evaluate(value => {
        const found = __appRun.all('[role="button"]').filter(element => new RegExp(`^#${value}\\s*Mark ${value}$`).test(__appRun.text(element)))
        if (found.length !== 1) throw new Error(`${found.length} rows of the bookmark`)
        found[0].querySelector('button[title="Go to Chat"]').click()
        return true
    }, index), 'the bookmark in the list')
    await s.closeSidebar()
}
const far = (id, where, rounds = 20) => [
    [`${id}a the button for the first message, ${rounds} times from the end of a long chat${where}`, s => jumps(s, rounds, () => greeting, () => jump(s, 'first'))],
    [`${id}b a bookmark, ${rounds} times from the end of a long chat${where}`, s => jumps(s, rounds, round => marks[round % marks.length], index => goToBookmark(s, index))],
]

/** What needs a program of a desktop or its dialogs. */
const desktopOnly = /^(?:3\.7|7\.6|7\.7|8\.)/
export const androidGroups = groups => [
    ...groups.map(group => ({ ...group, checks: group.checks.filter(([id]) => !desktopOnly.test(id)) })).filter(({ checks }) => checks.length),
    { id: 'android', short: true, checks: android },
    { id: 'tls', short: true, options: () => ({ preset: { forceReplaceUrl: `https://localhost:${securePort}/v1/chat/completions` } }), checks: encrypted },
    { id: 'inline', short: true, options: origin => ({ root: { useStreaming: false, translator: 'ko' }, preset: { customAPIFormat: 5, forceReplaceUrl: `${origin}/v1beta/`,
        // Image input. Without it the page loads a model from the network that describes the picture of the history.
        // And streaming, whose option the look at the save changes.
        enableCustomFlags: true, customFlags: [0, 8] } }), checks: inline },
    { id: 'starts', short: true, checks: starts },
    { id: 'closing', short: true, checks: closing },
    { id: 'phone', short: true, display: 'phone', checks: phone },
    { id: 'exports', checks: exports },
    { id: 'pictureexports', options: origin => {
        const { root, preset } = groups.find(({ id }) => id === 'images').options(origin)
        // Image input, for the reason given above.
        return { root, preset: { ...preset, enableCustomFlags: true, customFlags: [0] } }
    }, checks: besidePictures },
    { id: 'jumps', options: () => ({ more: [marked()] }), checks: far('9.22', '') },
    { id: 'phonejumps', display: 'phone', session: PhoneSession, options: () => ({ more: [marked()] }), checks: far('9.23', ' on a phone') },
]
