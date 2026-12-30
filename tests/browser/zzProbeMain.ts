import '../../src/styles.css'
import { mount, flushSync } from 'svelte'
import ZzHost from './ZzHost.svelte'
import ZzScreen from './ZzScreen.svelte'
import { chatScreenState } from '../../src/ts/ui/chatScreenState.svelte'
import { extra, host, htmls } from './zzState.svelte'
import * as visibility from '../../src/ts/chatContentVisibility'
import { PersistentConversationViewportSource, SynchronousSessionConversationViewportSource } from '../../src/ts/conversationViewportSource'
import { ActiveConversationSession } from '../../src/ts/storage/activeConversationSession'
import { startNativeLiveReply } from '../../src/ts/process/nativeLiveReply.svelte'
import { DBState } from '../../src/ts/stores.svelte'

type Row = { id: string; height: number; role?: string; kind?: string; ms?: number }
type Chat = { id: string; rows: any[]; revision: number; source: any }
const toMessage = ({ id, height, role = 'char', kind = '', ms = 0 }: Row) => ({ role, data: `${id}|${height}|${kind}|${ms}`, chatId: id })
let list = document.createElement('div')
list.className = 'h-full w-full flex flex-col-reverse overflow-y-auto relative default-chat-screen'
list.innerHTML = '<div class="mt-2 mb-2 flex items-stretch w-full"><div style="height:44px;width:100%" data-zz-composer></div></div>'
document.querySelector('main')!.append(list)
const db = DBState.db as any
db.autoScrollToNewMessage = true
db.alwaysScrollToNewMessage = false
db.zoomsize = 100
db.lineHeight = 1.25

let readDelay = 0
const chats = new Map<string, Chat>()
function addChat(id: string, rows: Row[]) {
    const chat: Chat = { id, rows: rows.map(toMessage), revision: 1, source: null }
    chats.set(id, chat)
    open(chat)
    return chat
}
/** The product makes a source each time a chat is opened. */
function open(chat: Chat) {
    chat.source = new PersistentConversationViewportSource({
        reader: { readConversationWindow: async ({ characterId, conversationId, startIndex, limit }: any) => {
            const revision = chat.revision, rows = chat.rows
            if (readDelay) await new Promise(done => setTimeout(done, readDelay))
            return { revision, value: {
                characterId, conversationId, startIndex, endIndex: Math.min(rows.length, startIndex + limit), totalMessages: rows.length,
                messages: rows.slice(startIndex, startIndex + limit), hasMoreBefore: startIndex > 0, hasMoreAfter: startIndex + limit < rows.length,
            } }
        } },
        characterId: 'synthetic-character', conversationId: chat.id, revision: chat.revision, totalMessages: chat.rows.length, rowBudget: 64,
    } as any)
}
let current: Chat
const commit = (chat: Chat, structure = true, rewritten: any[] = []) => chat.source.installProjection(++chat.revision, chat.rows.length, structure, rewritten)
const nextFrame = () => new Promise<void>(done => requestAnimationFrame(() => done()))

function measure() {
    const box = list.getBoundingClientRect()
    const rows = [...list.querySelectorAll<HTMLElement>('[data-zz-id]')].filter(e => e.getClientRects().length).map(e => {
        const r = e.getBoundingClientRect()
        return { id: e.dataset.zzId!, top: r.top - box.top, bottom: r.bottom - box.top, live: e.dataset.zzLive !== undefined }
    }).sort((a, b) => a.top - b.top)
    const visible = rows.filter(r => r.bottom > 0 && r.top < box.height)
    // The product keeps the row whose upper edge is nearest to that of the list.
    const read = visible.reduce<typeof rows[number] | undefined>((best, r) => !best || Math.abs(r.top) < Math.abs(best.top) ? r : best, undefined)
    const holes = [...list.querySelectorAll<HTMLElement>('[data-chat-gap], [data-chat-height-pending]')].filter(e => {
        const r = e.getBoundingClientRect()
        return r.height > 0 && r.bottom > box.top + 1 && r.top < box.bottom - 1
    }).length
    return { scrollTop: list.scrollTop, scrollHeight: list.scrollHeight, height: box.height, visible: visible.map(({ id, top, bottom }) => ({ id, top, h: bottom - top })), read, holes, unread: host.unread }
}
async function settle(minMs = 260, maxMs = 6000) {
    const start = performance.now()
    let last = '', same = 0
    while (performance.now() - start < maxMs) {
        await nextFrame()
        const m = measure()
        const now = JSON.stringify([m.scrollTop, m.visible, m.holes])
        same = now === last ? same + 1 : 0
        last = now
        if (same >= 10 && performance.now() - start >= minMs) return { ms: Math.round(performance.now() - start), settled: true, holes: m.holes }
    }
    return { ms: maxMs, settled: false, holes: measure().holes }
}

let trace: { id: string; top: number; min: number; max: number; frames: number; missing: number; holes: number; away: number; on: boolean } | null = null
function startTrace() {
    const m = measure()
    const t = trace = { id: m.read?.id ?? '', top: m.read?.top ?? 0, min: 0, max: 0, frames: 0, missing: 0, holes: 0, away: 0, on: true }
    const frame = () => {
        if (!t.on) return
        const box = list.getBoundingClientRect()
        t.frames++
        const e = list.querySelector<HTMLElement>(`[data-zz-id="${t.id}"]`)
        if (e?.getClientRects().length) {
            const moved = e.getBoundingClientRect().top - box.top - t.top
            t.min = Math.min(t.min, moved)
            t.max = Math.max(t.max, moved)
        } else t.missing++
        t.away = Math.min(t.away, list.scrollTop)
        if (measure().holes) t.holes++
        requestAnimationFrame(frame)
    }
    requestAnimationFrame(frame)
}
function stopTrace() {
    if (!trace) return null
    trace.on = false
    const { id, min, max, frames, missing, holes, away } = trace
    return { id, min: Math.round(min), max: Math.round(max), frames, missing, holes, away: Math.round(away) }
}

const found = () => { zz.list = list = document.querySelector<HTMLDivElement>('[data-zz-list]') ?? list }
let recorder: { frames: any[]; on: boolean } | null = null
let wholeWrite: (height: number) => void = () => {}
let live: { id: string; sequence: number; text: string; wake: (() => void)[]; release: () => void; continued: boolean } | null = null
let tickets = 0
const zz: any = {
    list, measure, settle, startTrace, stopTrace, extra, host, htmls, visibility,
    css(text: string) { const style = document.createElement('style'); style.textContent = text; document.head.append(style) },
    options(values: any) { Object.assign(db, values.db ?? {}); readDelay = values.readDelay ?? readDelay; if (values.order) zz.order(values.order) },
    /** The text of each row is prepared apart, as in the product, so rows are drawn in several frames and in any order. */
    order({ mode, seed = 1, spread = 120 }: any) {
        let a = seed >>> 0
        const random = () => { a = (a + 0x6D2B79F5) >>> 0; let t = a; t = Math.imul(t ^ (t >>> 15), t | 1); t ^= t + Math.imul(t ^ (t >>> 7), t | 61); return ((t ^ (t >>> 14)) >>> 0) / 4294967296 }
        host.resolver = { resolve: async ({ row, totalMessages }: any) => {
            const last = row.absoluteIndex === totalMessages - 1
            const ms = mode === 'last late' ? (last ? spread : 10) : mode === 'last first' ? (last ? 10 : spread) : mode === 'upwards' ? 10 + Math.min(20, totalMessages - 1 - row.absoluteIndex) * 15
                : mode === 'downwards' ? 10 + Math.max(0, 20 - (totalMessages - 1 - row.absoluteIndex)) * 15 : random() * spread
            await new Promise(done => setTimeout(done, ms))
            return { kind: 'bounded' }
        } }
    },
    setup(rowsByChat: Record<string, Row[]>, first: string, screen = false) {
        for (const [id, rows] of Object.entries(rowsByChat)) addChat(id, rows)
        current = chats.get(first)!
        host.owner = { type: 'character', name: 'Synthetic', chaId: 'synthetic-character', chatPage: Object.keys(rowsByChat).indexOf(first), firstMessage: '', alternateGreetings: [],
            customscript: [], triggerscript: [], globalLore: [], additionalAssets: [], emotionImages: [],
            chats: Object.keys(rowsByChat).map(id => ({ id, message: [], note: '', name: '', localLore: [] })) }
        host.source = current.source
        if (screen) {
            list.remove()
            flushSync(() => { mount(ZzScreen, { target: document.querySelector('main')! }) })
            found()
            return
        }
        mount(ZzHost, { target: list })
        list.addEventListener('scroll', () => { if (host.instance?.isAtBottom() ?? true) host.unread = false })
    },
    /** The page holds the whole chat, as the web build does while a reply is written. */
    setupWhole(rows: Row[], streaming: boolean) {
        const conversation: any = { id: 'whole', message: rows.map(toMessage), note: '', name: '', localLore: [], isStreaming: streaming }
        host.owner = { type: 'character', name: 'Synthetic', chaId: 'synthetic-character', chatPage: 0, firstMessage: '', alternateGreetings: [],
            customscript: [], triggerscript: [], globalLore: [], additionalAssets: [], emotionImages: [], chats: [conversation] }
        const live = host.owner.chats[0]
        const session = new ActiveConversationSession({ characterId: 'synthetic-character', conversationId: 'whole', conversation: live, storeRevision: 1, measureMessage: () => 1 } as any)
        host.source = new SynchronousSessionConversationViewportSource({ session, captureCurrent: () => ({ character: host.owner, conversation: live }) } as any)
        wholeWrite = height => {
            const index = live.message.length - 1, message = live.message[index]
            session.replaceRange(session.positionAt(index), 1, [{ ...message, data: `${message.chatId}|${height}||0` }] as any)
        }
        mount(ZzHost, { target: list })
        list.addEventListener('scroll', () => { if (host.instance?.isAtBottom() ?? true) host.unread = false })
    },
    async writeWhole(heights: number[], every: number) { for (const height of heights) { wholeWrite(height); await new Promise(done => setTimeout(done, every)) } },
    count: () => current.rows.length,
    /** The whole screen goes away and comes back, as with the settings. */
    closeScreen() { flushSync(() => { host.open = false }) },
    openScreen() { open(current); flushSync(() => { host.source = current.source; host.open = true }); found() },
    saved: (id = current.id) => chatScreenState.readAnchor({ characterId: 'synthetic-character', conversationId: id }) ?? null,
    header(height: number) { flushSync(() => { host.header = height }) },
    /** The paragraph, or the row, whose upper edge is nearest to that of the list. */
    reading() {
        const box = list.getBoundingClientRect()
        let best: any = null
        for (const e of list.querySelectorAll<HTMLElement>('[data-zz-para], [data-zz-id]:not(:has([data-zz-para]))')) {
            const r = e.getBoundingClientRect()
            if (!e.getClientRects().length || r.bottom <= box.top || r.top >= box.bottom) continue
            const top = r.top - box.top
            if (!best || Math.abs(top) < Math.abs(best.top)) best = { id: e.closest<HTMLElement>('[data-zz-id]')!.dataset.zzId, para: e.dataset.zzPara ?? null, top }
        }
        return best && { ...best, top: Math.round(best.top * 10) / 10 }
    },
    whereIs(at: any) {
        if (!at) return null
        const row = [...list.querySelectorAll<HTMLElement>(`[data-zz-id="${at.id}"]`)].find(e => e.getClientRects().length)
        const e = at.para === null ? row : row?.querySelector(`[data-zz-para="${at.para}"]`)
        return e ? Math.round((e.getBoundingClientRect().top - list.getBoundingClientRect().top) * 10) / 10 : null
    },
    /** How far the end of the messages is below the end of the list without its composer. */
    below() {
        const composer = list.querySelector<HTMLElement>('[data-zz-composer]')!.parentElement!
        return Math.round(composer.getBoundingClientRect().bottom - list.getBoundingClientRect().bottom)
    },
    /** Space or overlap between two rows that follow each other on the screen. */
    seams() {
        const rows = [...list.querySelectorAll<HTMLElement>('.chat-message-container')].filter(e => e.getClientRects().length).map(e => e.getBoundingClientRect()).sort((a, b) => a.top - b.top)
        const box = list.getBoundingClientRect()
        let worst = 0
        for (let i = 1; i < rows.length; i++) if (rows[i].top > box.top && rows[i].top < box.bottom) { const d = rows[i].top - rows[i - 1].bottom; if (Math.abs(d) > Math.abs(worst)) worst = d }
        return Math.round(worst)
    },
    ids: () => current.rows.map((row: any) => row.chatId),
    append(rows: Row[], structure = true, chatId?: string) {
        const chat = chatId ? chats.get(chatId)! : current
        chat.rows = [...chat.rows, ...rows.map(toMessage)]
        commit(chat, structure)
    },
    remove(index: number) {
        current.rows = current.rows.filter((_: any, i: number) => i !== index)
        commit(current)
    },
    insert(index: number, row: Row) {
        current.rows = current.rows.toSpliced(index, 0, toMessage(row))
        commit(current)
    },
    removeMany(from: number, count: number) {
        current.rows = current.rows.toSpliced(from, count)
        commit(current)
    },
    /** Another chat with the first messages of this one, as a branch. */
    branch(id: string, count: number) {
        const chat: Chat = { id, rows: current.rows.slice(0, count).map((row: any) => ({ ...row })), revision: 1, source: null }
        chats.set(id, chat)
        host.owner.chats.push({ id, message: [], note: '', name: '', localLore: [] })
        zz.switchTo(id)
    },
    /** Two changes in one task, with an optional gap. */
    async pair(first: any[], gap: number, second: any[]) {
        zz[first[0]](...first.slice(1))
        if (gap >= 0) await new Promise(done => setTimeout(done, gap))
        zz[second[0]](...second.slice(1))
    },
    async growOver(id: string, from: number, to: number, ms: number, everyCommit: number) {
        const start = performance.now()
        let committed = start
        for (;;) {
            await nextFrame()
            const now = performance.now(), part = Math.min(1, (now - start) / ms)
            extra.set(id, from + (to - from) * part)
            if (everyCommit && now - committed >= everyCommit) { committed = now; commit(current) }
            if (part === 1) return
        }
    },
    /** Notes every frame: the position of the list and the rows on the screen. */
    record() {
        const frames: any[] = []
        recorder = { frames, on: true }
        const start = performance.now(), mine = recorder
        const frame = () => {
            if (!mine.on) return
            const m = measure()
            frames.push([Math.round(performance.now() - start), Math.round(m.scrollTop * 10) / 10, m.holes, m.visible.map(v => [v.id, Math.round(v.top * 10) / 10, Math.round(v.h)]), zz.seams(), zz.reading()])
            requestAnimationFrame(frame)
        }
        frame()
    },
    stopRecord() { recorder!.on = false; return recorder!.frames },
    /** What the list still has to draw or to measure. */
    pending: () => [...list.querySelectorAll<HTMLElement>('[data-chat-height-pending], [data-chat-gap]')].map(e => [e.dataset.chatIndex ?? e.dataset.chatGapStart, Math.round(e.getBoundingClientRect().top - list.getBoundingClientRect().top), Math.round(e.getBoundingClientRect().height)]),
    replace(index: number, row: Row) {
        current.rows = current.rows.with(index, toMessage(row))
        commit(current)
    },
    edit(index: number, row: Row) {
        const message = toMessage(row)
        current.rows = current.rows.with(index, message)
        commit(current, false, [{ start: index, messages: [message] }])
    },
    touch() { commit(current) },
    /** The next writes go to this chat, shown or not. */
    as(id: string, streaming?: boolean) { current = chats.get(id)!; if (streaming !== undefined) host.owner.chats[[...chats.keys()].indexOf(id)].isStreaming = streaming },
    /** A real message field in the composer, focused as after a send. */
    field() {
        const box = list.querySelector<HTMLElement>('[data-zz-composer]')!, field = document.createElement('textarea')
        field.style.cssText = 'width:100%;height:44px;resize:none;overflow:hidden'; box.append(field); field.focus()
    },
    /** Notes whether a live row was ever in the page. */
    watchLive() {
        zz.sawLive = 0
        new MutationObserver(() => { if (document.querySelector('[data-native-live-reply]')) zz.sawLive ||= Math.round(performance.now()) }).observe(document.body, { subtree: true, childList: true, attributes: true, attributeFilter: ['data-native-live-reply'] })
    },
    /** The text of a live reply is prepared for `ms` before it can be drawn, as by the parser of the app. */
    prepares(ms: number) {
        host.resolver = { resolve: async () => ({ kind: 'bounded' }), resolveTransientTail: async (input: any) => {
            await new Promise(done => setTimeout(done, ms)); input.signal.throwIfAborted()
            return { kind: 'bounded', characterId: 'synthetic-character', conversationId: current.id, revision: 1, chatID: input.index, totalMessages: input.storedTotalMessages + (input.replaceTail ? 0 : 1),
                projectedChatID: 0, historyOffset: input.index, messages: [input.message], context: { transientReply: true } }
        } }
    },
    /** The reply ends and nothing of it is stored. */
    dropLive() { const state = live!; live = null; state.release() },
    /** The reply is stored where it stands, before the messages that came behind it. */
    async finishAt(index: number, height: number, kind = '', ms = 0, gap = 20) {
        const state = live!; live = null
        current.rows = current.rows.toSpliced(index, 0, toMessage({ id: state.id, height, kind, ms })); commit(current)
        await new Promise(done => setTimeout(done, gap)); state.release()
    },
    /** A reply is written in a chat that need not be the one on the screen. */
    startLiveIn(chatId: string, id: string, height: number) { const shown = current; current = chats.get(chatId)!; try { zz.startLive(id, height) } finally { current = shown } },
    /** A reply that this page itself writes into the chat, as for a plugin provider. */
    streaming(on: boolean) { host.owner.chats[host.owner.chatPage].isStreaming = on },
    beginStored(id: string, height: number, kind = '') { current.rows = [...current.rows, toMessage({ id, height, kind })]; commit(current); zz.streaming(true) },
    last(id: string, height: number, kind = '', ms = 0) { const index = current.rows.length - 1, message = toMessage({ id, height, kind, ms }); current.rows = current.rows.with(index, message); commit(current, false, [{ start: index, messages: [message] }]) },
    /** A message is really drawn again where it is, as when it is switched off or gets another candidate. Its key stays. */
    again(id: string, height: number | null = null, kind = '', ms = 0) {
        const index = current.rows.findIndex((row: any) => row.chatId === id)
        if (index < 0) return false
        const old = current.rows[index], message = { ...old, data: `${id}|${height ?? old.data.split('|')[1]}|${kind}|${ms}`, disabled: !old.disabled }
        current.rows = current.rows.with(index, message)
        commit(current, false, [{ start: index, messages: [message] }])
        return true
    },
    /** A continued reply ends: its message gets the text and the facts of the reply where it is, then the reply is let go. */
    async finishAgain(height: number, kind = '', ms = 0, gap = 20) {
        const state = live!
        live = null
        const index = current.rows.findIndex((row: any) => row.chatId === state.id), message = { ...toMessage({ id: state.id, height, kind, ms }), generationInfo: { model: 'synthetic', generationId: state.id } }
        current.rows = current.rows.with(index, message)
        commit(current, false, [{ start: index, messages: [message] }])
        await new Promise(done => setTimeout(done, gap))
        state.release()
    },
    drawnAgain: () => (window as any).zzAgain ?? { rows: 0, line: 0 },
    toggle(id: string, height: number | null) { if (height === null) extra.delete(id); else extra.set(id, height) },
    composer(height: number) { (list.querySelector('[data-zz-composer]') as HTMLElement).style.height = `${height}px` },
    switchTo(id: string) {
        const chat = chats.get(id)!
        open(chat)
        current = chat
        flushSync(() => { host.owner.chatPage = [...chats.keys()].indexOf(id); host.source = chat.source })
    },
    startLive(id: string, height: number, continued = false) {
        const state = live = { id, sequence: 1, text: '', wake: [] as (() => void)[], release: () => {}, continued }
        state.text = `${id}|${height}|${(zz as any).kind ?? ''}|0`
        const chat = current
        state.release = startNativeLiveReply({ characterId: 'synthetic-character', conversationId: chat.id, messageId: id, ...(continued ? { continuedMessageId: id } : {}),
            time: 1, deferDisplay: false, ticket: { epoch: 'zz', sequence: String(++tickets) } } as any, 'off', (async (_ticket: any, have: string | undefined, wait: number) => {
            if (have === String(state.sequence)) await new Promise<void>(done => { state.wake.push(done); setTimeout(done, Math.min(wait, 500)) })
            return { sequence: String(state.sequence), keep: 0, append: state.text, closed: false }
        }) as any)
    },
    grow(height: number) {
        if (!live) return
        live.sequence++
        live.text = `${live.id}|${height}|${(zz as any).kind ?? ''}|0`
        for (const wake of live.wake.splice(0)) wake()
    },
    async eachGrow(from: number, to: number, step: number, every: number) {
        for (let height = from; height <= to; height += step) { zz.grow(height); await new Promise(done => setTimeout(done, every)) }
    },
    /** The stored row comes first, then the reply is let go. */
    async finishLive(height: number, kind = '', ms = 0, gap = 20) {
        const state = live!
        live = null
        const message = toMessage({ id: state.id, height, kind, ms })
        const index = current.rows.findIndex((row: any) => row.chatId === state.id)
        current.rows = index < 0 ? [...current.rows, message] : current.rows.with(index, message)
        commit(current)
        await new Promise(done => setTimeout(done, gap))
        state.release()
    },
    /** Something keeps the list busy: heights that change, a reply that grows, or messages that are drawn again. */
    busy(kind: string, id = '', every = 80, step = 20) {
        zz.idle()
        if (kind === 'quiet') return
        if (kind === 'reply') zz.startLive('r', 30)
        let count = 0
        zz.timer = setInterval(() => {
            count++
            if (kind === 'reply') zz.grow(30 + count * step)
            else if (kind === 'heights') extra.set(id, 200 + (count % 2) * step)
            else if (kind === 'grows') extra.set(id, 200 + count * step)
            else commit(current)
        }, every)
    },
    idle() { clearInterval(zz.timer) },
    /** A page that is hidden: nothing is painted, so no animation frame comes. */
    hide() {
        const real = window.requestAnimationFrame, cancel = window.cancelAnimationFrame, held = new Map<number, FrameRequestCallback>()
        let count = 0
        window.requestAnimationFrame = ((f: FrameRequestCallback) => { held.set(-++count, f); return -count }) as any
        window.cancelAnimationFrame = (id: number) => { if (!held.delete(id)) cancel.call(window, id) }
        zz.show = () => new Promise(done => { window.requestAnimationFrame = real; window.cancelAnimationFrame = cancel
            real.call(window, now => { const n = held.size, t = performance.now(); for (const f of [...held.values()]) f(now); done([n, Math.round(performance.now() - t)]) }) })
    },
    show: () => 0,
    /** What a screen reader, a plugin and the search of the browser do. */
    reveal(id: string, behavior: ScrollBehavior = 'instant', block: ScrollLogicalPosition = 'center') { list.querySelector(`[data-zz-id="${id}"]`)?.scrollIntoView({ behavior, block }) },
    mounted: () => [...list.querySelectorAll<HTMLElement>('[data-zz-id]')].map(e => e.dataset.zzId),
    async jump(kind: string, index = 0, options: any = {}, limit = 8000) {
        const start = performance.now()
        const call = kind === 'to' ? host.instance.jumpTo(index, options) : kind === 'latest' ? host.instance.jumpToLatestMessage()
            : kind === 'bottom' ? host.instance.jumpToBottom() : kind === 'top' ? host.instance.jumpToTop() : host.instance.navigateMessage(kind, options.bottomInset ?? 0)
        const result = await Promise.race([call.then((value: any) => String(value), (error: any) => `error ${error}`), new Promise(done => setTimeout(() => done('hangs'), limit))])
        return { result, ms: Math.round(performance.now() - start) }
    },
    /** Commits that leave the rows as they are, every `every` ms. */
    async storm(every: number, forMs: number, change = false) {
        const start = performance.now()
        let count = 0
        while (performance.now() - start < forMs) {
            if (change) current.rows = current.rows.with(-1, { ...current.rows.at(-1), data: `${current.rows.at(-1).chatId}|${200 + (count % 5) * 60}||0` })
            commit(current)
            count++
            await new Promise(done => setTimeout(done, every))
        }
        return count
    },
}
declare global { interface Window { zz: any } }
window.zz = zz
