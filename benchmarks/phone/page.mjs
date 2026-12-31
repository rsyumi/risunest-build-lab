/**
 * Runs in the page of a real phone, beside the tools of `tests/native/app-run/page.mjs`. It makes the synthetic library
 * and uses the chat as a person does. Whoever drives the phone calls these steps and measures the processes.
 */
export function installPhoneSteps() {
    if (globalThis.__phone) return
    const page = globalThis.__appRun
    const pause = ms => new Promise(resolve => setTimeout(resolve, ms))
    const until = async (read, label, timeoutMs = 120_000) => {
        const end = performance.now() + timeoutMs
        for (;;) {
            const value = await read()
            if (value) return value
            if (performance.now() > end) throw new Error(`timeout: ${label}; dialogs: ${JSON.stringify(page.modals().map(modal => page.text(modal).slice(0, 300)))}`)
            await pause(50)
        }
    }
    const invoke = async (command, args = {}) => {
        try { return await globalThis.__TAURI_INTERNALS__.invoke(command, args) }
        catch (error) { throw new Error(`${command}: ${typeof error === 'string' ? error : error?.message ?? JSON.stringify(error)}`) }
    }

    const filler = ['The harbour lamps went out one after another while the tide kept pushing at the wall.',
        'She folded the map twice, then once more, and left it under the blue cup.',
        'Nothing on the shelf had moved since the last storm except the brass compass.',
        '"We can still take the long road," he said, *not quite believing it himself*.']
    const messages = (prefix, count) => Array.from({ length: count }, (_, index) => ({
        role: index % 2 ? 'char' : 'user', chatId: `${prefix.toLowerCase()}-${index}`, time: Date.UTC(2026, 0, 1) + index * 60_000,
        data: `${prefix}${String(index).padStart(4, '0')}z ${filler[index % 4]} ${filler[(index * 3 + 1) % 4]}`,
    }))
    const character = (chaId, name, message) => ({
        type: 'character', chaId, name, chatPage: 0, desc: `${name} speaks plainly.`, firstMessage: `Greeting of ${name}.`, bias: [],
        globalLore: [], customscript: [], triggerscript: [], chatFolders: [],
        chats: [{ id: `${chaId}-chat`, name: `${name} chat`, note: '', fmIndex: -1, localLore: [], scriptstate: {}, message }],
    })
    const library = (origin, files) => {
        const preset = {
            aiModel: 'reverse_proxy', subModel: 'reverse_proxy', customAPIFormat: 0, forceReplaceUrl: `${origin}/v1/chat/completions`,
            proxyKey: 'sk-synthetic-phone', customProxyRequestModel: 'phone-model', mainPrompt: 'Synthetic main prompt.', jailbreak: '', globalNote: '',
            maxContext: 128_000, maxResponse: 200, promptTemplate: null, promptPreprocess: false,
            formatingOrder: ['main', 'description', 'personaPrompt', 'chats', 'lastChat', 'jailbreak', 'lorebook', 'globalNote', 'authorNote'],
        }
        const persona = { id: 'persona-a', name: 'Tester', personaPrompt: 'A synthetic tester.', note: '', icon: '' }
        const characters = [
            character('long', 'Long', messages('A', 2000)),
            character('short', 'Short', messages('B', 6)),
            // A message sends one sound file, so each file has its own.
            character('files', 'Files', [...messages('C', 2), ...files.map((key, index) => ({
                role: 'user', chatId: `c-file-${index}`, time: Date.UTC(2026, 0, 2) + index * 60_000,
                data: `${index === files.length - 1 ? 'C0002z' : `Sound ${index}`} {{inlay::${key}}}`,
            }))]),
        ]
        return { characters, presets: [{ id: 'preset-a', name: 'Synthetic preset', ...preset }], root: {
            formatversion: 3, ...preset, botPresetsId: 'preset-a', selectedPersona: persona.id, personas: [persona],
            characterOrder: characters.map(({ chaId }) => chaId), language: 'en', theme: '', didFirstSetup: true, requestRetrys: 0,
            useStreaming: true, usePlainFetch: false, streamingDisplayOptimizationMode: 'off', hideRealm: true, translator: '', autoTranslate: false,
            // Pictures, sound and video reach the provider.
            enableCustomFlags: true, customFlags: [0, 2, 6, 8, 12],
            plugins: [], modules: [], enabledModules: [], loadouts: [], presetChain: '',
        } }
    }

    /** One sound file of noise, sent to the store in parts as the app does. */
    const upload = async (sessionId, size, seed) => {
        const uploadId = crypto.randomUUID(), part = 64 * 1024
        await invoke('asset_cas_job_upload_open', { uploadId, sessionId, role: 'direct-object', totalBytes: size, binary: false, document: null })
        const noise = new Uint8Array(part)
        crypto.getRandomValues(noise)
        for (let offset = 0; offset < size; offset += part) {
            const data = Array.from(noise.subarray(0, Math.min(part, size - offset)))
            data[60] = seed
            data[61] = (offset / part) & 255
            if (!offset) data.splice(0, 44, ...header(size))
            await invoke('asset_cas_job_upload_chunk', { uploadId, offset, data })
        }
        return invoke('asset_cas_job_upload_finish', { uploadId })
    }
    const header = size => {
        const view = new DataView(new ArrayBuffer(44))
        const text = (at, value) => [...value].forEach((letter, index) => view.setUint8(at + index, letter.charCodeAt(0)))
        text(0, 'RIFF'); view.setUint32(4, size - 8, true); text(8, 'WAVEfmt '); view.setUint32(16, 16, true)
        view.setUint16(20, 1, true); view.setUint16(22, 2, true); view.setUint32(24, 44_100, true); view.setUint32(28, 176_400, true)
        view.setUint16(32, 4, true); view.setUint16(34, 16, true); text(36, 'data'); view.setUint32(40, size - 44, true)
        return new Uint8Array(view.buffer)
    }

    const menu = 'button[aria-label="Menu"]', composer = 'textarea.text-input-area', stop = 'button[aria-labelledby="cancel"]'
    const listed = () => page.all('[data-char-id]').length > 0
    const idle = () => until(() => page.all(stop).length === 0 && page.all('.button-icon-send').length === 1, 'an idle composer', 300_000)
    const noted = () => ({ dialogs: page.dialogs.splice(0), failures: page.failures.splice(0) })
    const steps = {
        /** Replaces the library of this fresh profile. The app has to start again afterwards. */
        async seed({ origin, files, bytes }) {
            await until(() => invoke('native_startup_status').then(() => true, () => false), 'the startup')
            const { revision } = await until(() => invoke('pds_open').catch(() => null), 'the store')
            const keys = Array.from({ length: files }, (_, index) => `phone-file-${index}`)
            const { root, presets, characters } = library(origin, keys)
            const { stagingId } = await invoke('pds_replace_begin')
            await invoke('pds_replace_put_root', { stagingId, root })
            await invoke('pds_replace_put_presets', { stagingId, presets })
            for (const value of characters) await invoke('pds_replace_add_characters', { stagingId, characters: [value] })
            const from = performance.now()
            const sessionId = await invoke('asset_cas_job_begin', { kind: 'direct-asset-or-inlay-write' })
            const aliases = []
            for (const [index, key] of keys.entries()) {
                const { contentHash, byteSize } = await upload(sessionId, bytes, index)
                aliases.push({ key, objectHash: contentHash, kind: 'inlay', inlayType: 'audio', size: byteSize, mime: 'audio/wav', name: `${key}.wav`, ext: 'wav' })
            }
            await invoke('asset_cas_job_seal', { sessionId })
            await invoke('pds_replace_put_asset_aliases', { stagingId, aliases })
            await invoke('pds_replace_commit', { stagingId, expectedRevision: null })
            await invoke('asset_cas_job_release', { sessionId, outcome: 'committed' })
            const uploadMs = Math.round(performance.now() - from)
            await invoke('pds_set_device_setting', { key: 'risuNestDefaultPluginsAttempted', value: JSON.stringify(['provider-manager', 'yumi-translator', 'yumi-assistant']) })
            await invoke('boot_attempt_complete')
            return { revision, uploadMs, stored: aliases.reduce((sum, { size }) => sum + size, 0) }
        },
        /** The app is on the screen, the terms are accepted and no dialog is open. */
        async ready() {
            await until(() => page.all(menu).length > 0 || listed(), 'the menu button', 300_000)
            await pause(500)
            await until(() => {
                const terms = page.modals().find(modal => page.text(modal).includes('To use RisuNest, accept'))
                for (const button of terms?.querySelectorAll('button') ?? []) if (page.text(button) === 'Accept') button.click()
                return page.modals().length === 0
            }, 'a screen without dialogs')
            return { width: innerWidth, height: innerHeight, scale: devicePixelRatio, agent: navigator.userAgent }
        },
        /** Opens a character and its only chat. `shown` is a text of its last message. */
        async open({ id, shown }) {
            if (!listed()) page.click(menu)
            await until(listed, 'the character list')
            await pause(500)
            const from = performance.now()
            document.querySelector(`[data-char-id="${id}"]`).click()
            await until(() => page.count(shown) === 1, `the message ${shown}`)
            const ms = Math.round(performance.now() - from)
            const backdrop = page.all('[role="button"].sidebar-dark-animation')[0]
            backdrop?.click()
            await until(() => page.all('.sidebar-dark-animation, .sidebar-dark-close-animation').length === 0 && page.all(composer).length === 1, 'the closed sidebar')
            await idle()
            return { ms }
        },
        /** Presses send. The answer is the time of the press by the clock of the device. */
        async send({ text }) {
            await idle()
            page.fill(composer, text)
            await pause(300)
            const at = Date.now()
            page.click('.button-icon-send')
            await until(() => page.all(stop).length === 1, 'the stop button')
            document.activeElement?.blur()
            return { at }
        },
        /** Waits until the reply is on the screen and the composer is free, or until the app says why there is none. */
        async settled({ label }) {
            const from = performance.now()
            const end = await until(() => page.modals().length ? 'dialog' : page.count(label) === 1 && page.all(stop).length === 0 && 'reply',
                `the reply ${label}`, 600_000)
            const result = { end, ms: Math.round(performance.now() - from), ...noted() }
            if (end === 'dialog') {
                const modal = page.modals().at(-1), details = [...modal.querySelectorAll('button')].find(button => /^show error details$/i.test(page.text(button)))
                details?.click()
                await pause(300)
                if (details) result.details = page.text(modal).slice(-400)
                for (const button of page.modals().at(-1).querySelectorAll('button')) if (/^(ok|close|confirm)$/i.test(page.text(button))) { button.click(); break }
                await until(() => page.modals().length === 0, 'the closed dialog')
            }
            await idle()
            return result
        },
        async shown({ label }) { await until(() => page.count(label) === 1, `the text ${label}`); return {} },
        async stop() {
            page.click(stop)
            const from = performance.now()
            await idle()
            return { ms: Math.round(performance.now() - from) }
        },
        async stored({ id }) {
            const { value } = await invoke('pds_read_conversation', { characterId: id, conversationId: `${id}-chat`, lease: null })
            const last = value.message.at(-1)
            return { count: value.message.length, role: last.role, length: last.data.length, start: last.data.slice(0, 40), end: last.data.slice(-20) }
        },
        async state() {
            return { elements: document.getElementsByTagName('*').length, heap: Math.round((performance.memory?.usedJSHeapSize ?? 0) / 1e6), ...noted() }
        },
    }
    globalThis.__phone = {
        /** The result of a step as JSON. A failure is a result as well. */
        async run(name, args = {}) {
            try { return JSON.stringify(await steps[name](args)) }
            catch (error) { return JSON.stringify({ error: String(error?.message ?? error).slice(0, 1200), ...noted() }) }
        },
    }
}
