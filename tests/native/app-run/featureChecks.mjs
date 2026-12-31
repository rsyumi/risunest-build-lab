import assert from 'node:assert/strict'
import { setTimeout as delay } from 'node:timers/promises'
import { until } from './app.mjs'
import { atEnd, atRest, closeSettings, exchange, hooked, hypa, jump, last, openBeside, openSettings, places, rootField, setStreaming, total, unchanged, wheel, words } from './checks.mjs'
import { failing, failingModule, framed, hookPlugin, kept, logPlugin, looks, loudChats, pictured, pictures, recalling, rulePictures, searching, sounds, tall, token, toolModule, uneven } from './fixture.mjs'

/** The switches in a group of the settings by their names, once the group is on the screen. */
const switches = (s, group) => until(() => s.app.evaluate(selector => {
    const found = __appRun.all(`${selector} label`).filter(element => element.querySelector('input[type="checkbox"]'))
    return found.length > 0 && Object.fromEntries(found.map(element => [__appRun.text(element), element.querySelector('input').checked]))
}, group), `the switches of ${group}`)
const press = (s, group, name) => s.app.evaluate((selector, wanted) => {
    const found = __appRun.all(`${selector} label`).filter(element => element.querySelector('input[type="checkbox"]') && __appRun.text(element) === wanted)
    if (found.length !== 1) throw new Error(`${found.length} switches ${wanted}`)
    found[0].click()
}, group, name)

const toolSwitches = '#risunest-mcp'
const toolFields = { 'Chat replies': 'risunestMcpChat', 'Long-term memory summaries': 'risunestMcpMemory', Translation: 'risunestMcpTranslation' }
/** Sets the switches for the tools of the modules to these values and returns what the page showed before. */
async function setTools(s, wanted) {
    await openSettings(s, 'RisuNest')
    const shown = await switches(s, toolSwitches)
    for (const [name, value] of Object.entries(wanted)) {
        if (shown[name] !== value) await press(s, toolSwitches, name)
        await until(async () => (await rootField(s, toolFields[name]) ?? shown[name]) === value, `the saved switch ${name}`)
    }
    await closeSettings(s)
    return shown
}
const toolsOf = ({ body }) => (body.tools ?? []).map(({ function: { name } }) => name).join()
/** The tools that went with each kind of request since `from`. */
function offered(s, from) {
    const found = {}
    for (const request of s.provider.requests.slice(from)) if (['main', 'summary', 'translate'].includes(request.kind)) (found[request.kind] ??= new Set()).add(toolsOf(request) || 'none')
    return Object.fromEntries(Object.entries(found).map(([kind, names]) => [kind, [...names].join(' and ')]))
}
/** A reply in a chat that is summarized for it, and the translation of one message. */
async function repliesAndTranslates(s, character, label, message) {
    const from = s.provider.requests.length
    await exchange(s, { character, chat: { memory: 'memory-g', recalling: 'recalling-chat' }[character], question: 'What do you remember?', label })
    await s.at('long', 'long-a')
    // A chat that has just been opened draws its rows once more.
    await delay(500)
    await s.press(message, '.button-icon-translate')
    await s.shown(`[ko:A${message}]`)
    return offered(s, from)
}

const tools = [
    ['16.1 a reply gets the tools of a module, a summary and a translation do not', async s => {
        const requests = await repliesAndTranslates(s, 'memory', 'TOOLMEMORY', 1999)
        assert.deepEqual(requests, { summary: 'none', main: 'depth', translate: 'none' })
        return { requests }
    }],
    ['16.2 the switches of the settings turn the tools on and off', async s => {
        const shown = await setTools(s, { 'Chat replies': false, 'Long-term memory summaries': true, Translation: true })
        assert.deepEqual(shown, { 'Chat replies': true, 'Lua scripts and triggers': true, 'Long-term memory summaries': false, Translation: false, 'Auto Suggest': false,
            'Emotion images and image prompts': false })
        const requests = await repliesAndTranslates(s, 'recalling', 'SWITCHEDMEMORY', 1997)
        assert.deepEqual(requests, { summary: 'depth', main: 'none', translate: 'depth' })
        return { requests }
    }],
    ['16.3 the switches stay as they are after a restart', async s => {
        await delay(1_000)
        await s.app.restart()
        await s.ready()
        const from = s.provider.requests.length
        await exchange(s, { character: 'second', chat: 'second-c', question: 'And without tools?', label: 'RESTARTEDREPLY' })
        await s.at('long', 'long-a')
        await delay(500)
        await s.press(1995, '.button-icon-translate')
        await s.shown('[ko:A1995]')
        const requests = offered(s, from)
        assert.deepEqual(requests, { summary: 'depth', main: 'none', translate: 'depth' })
        const { 'Chat replies': chat, 'Long-term memory summaries': summaries, Translation: translation } = await setTools(s, {})
        assert.deepEqual([chat, summaries, translation], [false, true, true])
        return { requests }
    }],
    ['16.4 Stop beside a tool server that never answers leaves the chat usable', async s => {
        await setTools(s, { 'Chat replies': true })
        await s.at('second', 'second-c')
        const { message: before } = await s.conversation('second', 'second-c')
        const calls = () => s.provider.requests.filter(({ kind, body, held }) => kind === 'mcp' && body?.method === 'tools/call' && held).length
        const from = calls()
        s.provider.holdTools = true
        try {
            s.plans.push({ tool: { name: 'depth', arguments: { harbour: 'north' } } })
            await s.submit('How deep is it there?')
            await until(() => calls() > from, 'the call of the tool')
            await delay(1_000)
            const done = s.expect()
            const at = Date.now()
            await s.stop()
            await s.idle(20_000)
            const idleMs = Date.now() - at
            await done()
            assert.ok(idleMs < 10_000, `the chat was busy for ${idleMs} ms after Stop`)
            unchanged((await s.conversation('second', 'second-c')).message, before)
            s.provider.holdTools = false
            const result = await exchange(s, { character: 'second', chat: 'second-c', question: 'And now?', label: 'AFTERSTOP' })
            return { idleMs, shownMs: result.shownMs }
        } finally { s.provider.holdTools = false }
    }],
]

const synthetic = 'sk-synthetic-app-run'
const keyShown = s => s.app.evaluate(key => document.documentElement.textContent.includes(key)
    || [...document.querySelectorAll('input, textarea')].some(({ value }) => value.includes(key)), synthetic)
/** The requests that the log on the screen lists. */
const listed = s => s.app.evaluate(() => __appRun.all('.network-log .request-row').map(row => {
    const [method, url, status] = [...row.querySelectorAll('.row-main > span')].map(__appRun.text)
    return { method, path: new URL(url).pathname, status }
}))
/** Opens the requests of the last message from its information, reads the last or the numbered one and closes them again. */
async function replyRequest(s, question, wanted) {
    const index = (await s.conversation('second', 'second-c')).message.length - 1
    const done = s.expect()
    await s.press(index, 'button:has(> svg.lucide-bot)')
    await s.dialog('Input Tokens')
    await s.choose('Open request log')
    const shown = await until(() => s.app.evaluate((question, wanted) => {
        const [dialog] = __appRun.all('.risunest-dialog'), select = dialog?.querySelector('select[aria-label="Request"]')
        if (!dialog?.querySelector('article')) return
        if (wanted !== null && select.value !== String(wanted)) {
            select.value = String(wanted)
            select.dispatchEvent(new Event('change', { bubbles: true }))
            return
        }
        const details = dialog.querySelector('details')
        details.open = true
        const [url, response] = [...details.querySelectorAll('code')].map(element => element.textContent)
        return response !== undefined && { count: select?.options.length ?? 1, path: new URL(url).pathname, response,
            asked: [...dialog.querySelectorAll('article')].some(article => article.textContent.includes(question)) }
    }, question, wanted ?? null), 'the request of the reply')
    assert.equal(await keyShown(s), false, 'the key is on the screen')
    await s.do('click', '.risunest-dialog button[aria-label="Close"]')
    await s.noDialog()
    await done()
    return shown
}
/** Opens the whole log, reads it and closes it again. */
async function wholeLog(s, open, read) {
    await open()
    await s.dialog('Show Request Logs')
    const result = await read()
    assert.equal(await keyShown(s), false, 'the key is on the screen')
    await s.do('click', '.risunest-dialog button[aria-label="Close"]')
    await s.noDialog()
    return result
}
const pressLogKeys = s => s.app.evaluate(() => {
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'l', code: 'KeyL', ctrlKey: true, bubbles: true, cancelable: true }))
})

const excluded = '항구는 조용합니다. EXCLUDEDREPLY end.'
/** Sends a question in a chat whose replies come in one piece. `during` gets the first request. */
async function ask(s, question, plans, during) {
    await s.at('second', 'second-c')
    if (await rootField(s, 'useStreaming')) await setStreaming(s, false)
    const { message: before } = await s.conversation('second', 'second-c')
    const from = s.main().length, mark = s.mark()
    s.plans.push(...plans)
    await s.submit(question)
    const first = await s.request(from)
    await during?.(first)
    await s.idle()
    await s.ranOnRoute(mark)
    const sent = s.main().slice(from)
    assert.deepEqual(sent.map(request => [request.streamed, hooked(request)]), sent.map(() => [false, ['HOOKED-model']]), 'what the plugin adds is there once')
    for (const { body } of sent) assert.deepEqual(body, first.body, 'every attempt sends the same')
    return { before, count: sent.length }
}

const requests = [
    ['17.1 the request of a reply is there while nothing is recorded', async s => {
        await exchange(s, { character: 'second', chat: 'second-c', question: 'Is this recorded?', label: 'UNRECORDED' })
        const { response, ...shown } = await replyRequest(s, 'Is this recorded?')
        assert.deepEqual(shown, { count: 1, path: '/v1/chat/completions', asked: true })
        assert.ok(response.includes('UNRECORDED'), response.slice(0, 200))
        const done = s.expect()
        await wholeLog(s, () => pressLogKeys(s), async () => {
            await until(() => s.app.evaluate(() => {
                const recording = document.querySelector('.network-log input[type="checkbox"]')
                if (recording && !recording.checked && !recording.disabled) recording.click()
                return !!document.querySelector('.network-log .bg-green-500')
            }), 'the recording')
            assert.deepEqual(await listed(s), [])
        })
        await done()
        return shown
    }],
    ['17.2 a reply shows its own requests, also the one that failed', async s => {
        await s.at('second', 'second-c')
        const { message: before } = await s.conversation('second', 'second-c')
        s.plans.push({ status: 500, message: 'Synthetic outage.' }, { parts: words('RETRIEDREPLY', 6) })
        await s.submit('Do you hear me?')
        await s.shown('RETRIEDREPLY')
        await s.idle()
        await s.stored('second', 'second-c', value => value.length === before.length + 2 && last(value).data.endsWith('end.'), 'the reply after the retry')
        for (const [wanted, text] of [[undefined, 'RETRIEDREPLY'], [0, 'Synthetic outage.']]) {
            const { response, ...shown } = await replyRequest(s, 'Do you hear me?', wanted)
            assert.deepEqual(shown, { count: 2, path: '/v1/chat/completions', asked: true })
            assert.ok(response.includes(text), response.slice(0, 200))
        }
        await exchange(s, { character: 'second', chat: 'second-c', question: 'Only once?', label: 'SINGLEREQUEST' })
        assert.equal((await replyRequest(s, 'Only once?')).count, 1)
        return {}
    }],
    ['17.3 the shortcut and the button of the settings show the whole log', async s => {
        const done = s.expect()
        const whole = open => wholeLog(s, open, async () => {
            const rows = await until(async () => (await listed(s)).length >= 3 && listed(s), 'the requests of both replies')
            assert.deepEqual(rows.filter(({ path }) => path === '/v1/chat/completions').map(({ status }) => status).toSorted(), ['200', '200', '500'])
            await s.app.evaluate(() => __appRun.all('.network-log .request-row').at(-1).click())
            const headers = await until(() => s.app.evaluate(() => {
                const shown = __appRun.all('.network-log .header-row').map(row => [__appRun.text(row.querySelector('dt')).toLowerCase(), __appRun.text(row.querySelector('dd'))])
                return shown.length > 0 && Object.fromEntries(shown)
            }), 'the headers of a request')
            assert.ok(headers.authorization, `the masked key is there: ${JSON.stringify(headers)}`)
            return { rows: rows.length, authorization: headers.authorization }
        })
        const shown = [await whole(() => pressLogKeys(s))]
        await openSettings(s, 'Advanced Settings')
        shown.push(await whole(() => until(() => s.app.evaluate(() => {
            const [button, ...more] = __appRun.all('button').filter(element => __appRun.text(element) === 'Show Request Logs')
            if (more.length) throw new Error('more than one button')
            button?.click()
            return !!button
        }), 'the button of the log')))
        await closeSettings(s)
        await done()
        return { shown }
    }],
    ['17.4 a plugin reads the log after the question', async s => {
        await s.at('second', 'second-c')
        const done = s.expect()
        await s.menu('Count the requests')
        await s.dialog('is requesting to fetch logs', () => s.choose('YES'))
        const shown = await s.dialog('REQUESTS ', () => s.choose('OK'))
        await s.noDialog()
        await done()
        assert.match(shown, /^REQUESTS 3: 200 \/v1\/chat\/completions asked, 200 \/v1\/chat\/completions asked answered, 500 \/v1\/chat\/completions asked without the key/)
        return { shown }
    }],
    ['17.5 a reply with excluded characters at every attempt ends in an error', async s => {
        const done = s.expect()
        const { before, count } = await ask(s, 'Is the harbour quiet?', [{ parts: [excluded] }, { parts: [excluded] }])
        assert.equal(count, 2, 'one attempt and one retry')
        const shown = await s.dialog('The response contains characters selected in "Auto Regenerate On Characterset": Hangul', () => s.choose('OK'))
        await s.noDialog()
        await done()
        const { message } = await s.stored('second', 'second-c', value => value.length === before.length + 1, 'the question alone')
        assert.equal(last(message).data, 'Is the harbour quiet?')
        assert.equal(await s.do('count', 'EXCLUDEDREPLY'), 0)
        await exchange(s, { character: 'second', chat: 'second-c', question: 'And in English?', label: 'AFTEREXCLUDED' })
        return { shown, count }
    }],
    ['17.6 an accepted reply after one with excluded characters is the reply', async s => {
        const { before, count } = await ask(s, 'Is the harbour deep?', [{ parts: [excluded] }, { parts: words('ACCEPTEDREPLY', 6) }])
        assert.equal(count, 2)
        await s.shown('ACCEPTEDREPLY')
        const { message } = await s.stored('second', 'second-c', value => value.length === before.length + 2 && last(value).data.endsWith('end.'), 'the accepted reply')
        assert.deepEqual([total(message, 'ACCEPTEDREPLY'), total(message, 'EXCLUDEDREPLY'), await s.do('count', 'EXCLUDEDREPLY')], [1, 0, 0])
        return { count, stored: last(message).data }
    }],
    ['17.7 allowing the characters during a request accepts its reply', async s => {
        const { before, count } = await ask(s, 'Is the harbour far?', [{ parts: [excluded], holdAfter: 0 }], async request => {
            await until(() => request.held, 'the held reply')
            await openSettings(s, 'Advanced Settings')
            await until(() => s.app.evaluate(() => {
                const [button] = __appRun.all('button').filter(element => __appRun.text(element) === 'Auto Regenerate On Characterset')
                button?.click()
                return !!button
            }), 'the character sets')
            await s.do('clickText', 'Hangul (가나다)')
            await until(async () => (await rootField(s, 'banCharacterset')).length === 0, 'the saved list')
            s.provider.release()
            await closeSettings(s)
        })
        assert.equal(count, 1)
        await s.shown('EXCLUDEDREPLY')
        const { message } = await s.stored('second', 'second-c', value => value.length === before.length + 2, 'the reply')
        assert.equal(last(message).data, excluded)
        return { count, stored: last(message).data }
    }],
]

/** How often a dialog or a short notice with this text came since the page started. */
const noticed = (s, text) => s.app.evaluate(value => __appRun.dialogs.filter(dialog => dialog.text.includes(value)).length, text)

const notices = [
    ['18.1 the errors of two scripts come in one window with their names', async s => {
        const done = s.expect()
        await s.at('failing', 'failing-chat')
        const from = s.main().length
        s.plans.push({ parts: words('FAILEDSCRIPTS', 6) })
        await s.submit('Do the scripts run?')
        await s.request(from)
        await s.dialog('Failing card')
        await s.idle()
        await delay(1_000)
        const [shown, ...more] = await s.app.evaluate(() => __appRun.modals().filter(modal => !modal.parentElement.closest('.z-modal, [role="dialog"], [role="alertdialog"]')).map(__appRun.text))
        assert.equal(more.length, 0, `one window: ${JSON.stringify(more)}`)
        for (const line of [/Failing card: .*no tide table/, /Failing module: .*no harbour bell/]) assert.match(shown, line)
        await s.choose('OK')
        await s.noDialog()
        await delay(1_000)
        await s.noDialog()
        await done()
        const { message } = await s.stored('failing', 'failing-chat', value => value.length === 8 && last(value).data.endsWith('end.'), 'the reply beside the errors')
        return { shown, stored: last(message).data }
    }],
    ['18.2 a card says what did not run because the chat was left', async s => {
        const card = '[data-left-follow-ups]', wanted = 'You left the chat while the reply was coming in, so the following did not run: Auto Continue'
        await s.at('long', 'long-a')
        const { message: before } = await s.conversation('long', 'long-a')
        const from = s.main().length
        s.plans.push({ parts: ['LEFTUNFINISHED ', 'and ', 'then ', 'more ', 'came'], delayMs: 40, holdAfter: 3 })
        await s.submit('Tell me more.')
        const request = await s.request(from)
        await until(() => request.held, 'the held stream')
        await s.shown('LEFTUNFINISHED')
        await openBeside(s, await s.conversation('long', 'long-b'))
        s.provider.release()
        await until(() => s.app.evaluate(selector => __appRun.all(selector).length === 1, card), 'the card')
        const at = Date.now()
        const shown = await s.app.evaluate(selector => __appRun.text(__appRun.all(selector)[0]), card)
        assert.ok(shown.endsWith(wanted), shown)
        await until(() => s.app.evaluate(selector => __appRun.all(selector).length === 0, card), 'the end of the card')
        const ms = Date.now() - at
        assert.ok(ms > 5_000 && ms < 20_000, `the card stayed for ${ms} ms`)
        const { message } = await s.stored('long', 'long-a', value => value.length === before.length + 2 && last(value).data.trim().endsWith('more came'), 'the reply')
        assert.equal(total(message, 'LEFTUNFINISHED'), 1)
        assert.equal(s.main().length, from + 1, 'nothing was continued')
        return { shown, ms }
    }],
    ['18.3 a rule without an end is told once and does not hold up the next send', async s => {
        const text = `${'a'.repeat(40)}!`, notice = 'A regex script took too long and was skipped.'
        const send = async question => {
            await s.at('searching', 'searching-chat')
            const { message } = await s.conversation('searching', 'searching-chat')
            const from = s.main().length, told = await noticed(s, notice)
            s.plans.push({ parts: [text] })
            const at = Date.now()
            await s.submit(question)
            await s.request(from)
            await s.stored('searching', 'searching-chat', value => value.length === message.length + 2 && last(value).data === text, 'the reply as it came')
            await s.idle()
            const ms = Date.now() - at
            await delay(1_000)
            return { ms, told: await noticed(s, notice) - told }
        }
        const done = s.expect()
        const first = await send('Is there a row?')
        assert.ok(first.told === 1 && first.ms > 8_000, `the first send waits and tells: ${JSON.stringify(first)}`)
        const second = await send('And the same again?')
        assert.ok(second.told === 0 && second.ms < 5_000, `the second does neither: ${JSON.stringify(second)}`)
        await done()
        return { first, second }
    }],
]

const appearance = s => s.app.evaluate(() => ({ background: getComputedStyle(document.documentElement).getPropertyValue('--risu-theme-bgcolor').trim().toLowerCase(),
    size: getComputedStyle(document.querySelector('.chattext') ?? document.body).fontSize }))
/** Chooses an appearance preset from its list. */
async function choose(s, { id, name }) {
    const done = s.expect()
    await openSettings(s, 'Display & Audio')
    await until(() => s.app.evaluate(() => {
        const [panel] = __appRun.all('.risunest-panel').filter(element => __appRun.text(element).startsWith('Appearance presets'))
        if (panel) __appRun.clickText('Change', panel)
        return !!panel
    }), 'the list of the presets')
    await until(() => s.app.evaluate(value => {
        const button = __appRun.modals().flatMap(modal => __appRun.all('button', modal)).find(element => __appRun.text(element).endsWith(value))
        button?.click()
        return !!button
    }, name), `the preset ${name}`)
    await until(async () => (await rootField(s, 'appearancePresetId')) === id, 'the saved choice')
    if (await s.app.evaluate(() => __appRun.modals().length > 0)) await s.do('click', '[role="dialog"] button[title="Cancel"]')
    await s.noDialog()
    await closeSettings(s)
    await done()
}
/** The picture that the list of the characters shows for one of them, once it is drawn. */
const avatar = (s, id) => until(() => s.app.evaluate(value => {
    const image = document.querySelector(`[data-char-id="${value}"] img.sidebar-avatar`)
    return image?.complete && image.naturalWidth === 1 && image.currentSrc.slice(0, 40)
}, id), `the picture of ${id}`)

const appearances = [
    ['20.1 the first start shows the pictures of the characters', async s => {
        await s.openSidebar()
        const source = await avatar(s, 'kept')
        assert.equal(await s.app.evaluate(() => __appRun.all('[data-char-id]').length), s.library.characters.length)
        return { source }
    }],
    ['20.2 another appearance preset is used at once', async s => {
        await s.at('second', 'second-c')
        const before = await appearance(s)
        await choose(s, looks[1])
        const { background, size } = await appearance(s)
        assert.equal(background, looks[1].colorScheme.bgcolor)
        assert.ok(parseFloat(size) > parseFloat(before.size), `the text is larger: ${before.size}, ${size}`)
        return { before, background, size }
    }],
    ['20.3 the preset and the pictures are there after a restart', async s => {
        const before = await appearance(s)
        await delay(1_000)
        await s.app.restart()
        await s.ready()
        await s.openSidebar()
        const source = await avatar(s, 'kept')
        await s.at('second', 'second-c')
        assert.deepEqual(await appearance(s), before)
        assert.equal(await rootField(s, 'appearancePresetId'), looks[1].id)
        await choose(s, looks[0])
        assert.notEqual((await appearance(s)).background, before.background)
        await choose(s, looks[1])
        assert.deepEqual(await appearance(s), before)
        return { source, ...before }
    }],
    ['20.4 a chat HTML of its own around a reply whose effects wait for its end', async s => {
        await s.at('second', 'second-c')
        await choose(s, framed)
        const { message: before } = await s.conversation('second', 'second-c')
        /** Waits until a message on the screen has the text and all of them stand in a frame. None shows the HTML unread meanwhile. */
        const framedAll = async text => {
            let unread, shown
            await until(async () => {
                shown = await s.app.evaluate(() => __appRun.all('.chattext').map(element => __appRun.text(element.closest('.app-run-frame') ?? element)))
                unread = shown.filter(line => line.includes('{{'))
                if (unread.length) return true
                const bare = shown.filter(line => !line.startsWith('Line of Second: '))
                if (bare.length) throw new Error(`${bare.length} of ${shown.length} messages without a frame: ${bare[0].slice(0, 80)}`)
                return shown.some(line => line.includes(text))
            }, `the messages in their frames with ${text}`)
            assert.deepEqual(unread, [])
            return shown.length
        }
        const stored = await framedAll(token('C', 29))
        const from = s.main().length, mark = s.mark(), parts = words('FRAMEDREPLY', 8), whole = parts.join('').trim()
        s.plans.push({ parts, holdAfter: 5 })
        await s.submit('Framed one.')
        const request = await s.request(from)
        await until(() => request.held, 'the held stream')
        const written = await framedAll('Line of Second: FRAMEDREPLY')
        assert.ok(request.held && !request.closed, 'the reply is still written')
        s.provider.release()
        await s.idle()
        await s.stored('second', 'second-c', value => value.length === before.length + 2 && last(value).data.trim() === whole, 'the whole reply')
        await framedAll(`Line of Second: ${whole}`)
        await jump(s, 'first')
        const first = await framedAll('Line of Second: Greeting of Second.')
        await jump(s, 'last')
        await framedAll(whole)
        const { counts } = await s.ranOnRoute(mark)
        await choose(s, looks[1])
        return { stored, written, first, counts }
    }],
]

/** What a message that starts so shows of its picture and of the formatting around it. */
const drawn = (s, start) => s.app.evaluate(value => {
    const row = __appRun.all('.chattext').find(element => __appRun.text(element).startsWith(value))
    return row && { pictures: __appRun.all('img', row).filter(image => image.complete && image.naturalWidth === 1).length, strong: [...row.querySelectorAll('strong')].map(__appRun.text),
        em: [...row.querySelectorAll('em')].map(__appRun.text), text: __appRun.text(row) }
}, start)

const rules = [
    ['21.1 rules with pictures of 1 to 4 MB show them inside formatted text', async s => {
        const from = Date.now()
        await s.at('pictured', 'pictured-chat')
        const found = {}
        for (const [name, start, text] of [...Object.keys(rulePictures).map(name => [name, `The ${name} at dawn`, `The ${name} at dawn: and then the rest of the ${name}.`]),
            ['pier', 'Greeting of Pictured', 'Greeting of Pictured, the pier at dawn: and then the rest.']]) {
            const shown = await until(async () => {
                const value = await drawn(s, start)
                // The greeting is far above the view of a phone.
                if (!value && start.startsWith('Greeting')) await wheel(s, -600)
                return value?.pictures === 1 && value
            }, `the picture of ${start}`)
            assert.deepEqual({ strong: shown.strong, em: shown.em, text: shown.text }, { strong: [name], em: ['then'], text })
            found[start] = Date.now() - from
        }
        if (!await atEnd(s)) await toEnd(s)
        return { ms: found }
    }],
    ['21.2 a reply beside the pictures', async s => {
        const result = await exchange(s, { character: 'pictured', chat: 'pictured-chat', question: 'And at dusk?', label: 'DUSKREPLY' })
        for (const name of Object.keys(rulePictures)) assert.equal((await until(() => drawn(s, `The ${name} at dawn`), 'the message')).pictures, 1)
        return result
    }],
]

/** The hashes of the files in a request. */
const filesOf = value => value && typeof value === 'object' ? value.sha256 ? [value.sha256] : Object.values(value).flatMap(filesOf) : []
/** A reply to a chat with `count` files, whose request has to hold every one of them unchanged. */
async function sendsFiles(s, id, count, label) {
    await s.at(id, `${id}-chat`)
    const { message: before } = await s.conversation(id, `${id}-chat`)
    const from = s.main().length, at = Date.now()
    s.plans.push({ parts: words(label, 6) })
    await s.submit('What do you hear?')
    const request = await until(() => s.main()[from], 'the request with the files', 180_000)
    const requestMs = Date.now() - at
    await s.shown(label)
    await s.idle()
    await s.stored(id, `${id}-chat`, value => value.length === before.length + 2 && last(value).data.endsWith('end.'), 'the reply')
    assert.deepEqual(filesOf(request.body), sounds.slice(0, count).map(({ hash }) => hash), 'the files as they are in the store')
    return { request, evidence: { requestMs, megabytes: Math.round(request.size / 1e6) } }
}

/** A send whose files are too large. Nothing goes out, and the text names the size that is possible. */
async function refuses(s, id, megabytes) {
    await s.at(id, `${id}-chat`)
    const from = s.main().length
    const done = s.expect()
    await s.submit('And with one more?')
    const shown = await s.dialog(`keep the attached files to ${megabytes} MB in total`, () => s.choose('OK'), 120_000)
    await s.noDialog()
    await s.idle()
    await done()
    assert.equal(s.main().length, from, 'nothing was sent')
    return shown
}

const files = [
    ['22.1 six files of 14 MB go out whole', async s => (await sendsFiles(s, 'whole', 6, 'WHOLEFILES')).evidence],
    ['22.2 the same with a request trigger that edits the request', async s => {
        const { request, evidence } = await sendsFiles(s, 'edited-request', 6, 'EDITEDREQUEST')
        assert.equal(request.body.messages[0].content, 'EDITED by the trigger.')
        return evidence
    }],
    ['22.3 seven files are refused with the size that is possible', async s => {
        const shown = await refuses(s, 'refused', 90)
        await exchange(s, { character: 'second', chat: 'second-c', question: 'Is there still room?', label: 'STILLROOM' })
        return { shown }
    }],
    ['22.4 one file goes out whole beside a script that edits the request', async s => {
        const { request, evidence } = await sendsFiles(s, 'scripted-request', 1, 'SCRIPTEDREQUEST')
        assert.equal(request.body.messages[0].content, 'EDITED by the script.')
        return evidence
    }],
    ['22.5 beside that script four files are refused with a smaller size', async s => ({ shown: await refuses(s, 'scripted-refused', 45) })],
]

/** How often a chat is opened again at its end. */
const returns = Number(process.env.APP_RUN_RETURNS ?? 6)
/** How many replies come in one piece. */
const pieces = Number(process.env.APP_RUN_PIECES ?? 4)
/** Looks at another chat and comes back to the message `index`, which has to be where it was, also once every row has its height. */
async function comesBack(s, index) {
    await atRest(s)
    const place = async () => (await places(s)).find(row => row.index === index)
    const left = await place()
    assert.ok(left?.visible, `message ${index} is in view`)
    await s.openChat('Uneven other', token('ZW', 5))
    await atRest(s)
    await s.openChat('Uneven chat', token('ZU', index))
    // Half a line is a move that nobody sees.
    const there = async () => { const row = await place(); return row && Math.abs(row.top - left.top) < 10 && row }
    const nearest = async () => JSON.stringify({ left, rows: (await places(s)).slice(0, 4) })
    await until(there, 'the message at its former place', 10_000).catch(async error => { throw new Error(`${error.message}: ${await nearest()}`) })
    await atRest(s)
    await delay(1_000)
    const back = await there()
    assert.ok(back, `the message stays there: ${await nearest()}`)
    return `${index}: ${left.top} ${back.top}`
}
const toEnd = async s => {
    await jump(s, 'last')
    await until(() => atEnd(s), 'the end of the chat')
    // The jump takes a few frames also in a chat that is at its end, and its last step can undo a turn of the wheel in WebKit.
    await delay(300)
}

/** Turns the wheel over the chat, or on a phone moves its list like a finger that lets go without a fling. */
const scrollBack = (s, by) => s.app.drag ? s.app.drag(-by) : wheel(s, -by)
/**
 * WebKit on a desktop scrolls outside of the page. When corrections came while the wheel turned, it tells the page where
 * it really is up to a second and a half later. The page takes that over, and nothing moves on the screen.
 */
const atPlace = s => delay(s.app.drag ? 500 : 1_800)
/**
 * Reads one line of the long reply in every frame that is shown for `ms`: the one nearest to the upper edge of the chat.
 * `far` is how far it was from where it stood at first, `grown` how much higher the list became meanwhile. `from` is a line
 * that was read before. `moves` tells when it was somewhere else, and how much of that its message did itself.
 */
const reads = (s, ms, from = null) => s.app.evaluate(async (time, from) => {
    const list = document.querySelector('.default-chat-screen')
    const lines = () => [...list.querySelectorAll('.chattext p')].filter(line => /^Line \d+ /.test(line.innerText) && line.getClientRects().length)
        .map(line => ({ name: line.innerText.split(' ')[1], top: line.getBoundingClientRect().top - list.getBoundingClientRect().top,
            inside: line.getBoundingClientRect().top - line.closest('.chattext').getBoundingClientRect().top }))
    const shown = () => new Promise(done => requestAnimationFrame(() => setTimeout(done)))
    await shown()
    const line = from ?? lines().sort((a, b) => Math.abs(a.top) - Math.abs(b.top))[0], height = list.scrollHeight, end = performance.now() + time
    if (!line) return { frames: 0 }
    const tops = [], moves = []
    while (performance.now() < end) {
        await shown()
        const now = lines().find(({ name }) => name === String(line.name))
        if (now && Math.abs(now.top - (tops.at(-1) ?? line.top)) > 1) moves.push([Math.round(performance.now() - end + time), Math.round(now.top - line.top), Math.round(now.inside - line.inside)])
        tops.push(now?.top ?? NaN)
    }
    const far = tops.map(top => Math.round(top - line.top))
    return { name: line.name, top: line.top, frames: far.length, off: far.filter(value => !(Math.abs(value) < 10)).length,
        least: Math.min(...far), most: Math.max(...far), last: far.at(-1), grown: Math.round(list.scrollHeight - height), end: Math.round(-list.scrollTop), inside: line.inside, moves: moves.slice(0, 12) }
}, ms, from)
/** Half a line is a move that nobody sees. */
const stands = (seen, when) => assert.ok(seen.frames > 10 && seen.off === 0, `the text stands still ${when}: ${JSON.stringify(seen)}`)

const reopened = [
    ['23.1 a chat of uneven messages that is left at its end opens at its end', async s => {
        await s.at('uneven', 'uneven-chat')
        const rounds = []
        for (let round = 0; round < returns; round++) {
            await toEnd(s)
            const images = () => s.app.evaluate(() => [...document.querySelectorAll('.default-chat-screen .chattext img')].map(({ complete, naturalHeight, height, src }) => ({ complete, naturalHeight, height, src: src.slice(0, 80) })))
            await until(async () => (await images()).some(({ naturalHeight }) => naturalHeight === 240), 'the picture of the last message')
                .catch(async error => { throw new Error(`${error.message}: ${JSON.stringify(await images())}`) })
            rounds.push(await comesBack(s, 59))
            assert.ok(await atEnd(s), 'the chat is at its end')
        }
        return { rounds }
    }],
    ['23.2 the same chat opens at the message where it was left above its end', async s => {
        await s.at('uneven', 'uneven-chat')
        const rounds = []
        for (const turns of [1, 3, 8]) {
            await toEnd(s)
            await atRest(s)
            for (let turn = 0; turn < turns; turn++) await wheel(s, -300)
            await atRest(s)
            assert.ok(!await atEnd(s), 'the chat is above its end')
            rounds.push(await comesBack(s, (await places(s)).find(({ visible }) => visible).index))
        }
        return { rounds }
    }],
    ['23.3 a chat that is left at its end while a long reply comes opens at the end of the reply', async s => {
        await s.at('uneven', 'uneven-chat')
        await toEnd(s)
        s.plans.push({ parts: [...words('GROWNREPLY', 6), ...Array.from({ length: 30 }, (_, line) => `\n\nLine ${line} of the reply.`)], delayMs: 100 })
        await s.submit('What came in today?')
        await s.shown('GROWNREPLY')
        await until(() => atEnd(s), 'the end of the reply')
        await s.openChat('Uneven other', token('ZW', 5))
        const { message } = await s.stored('uneven', 'uneven-chat', value => value.length === 62 && last(value).data.endsWith('Line 29 of the reply.'), 'the whole reply')
        await atRest(s)
        await s.openChat('Uneven chat', 'GROWNREPLY')
        await atRest(s)
        await delay(1_000)
        const row = (await places(s)).find(({ index }) => index === message.length - 1)
        assert.ok(row?.visible && await atEnd(s), `the end of the reply is in view: ${JSON.stringify((await places(s)).slice(0, 4))}`)
        return { top: row.top }
    }],
    ['23.4 a reader who scrolls back a little in a long reply that is written keeps the text', async s => {
        const line = number => `\n\nLine ${number} of the reply, `
        s.plans.push({ parts: [`LONGREPLY${Array.from({ length: 60 }, (_, index) => `${line(index)}there from the start.`).join('')}`,
            ...Array.from({ length: 130 }, (_, index) => [line(60 + index), 'which grows ', 'word by word.']).flat()], delayMs: 60,
            // Only the stored row tells that the reply was cut off, in a line above its text.
            finish: 'length' })
        await s.at('uneven', 'uneven-other')
        const before = (await s.conversation('uneven', 'uneven-other')).message.length
        await s.submit('What came in this week?')
        await s.shown('Line 62 of')
        await until(() => atEnd(s), 'the end of the reply')
        const seen = {}
        for (const by of [120, 300]) {
            await scrollBack(s, by)
            await atPlace(s)
            seen[`back ${by}`] = await reads(s, 3_000)
        }
        // The end is reached again although the reply still grows.
        await until(async () => { await scrollBack(s, -400); return atEnd(s) }, 'the end of the reply again')
        await delay(1_000)
        const follows = await atEnd(s)
        await scrollBack(s, 200)
        await atPlace(s)
        seen['back 200'] = await reads(s, 300)
        const { message } = await s.stored('uneven', 'uneven-other', value => value.length === before + 2 && last(value).data.endsWith('Line 189 of the reply, which grows word by word.'), 'the whole reply')
        assert.equal(message.length, before + 2)
        await atRest(s)
        seen['after it is stored'] = await reads(s, 1_000, seen['back 200'])
        assert.ok(seen['back 120'].grown > 200 && seen['back 300'].grown > 200, `the reply grows meanwhile: ${JSON.stringify(seen)}`)
        for (const [when, one] of Object.entries(seen)) stands(one, when)
        assert.ok(follows, 'the list goes along again from the end')
        return seen
    }],
    ['23.5 replies that come in one piece, or in two close together, are shown to a reader at the end', async s => {
        await s.at('uneven', 'uneven-other')
        await toEnd(s)
        const { length } = (await s.conversation('uneven', 'uneven-other')).message
        // A reply can be stored before it got a row, or before that had its text. This tells how many did. The list follows
        // a reply that was streamed at once. Automatic scrolling brings one that was not into view 0.7 seconds later.
        await s.app.evaluate(first => {
            const rows = new Set(), texts = new Set(), late = [], seen = new Set(), list = document.querySelector('.default-chat-screen')
            globalThis.writtenReplies = { rows, texts, late }
            new MutationObserver(() => {
                for (const row of list.querySelectorAll('[data-native-live-reply]')) {
                    rows.add(row.dataset.nativeLiveReply)
                    if (row.innerText.trim()) texts.add(row.dataset.nativeLiveReply)
                }
                for (const row of list.querySelectorAll('[data-chat-index]')) {
                    const index = Number(row.dataset.chatIndex)
                    if (index < first || (index - first) % 2 === 0 || seen.has(index) || !row.innerText.includes('ONEPIECE')) continue
                    seen.add(index)
                    setTimeout(() => { if (list.scrollTop < -2) late.push((index - first - 1) / 2) }, 200)
                }
            }).observe(list, { childList: true, subtree: true })
        }, length)
        const hidden = []
        for (let reply = 0; reply < pieces; reply++) {
            const text = `ONEPIECE${reply} ${'and all that came with it '.repeat(reply % 4 < 2 ? 60 : 4)}`.trim()
            s.plans.push(reply % 2 ? { parts: [text.slice(0, 40), text.slice(40)], delayMs: reply * 7 % 60 } : { parts: [text] })
            await s.submit(`What is the news of round ${reply}?`)
            await s.stored('uneven', 'uneven-other', value => value.length === length + 2 * (reply + 1) && last(value).data === text, 'the reply')
            // The page learns of a reply only after it is stored, on a slow device a second later.
            await until(async () => (await s.rows()).some(({ index, text }) => index === length + 2 * reply + 1 && text.includes(`ONEPIECE${reply}`)), 'the row of the reply')
            await atRest(s)
            await delay(300)
            const row = (await places(s)).find(({ index }) => index === length + 2 * reply + 1)
            if (row?.visible && await atEnd(s)) continue
            hidden.push(reply)
            await toEnd(s)
        }
        const seen = { replies: pieces, ...await s.app.evaluate(() => ({ withRow: writtenReplies.rows.size, withText: writtenReplies.texts.size, late: writtenReplies.late })), hidden }
        assert.equal(hidden.length + seen.late.length, 0, `every reply is in view: ${JSON.stringify(seen)}`)
        return seen
    }],
]

export const featureGroups = [
    { id: 'tools', options: origin => ({ root: { modules: [toolModule(origin)], enabledModules: ['app-run-tools'], translator: 'ko', ...hypa(origin) }, preset: { maxContext: 1200 },
        more: [recalling()] }), checks: tools },
    { id: 'requests', options: () => ({ root: { plugins: [logPlugin, hookPlugin], requestInfoInsideChat: true, requestRetrys: 1, banCharacterset: ['Hang'] } }), checks: requests },
    { id: 'notices', options: () => ({ root: { modules: [failingModule], autoContinueChat: true }, more: [failing(), searching()] }), checks: notices },
    { id: 'looks', options: () => ({ root: { appearancePresets: [...looks, framed], appearancePresetId: 0, streamingDeferDisplayProcessing: true }, more: [kept()], stored: Object.values(pictures) }), checks: appearances },
    { id: 'rules', options: () => ({ more: [pictured()] }), checks: rules },
    { id: 'reopened', options: () => ({ more: [uneven()], stored: tall }), checks: reopened },
    // Sound reaches the provider only with these flags of the model.
    { id: 'files', options: () => ({ preset: { maxContext: 128_000, enableCustomFlags: true, customFlags: [0, 2, 6, 8, 12] }, more: loudChats(), stored: sounds }), checks: files },
]
