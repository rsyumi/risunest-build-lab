/** Runs in the page before the app's own code. It only observes the screen and presses what a user could press. */
export function installPageTools() {
    if (globalThis.__appRun) return
    // The default of ten frames ends before the caller of an asynchronous display pass.
    Error.stackTraceLimit = 40
    const visible = element => element.getClientRects().length > 0
    const text = element => (element?.innerText ?? '').replace(/\s+/g, ' ').trim()
    const all = (selector, root = document) => [...root.querySelectorAll(selector)].filter(visible)
    const dialogs = []
    // The bars over a chat whose rows did not come, also those that go away again.
    const bars = []
    const failures = []
    const last = new WeakMap()
    const modals = () => all('.z-modal, [role="dialog"], [role="alertdialog"]')
    const scan = () => {
        for (const modal of modals()) {
            const value = text(modal).slice(0, 800)
            if (!value || last.get(modal) === value) continue
            last.set(modal, value)
            dialogs.push({ at: Date.now(), text: value })
        }
        for (const bar of all('[data-chat-load-error]')) {
            if (last.has(bar)) continue
            last.set(bar, true)
            bars.push({ at: Date.now(), text: text(bar) })
        }
    }
    const observer = new MutationObserver(scan)
    const lookForDialogs = on => { if (on) observer.observe(document, { subtree: true, childList: true, characterData: true }); else observer.disconnect() }
    lookForDialogs(true)
    const failure = (kind, reason) => failures.push({ at: Date.now(), kind,
        text: String(reason?.stack ?? reason?.message ?? reason).slice(0, 1500) })
    // The app leaves these two notices of a browser out as well, by the same rule.
    const notices = ['ResizeObserver loop completed with undelivered notifications.', 'ResizeObserver loop limit exceeded']
    // WebKit reports the errors of its own media controls like this. Only a dialog about one is a fault of the app.
    const nameless = ({ message, filename, lineno }) => message === 'Script error.' && !filename && !lineno
    const kindOf = event => event.error != null ? 'error' : notices.includes(event.message) ? 'resize notice' : nameless(event) ? 'nameless error' : 'error'
    addEventListener('error', event => { if (event instanceof ErrorEvent) failure(kindOf(event), event.error ?? event.message) }, true)
    addEventListener('unhandledrejection', event => failure('unhandledrejection', event.reason), true)

    const press = element => { element.scrollIntoView({ block: 'nearest' }); element.click() }
    const one = (found, label) => {
        if (found.length !== 1) throw new Error(`${found.length} matches for ${label}`)
        return found[0]
    }
    // When the list of the characters was drawn first and nothing covered it, and when a picture of it came last. `seen` is when the first look was.
    const born = { seen: Date.now(), looks: 0, pictures: 0 }
    const look = () => {
        const [first] = [...all('[data-char-id]'), ...all('button[aria-label="Menu"]')], now = Date.now()
        if (!born.list) {
            const box = first?.getBoundingClientRect()
            if (box && first.contains(document.elementFromPoint(box.left + box.width / 2, box.top + box.height / 2))) born.list = now
            else born.looks++
        } else {
            const there = all('[data-char-id] img').filter(image => image.complete && image.naturalWidth && image.getBoundingClientRect().top < innerHeight).length
            if (there > born.pictures) Object.assign(born, { pictures: there, drawn: now })
        }
        if (now - (born.list ?? now) < 5_000) requestAnimationFrame(look)
    }
    look()
    const rowText = element => element.querySelector('.chattext')?.innerText.trim() ?? ''
    let frames, builds, scripts, screen, marks
    const loading = () => all('[data-chat-initial-loading], .inset-0.z-30 > .loading-progress').length > 0
    globalThis.__appRun = {
        visible, text, all, bars, dialogs, failures, modals, born,
        /** Without it a change of the page costs nothing for the driver. */
        lookForDialogs,
        click(selector) { press(one(all(selector).filter(element => !element.disabled), selector)) },
        // The innermost visible elements that show exactly this text.
        clickText(value, root = document) {
            const found = all('button, [role="button"], label, span, div, a', root)
                .filter(element => text(element) === value && !element.disabled)
            const innermost = found.filter(element => !found.some(other => other !== element && element.contains(other)))
            press(one(innermost, JSON.stringify(value)))
        },
        fill(selector, value) {
            const element = one(all(selector).filter(entry => !entry.disabled), selector)
            element.focus()
            const type = element instanceof HTMLTextAreaElement ? HTMLTextAreaElement : HTMLInputElement
            Object.getOwnPropertyDescriptor(type.prototype, 'value').set.call(element, value)
            element.dispatchEvent(new Event('input', { bubbles: true }))
            element.dispatchEvent(new Event('change', { bubbles: true }))
        },
        rows() {
            return all('[data-chat-index]').filter(element => element.querySelector('.chattext') && !element.querySelector('[data-chat-index]'))
                .map(element => ({ index: Number(element.dataset.chatIndex), id: element.dataset.chatId ?? null, text: rowText(element) }))
        },
        /** How many visible message texts hold the token. */
        count(token) { return all('.chattext').filter(element => element.textContent.includes(token)).length },
        /** Records on every frame how often the token is shown, and the length of the longest text that holds it. */
        watch(token) {
            const seen = []
            const run = { stop: false, seen }
            frames = run
            const tick = () => {
                if (run.stop) return
                const holding = all('.chattext').filter(element => element.textContent.includes(token))
                const count = holding.length
                const length = Math.max(0, ...holding.map(element => element.textContent.trim().length))
                const previous = seen.at(-1)
                if (!previous || previous.count !== count || previous.length !== length) seen.push({ at: Date.now(), count, length })
                requestAnimationFrame(tick)
            }
            tick()
        },
        watched() { frames.stop = true; return frames.seen },
        /** Whether a loading screen covers the chat. The rows of a chat that opens are made behind it. */
        loading,
        /** Records on every frame how long the loading screen stays. */
        watchLoading() {
            const run = { stop: false, ms: 0 }
            if (screen) screen.stop = true
            screen = run
            let from
            const tick = () => {
                if (run.stop) return
                if (loading()) run.ms = performance.now() - (from ??= performance.now())
                requestAnimationFrame(tick)
            }
            tick()
        },
        loadingMs() { screen.stop = true; return Math.round(screen.ms) },
        /**
         * Records on every frame each message whose text the display scripts have not changed yet: it matches `raw`, or lacks
         * `made`. A message without a text is listed as `empty`, and one that leaves the screen for a moment as `gone`.
         */
        watchScripts(raw, made = '') {
            const [pattern, ran] = [new RegExp(raw), new RegExp(made)]
            const run = scripts = { stop: false, spans: [], shown: new Set(), open: new Map() }
            const missing = new Map()
            const end = (row, now) => { const { from, ...span } = run.open.get(row); run.open.delete(row); run.spans.push({ ...span, ms: Math.round(now - from) }) }
            const tick = now => {
                if (run.stop) { for (const row of run.open.keys()) end(row, now); return }
                const there = new Set(all('[data-chat-index]').filter(row => row.querySelector('.chattext') && !row.querySelector('[data-chat-index]')))
                for (const row of run.open.keys()) if (!there.has(row)) end(row, now)
                const texts = new Set([...there].filter(row => row.querySelector('.chattext').textContent.trim()).map(row => row.dataset.chatIndex))
                for (const index of run.shown) {
                    if (!texts.has(index)) missing.set(index, (missing.get(index) ?? 0) + 1)
                    else if (missing.has(index)) {
                        run.spans.push({ index: Number(index), state: 'gone', frames: missing.get(index) })
                        missing.delete(index)
                    }
                }
                for (const row of there) {
                    const value = row.querySelector('.chattext').textContent.trim()
                    const state = !value ? 'empty' : pattern.test(value) || !ran.test(value) ? 'raw' : 'made'
                    const known = run.open.get(row)
                    if (known?.state === state) { known.frames++; continue }
                    if (known) end(row, now)
                    if (state === 'made') run.shown.add(row.dataset.chatIndex)
                    else run.open.set(row, { index: Number(row.dataset.chatIndex), state, from: now, frames: 1, text: value.slice(0, 80) })
                }
                requestAnimationFrame(tick)
            }
            requestAnimationFrame(tick)
        },
        async watchedScripts() {
            scripts.stop = true
            await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))
            return { spans: scripts.spans, shown: [...scripts.shown].map(Number).sort((a, b) => a - b) }
        },
        /** The messages that have the frame that a jump draws around its target. */
        framed: () => all('.default-chat-screen .ring-2.ring-blue-500').map(element =>
            Number((element.closest('[data-chat-index]') ?? element.querySelector('[data-chat-index]'))?.dataset.chatIndex)),
        /** Records on every frame which messages have that frame, and when that changes. */
        watchMarks() {
            if (marks) marks.stop = true
            const run = marks = { stop: false, shown: new Set(), from: Date.now(), frames: 0, times: [] }
            const tick = () => {
                if (run.stop) return
                const now = globalThis.__appRun.framed()
                run.frames++
                now.forEach(index => run.shown.add(index))
                if (String(now) !== String(run.times.at(-1)?.[1] ?? [])) run.times.push([Date.now() - run.from, now])
                requestAnimationFrame(tick)
            }
            tick()
        },
        marked() { marks.stop = true; return { shown: [...marks.shown], frames: marks.frames, after: Date.now() - marks.from, times: marks.times, now: globalThis.__appRun.framed() } },
        /** Counts how often the content of each message on the screen before this index is built again. */
        watchRows(end) {
            builds?.observer.disconnect()
            const known = new Set(all('[data-chat-index]').map(element => element.dataset.chatIndex).filter(index => Number(index) < end))
            const counts = {}
            const add = row => { const { chatIndex } = row.dataset; if (known.has(chatIndex)) counts[chatIndex] = (counts[chatIndex] ?? 0) + 1 }
            const observer = new MutationObserver(records => {
                for (const { target, addedNodes } of records) for (const node of addedNodes) {
                    if (!(node instanceof Element)) continue
                    if (target instanceof Element && target.matches('[data-chat-index]')) add(target)
                    for (const row of [...(node.matches('[data-chat-index]') ? [node] : []), ...node.querySelectorAll('[data-chat-index]')]) if (row.firstElementChild) add(row)
                }
            })
            observer.observe(document.querySelector('.default-chat-screen'), { childList: true, subtree: true })
            builds = { observer, counts, watched: known.size }
        },
        builtRows() { builds.observer.disconnect(); return { watched: builds.watched, counts: builds.counts } },
    }
}
