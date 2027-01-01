import { afterEach, expect, it, vi } from 'vitest'

vi.unmock('katex')
vi.mock('@tauri-apps/api/core', async () => (await import('../globalApi.testSupport')).tauriCoreModule())
// The registry reads no inlay; this keeps the database and stores out of the graph.
vi.mock(import('../process/files/inlays'), () => ({}))
vi.mock(import('../alert'), () => ({ alertToast: vi.fn() }))

import { invoke } from '@tauri-apps/api/core'
import { language } from '../../lang'
import { alertToast } from '../alert'
import { DeferredInlayMarkerRegistry, type InlayRenderSource } from '../process/files/inlayRenderSource'
import type { DisplayHistory, DisplayHistoryReads, DisplayHistorySource } from './displayHistory'
import { prepareDisplayNatively, renderDisplayNatively, type NativeDisplayContext, type NativeDisplayHost, type NativeDisplayRequest } from './nativeDisplayRender'

afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
})

const request: NativeDisplayRequest = {
    text: 'a\uD800',
    mode: 'normal',
    character: { assetWidth: null, chatId: 3, chaId: 'c', characterImage: null, userImage: null, sourcesThrow: false },
    hideAllImages: false,
    imageReservation: false,
    thoughtMode: 'off',
    labels: { cot: 'Thoughts', toolCalled: 'Tool {{tool}}', error: 'Error' },
    quotes: { customQuotes: false, customQuotesData: null, unformatQuotes: false, blockquoteStyling: false },
}

const image: InlayRenderSource = { url: 'blob:i', mime: 'image/png', type: 'image', name: 'i.png', size: 4, width: 640, objectUrl: false }

/** Answers start and resume with `responses` in turn and keeps every call. */
function serve(responses: unknown[]) {
    const calls: [string, Record<string, unknown>][] = []
    vi.mocked(invoke).mockImplementation(async (command, args) => {
        if (command === 'render_display_epoch') return 17
        calls.push([command, structuredClone(args as Record<string, unknown>)])
        return command === 'render_display_cancel' ? null : responses.shift()
    })
    return calls
}

function host(overrides: Partial<NativeDisplayHost> = {}): NativeDisplayHost {
    return {
        lookup: (tag, name) => tag === 'emotion' && name === 'Happy' ? { srcPaths: ['p/happy.png'], ext: 'png' } : null,
        url: async (path, image) => `url:${path}:${image}`,
        scripts: async (text) => `${text}\uDC00`,
        inlays: async (ids) => new Map(ids.map((id) => [id, id === 'i' ? image : null])),
        registry: new DeferredInlayMarkerRegistry(),
        ...overrides,
    }
}

const step = (value: unknown) => ({ session: 7, step: value })

/** A conversation whose captures are `captures` in turn, the last one from then on. A null capture is behind the screen until it is saved. */
function openHistory(captures: (DisplayHistory | null)[], settled: DisplayHistory | null = null, pass: DisplayHistorySource['pass'] = 'live') {
    const read: (DisplayHistoryReads | undefined)[] = []
    const capture = (history: DisplayHistory | null | undefined) => history ? { history, read: (reads?: DisplayHistoryReads) => { read.push(reads) } } : null
    const source: DisplayHistorySource = {
        pass, capture: () => capture(captures.length > 1 ? captures.shift() : captures[0]), settle: async () => capture(settled),
    }
    return { source, read }
}

const saved: DisplayHistory = { revision: 7, totalMessages: 4, edits: [] }
const done = (html: string) => ({ session: null, step: { kind: 'done', html, registrations: [], trim: true, styleHistory: false } })

const live = { ticket: { epoch: '48', sequence: '31' }, sequence: '9007199254740993' }
const delivered: NativeDisplayContext = {
    characterId: 'c', conversationId: 'chat', index: 3, chatId: 'tail',
    live, transient: { role: 'char', data: 'reply {{char}}', chatId: 'tail' },
    currentTime: 1_700_000_000_000, messageTimestamp: 123, history: openHistory([{ ...saved, totalMessages: 3 }], null, 'detached').source,
}
/** A saved row of the open conversation. */
const row = (history: DisplayHistorySource): NativeDisplayContext => ({ characterId: 'c', conversationId: 'chat', index: 3, chatId: 'row', history })

it.each([false, true])('keeps the delivered raw reply off the wire across preparation, rendering and translation (replaceTail %s)', async (replaceTail) => {
    const delivery = replaceTail ? { ...delivered, history: openHistory([saved]).source, live: { ...live, replaceTail: true as const } } : delivered
    const raw = delivered.transient!.data
    const calls = serve([
        { text: { u: [0x61, 0xd800] }, reads: ['counter'], untracked: false },
        step({ kind: 'scripts', text: raw }), done('ok'),
        step({ kind: 'scripts', text: 'translated' }), done('ok'),
    ])
    expect(await prepareDisplayNatively(delivery)).toEqual({ text: 'a\uD800', reads: ['counter'], untracked: false })
    for (const text of [raw, 'translated']) {
        await renderDisplayNatively({ ...request, context: delivery, text }, host({ scripts: async value => value }))
    }
    const context = { characterId: 'c', conversationId: 'chat', revision: 7, totalMessages: replaceTail ? 4 : 3, index: 3, chatId: 'tail',
        live: replaceTail ? { ...live, replaceTail: true } : live, nativeHistory: { edits: [] } }
    expect(calls[0]).toMatchObject(['render_display_prepare', { request: {
        epoch: 17, context, host: { currentTime: delivered.currentTime, messageTime: { timestamp: 123 } },
    } }])
    expect(calls[1][1].request).toMatchObject({ context })
    expect(calls[1][1].request).not.toHaveProperty('text')
    expect(calls[2][1].reply).toEqual({ kind: 'scripts' })
    expect(calls[3][1].request).toMatchObject({ context, text: 'translated' })
    expect(calls[4][1].reply).toEqual({ kind: 'scripts', text: 'translated' })
    expect(JSON.stringify(calls)).not.toContain(raw)
})

it('cancels superseded deliveries before either parser fallback', async () => {
    const stale = { declined: 'display-live' }
    const calls = serve([stale, step({ kind: 'scripts', text: 'first' }), stale])
    await expect(prepareDisplayNatively(delivered)).rejects.toMatchObject({ name: 'AbortError' })
    await expect(renderDisplayNatively({ ...request, context: delivered }, host())).rejects.toMatchObject({ name: 'AbortError' })
    expect(calls.at(-1)).toEqual(['render_display_cancel', { session: 7 }])
})

it('answers each request in the wire form and registers the inlays the HTML holds', async () => {
    const error = vi.spyOn(console, 'error').mockImplementation(() => {})
    const calls = serve([
        step({ kind: 'assetLookups', pass: 0, lookups: [{ tag: 'emotion', name: 'Happy' }, { tag: 'img', name: { u: [0x61, 0xd800] } }] }),
        step({ kind: 'assetUrls', pass: 0, requests: [{ path: 'p/happy.png', image: true }, { path: 'p/b.mp3', image: false }] }),
        step({ kind: 'scripts', text: 'first' }),
        step({ kind: 'inlays', ids: ['i', 'gone'] }),
        step({ kind: 'math', tex: ['x^2', '\\frac{'] }),
        step({ kind: 'highlights', blocks: [{ language: 'javascript', code: 'let x = 1' }, { language: 'none', code: 'x' }] }),
        { session: null, step: { kind: 'done', html: { u: [0x3c, 0x70, 0x3e, 0xd800] }, registrations: [{ slot: 0, id: 'i' }], trim: true, styleHistory: false } },
    ])
    const registry = new DeferredInlayMarkerRegistry()
    const result = await renderDisplayNatively(request, host({ registry }))

    expect(result).toEqual({ kind: 'done', html: '<p>\uD800', trim: true, styleHistory: false })
    expect(calls[0][0]).toBe('render_display_start')
    expect(calls[0][1].request).toMatchObject({ epoch: 17, text: { u: [0x61, 0xd800] }, firstSlot: 0, character: { chaId: 'c', chatId: 3 } })
    const replies = calls.slice(1).map(([command, args]) => (expect(command).toBe('render_display_resume'), expect(args.session).toBe(7), args.reply))
    expect(replies.slice(0, 4)).toEqual([
        { kind: 'assetLookups', found: [{ srcPaths: ['p/happy.png'], ext: 'png' }, null] },
        { kind: 'assetUrls', urls: ['url:p/happy.png:true', 'url:p/b.mp3:false'] },
        { kind: 'scripts', text: { u: [...'first'].map((unit) => unit.charCodeAt(0)).concat(0xdc00) } },
        { kind: 'inlays', inlays: [{ id: 'i', type: 'image', mime: 'image/png', width: 640, height: null }] },
    ])
    expect(replies[4]).toMatchObject({ kind: 'math', values: [expect.stringContaining('<math'), null] })
    expect(error).toHaveBeenCalledWith('KaTeX render error:', expect.anything())
    expect(replies[5]).toMatchObject({ kind: 'highlights', values: [expect.stringContaining('hljs-keyword'), null] })
    expect(calls).toHaveLength(7)
    expect(registry.seal('0')).toMatchObject({ id: 'i', type: 'image' })
})

it('hands back the script result after a decline and drops the session', async () => {
    const calls = serve([step({ kind: 'scripts', text: 'first' }), { declined: 'markdown-x' }])
    const result = await renderDisplayNatively(request, host())
    expect(result).toEqual({ kind: 'declined', reason: 'markdown-x', scripted: { firstParsed: 'first', data: 'first\uDC00' } })
    expect(calls.at(-1)).toEqual(['render_display_cancel', { session: 7 }])
})

it('declines without a script result when the render cannot start', async () => {
    serve([{ failed: 'budget' }])
    expect(await renderDisplayNatively(request, host())).toEqual({ kind: 'declined', reason: 'budget', scripted: null })
    vi.mocked(invoke).mockRejectedValueOnce(new Error('ipc'))
    expect(await renderDisplayNatively(request, host())).toEqual({ kind: 'declined', reason: 'invoke', scripted: null })
})

it('stops at an abort between requests and drops the session', async () => {
    const controller = new AbortController()
    const calls = serve([step({ kind: 'assetUrls', pass: 0, requests: [{ path: 'p', image: false }] })])
    const url = async () => (controller.abort(), 'u')
    await expect(renderDisplayNatively(request, host({ url, signal: controller.signal }))).rejects.toThrow()
    expect(calls.map(([command]) => command)).toEqual(['render_display_start', 'render_display_cancel'])
})

it('ends a pass at an abort while a listener still runs in it', async () => {
    const controller = new AbortController()
    let answer!: (response: unknown) => void
    const calls = serve([step({ kind: 'scripts', text: 'first' }), new Promise(resolve => { answer = resolve })])
    const rendered = renderDisplayNatively({ ...request, context: row(openHistory([saved], null, 'ordered').source) }, host({
        signal: controller.signal,
        scripts: async (_text, run) => {
            await run!({ live: true, scripts: { regexExcluded: false, displayRecovery: false, pluginEditDisplay: 0 },
                commit() {}, avatar: async () => '', plugin: async text => ({ text, variables: [] }) })
            return ''
        },
    }))
    await vi.waitFor(() => expect(calls.map(([command]) => command)).toEqual(['render_display_start', 'render_display_resume']))
    controller.abort()
    expect(calls.at(-1)).toEqual(['render_display_cancel', { session: 7 }])
    answer({ failed: 'cancelled' })
    await expect(rendered).rejects.toMatchObject({ name: 'AbortError' })
    expect(calls).toHaveLength(3)
})

it('declines when the slots are not the ones the registry hands out, and registers none of them', async () => {
    const registry = new DeferredInlayMarkerRegistry()
    serve([
        step({ kind: 'inlays', ids: ['i'] }),
        { session: null, step: { kind: 'done', html: 'x', registrations: [{ slot: 0, id: 'i' }], trim: true, styleHistory: false } },
    ])
    const inlays = async () => (registry.register('other', image), new Map([['i', image]]))
    const result = await renderDisplayNatively(request, host({ registry, inlays }))
    expect(result).toEqual({ kind: 'declined', reason: 'display-slots', scripted: null })
    expect(registry.seal('1')).toBeUndefined()

    // A registration without an inlay or out of order declines before the registry takes the ones before it.
    for (const registrations of [[{ slot: 0, id: 'i' }, { slot: 1, id: 'gone' }], [{ slot: 0, id: 'i' }, { slot: 2, id: 'i' }]]) {
        const fresh = new DeferredInlayMarkerRegistry()
        serve([
            step({ kind: 'inlays', ids: ['i', 'gone'] }),
            { session: null, step: { kind: 'done', html: 'x', registrations, trim: true, styleHistory: false } },
        ])
        expect(await renderDisplayNatively(request, host({ registry: fresh }))).toEqual({ kind: 'declined', reason: 'display-slots', scripted: null })
        expect(fresh.nextSlot).toBe(0)
    }
})

const edits = [{ start: 1, deleteCount: 1, messages: [{ role: 'user', data: 'not saved', chatId: 'edited' }] }] satisfies DisplayHistory['edits']

it('sends the rows that are not saved with the request and records what the pass read', async () => {
    const { source, read } = openHistory([{ ...saved, edits, lease: 'pinned' }])
    const calls = serve([{ text: 'whole', reads: [], untracked: false, history: { all: true } }])
    expect(await prepareDisplayNatively(row(source), undefined, undefined, { text: '{{history}}', markup: true })).toMatchObject({ text: 'whole' })
    expect(calls[0][1].request).toMatchObject({
        text: '{{history}}', markup: true, context: { revision: 7, totalMessages: 4, nativeHistory: { edits, lease: 'pinned' } },
    })
    expect(read).toEqual([{ all: true }])
})

it('reads a detached reply after the messages before the one it takes the place of', async () => {
    const context = { ...row(openHistory([{ ...saved, edits }], null, 'detached').source), transient: { role: 'char' as const, data: 'streamed' } }
    const calls = serve([done('ok')])
    await renderDisplayNatively({ ...request, context }, host())
    expect(calls[0][1].request).toMatchObject({ context: {
        totalMessages: 3, nativeHistory: { edits: [...edits, { start: 3, deleteCount: 1, messages: [] }] },
    } })
})

it.each([
    ['a new', false, { totalMessages: 5, edit: { start: 2, deleteCount: 0 } }],
    ['a continued', true, { totalMessages: 4, edit: { start: 2, deleteCount: 1 } }],
] as const)('reads %s reply that stored messages follow as a message at its place', async (_name, replaces, { totalMessages, edit }) => {
    const reply = { role: 'char' as const, data: 'streamed', chatId: 'reply' }
    const { source } = openHistory([{ ...saved, edits }, { ...saved, edits }, { ...saved, revision: 8 }], null, 'ordered')
    const context: NativeDisplayContext = { ...row(source), index: 2, chatId: 'reply', transient: reply, followedReply: { replaces } }
    const placed = { ...edit, messages: [reply] }
    const calls = serve([{ text: 'prepared', reads: [], untracked: false }, step({ kind: 'scripts', text: 'streamed' }), scriptStep(finished), done('ok')])
    await prepareDisplayNatively(context, undefined, undefined, { text: reply.data, markup: false })
    await renderDisplayNatively({ ...request, context }, host({ scripts: scripted(true) }))
    for (const call of calls.slice(0, 2)) {
        expect(call[1].request).toMatchObject({ context: {
            index: 2, chatId: 'reply', transient: undefined, totalMessages, nativeHistory: { edits: [...edits, placed] },
        } })
    }
    expect(calls[2][1].reply).toMatchObject({ kind: 'runScripts', history: { revision: 8, totalMessages, edits: [placed] } })
})

it.each(['display-stale', 'display-memory'])('asks again over the current messages when the app core answers %s before the scripts ran', async (reason) => {
    vi.useFakeTimers()
    const { source } = openHistory([saved, { ...saved, revision: 8, edits }])
    const calls = serve([{ declined: reason }, done('<p>row</p>')])
    const rendered = renderDisplayNatively({ ...request, context: row(source) }, host())
    await vi.runAllTimersAsync()
    expect(await rendered).toMatchObject({ kind: 'done', html: '<p>row</p>' })
    expect(calls.map(([, args]) => (args.request as { context: object }).context)).toMatchObject([
        { revision: 7, nativeHistory: { edits: [] } }, { revision: 8, nativeHistory: { edits } },
    ])
})

it('stops asking after a while, and renders the row again after any change', async () => {
    vi.useFakeTimers()
    const { source, read } = openHistory([saved])
    const calls = serve(Array.from({ length: 50 }, () => ({ declined: 'display-stale' })))
    const rendered = renderDisplayNatively({ ...request, context: row(source) }, host())
    await vi.runAllTimersAsync()
    expect(await rendered).toEqual({ kind: 'declined', reason: 'display-stale', scripted: null })
    expect(calls.length).toBeLessThan(20)
    expect(read).toEqual([{ all: true }])
})

it.each([
    ['display-memory', { declined: 'display-memory' }, (context: NativeDisplayContext) => renderDisplayNatively({ ...request, context }, host())],
    ['budget', { failed: 'budget' }, (context: NativeDisplayContext) => renderDisplayNatively({ ...request, context }, host())],
    ['prepared', { failed: 'budget' }, (context: NativeDisplayContext) => prepareDisplayNatively(context, undefined, undefined, { text: '{{user}}', markup: false })],
])('tells once for a conversation that rows without room are shown as they are stored: %s', async (conversationId, answer, show) => {
    vi.useFakeTimers()
    vi.mocked(alertToast).mockClear()
    serve(Array.from({ length: 50 }, () => answer))
    const shown = Promise.all([0, 1].map(() => show({ ...row(openHistory([saved]).source), conversationId })))
    await vi.runAllTimersAsync()
    await vi.waitFor(() => expect(alertToast).toHaveBeenCalledExactlyOnceWith(language.risuNest.displayScriptsLeftOut))
    for (const result of await shown) expect(result && 'kind' in result ? result.kind : result).toBe(conversationId === 'prepared' ? null : 'declined')
    expect(alertToast).toHaveBeenCalledTimes(1)
})

it('says nothing about a row that the conversation left behind', async () => {
    vi.useFakeTimers()
    vi.mocked(alertToast).mockClear()
    const context = { ...row(openHistory([saved]).source), conversationId: 'silent' }
    const calls = serve(Array.from({ length: 50 }, () => ({ declined: 'display-stale' })))
    const stale = renderDisplayNatively({ ...request, context }, host())
    await vi.runAllTimersAsync()
    expect(await stale).toMatchObject({ kind: 'declined', reason: 'display-stale' })
    expect(calls.length).toBeGreaterThan(1)
    expect(alertToast).not.toHaveBeenCalled()
})

it('tells that a row lost its scripts when they ran out of room after a page script ran', async () => {
    vi.mocked(alertToast).mockClear()
    serve([
        step({ kind: 'scripts', text: 'row' }), step({ kind: 'scriptStep', value: { kind: 'plugin', text: 'row' } }), { failed: 'budget' },
    ])
    const context = { ...row(openHistory([saved]).source), conversationId: 'started' }
    expect(await renderDisplayNatively({ ...request, context }, host({ scripts: scripted(true) }))).toMatchObject({ kind: 'declined', reason: 'budget' })
    expect(alertToast).toHaveBeenCalledExactlyOnceWith(language.risuNest.displayScriptsLeftOut)
})

it('waits for the save before it asks, and declines when the conversation closed meanwhile', async () => {
    const calls = serve([done('ok')])
    const behind = openHistory([null], { ...saved, revision: 9 })
    expect(await renderDisplayNatively({ ...request, context: row(behind.source) }, host())).toMatchObject({ kind: 'done' })
    expect(calls[0][1].request).toMatchObject({ context: { revision: 9 } })
    expect(await renderDisplayNatively({ ...request, context: row(openHistory([null]).source) }, host()))
        .toEqual({ kind: 'declined', reason: 'display-unsaved', scripted: null })
    expect(calls).toHaveLength(1)
})

/** The page's side of the scripts: one plugin hook that adds `!`. */
const scripted = (live: boolean, commit = vi.fn()): NativeDisplayHost['scripts'] => async (text, run) =>
    (await run!({
        live, scripts: { regexExcluded: false, displayRecovery: false, pluginEditDisplay: 1 }, requestedAt: 5, commit,
        avatar: async () => { throw new Error('no image') }, plugin: async (value) => ({ text: value + '!', variables: [['mood', null]] }),
    }))?.text ?? text
const scriptStep = (value: unknown) => step({ kind: 'scriptStep', value })
const finished = { kind: 'done', text: 'rendered', edits: [], emotions: [], reads: [], untracked: false, history: { rows: [[1, 2]] } }

it('consumes native inline pictures with their script reads and keeps the scripted fallback on a later decline', async () => {
    const { source, read } = openHistory([saved])
    const image = '<img src="data:image/png;base64,AAAA">'
    const first = step({ kind: 'scripts', text: 'first' })
    const render = () => renderDisplayNatively({ ...request, context: row(source) }, host({ scripts: scripted(true) }))
    const calls = serve([first, { response: done(image), script: { ...finished, text: undefined } }])
    expect(await render()).toMatchObject({ kind: 'done', html: image })
    expect(read).toEqual([finished.history])
    expect(calls[1][1].reply).toMatchObject({ kind: 'runScripts', inlineImages: true })
    expect(calls).toHaveLength(2)

    const fallback = { kind: 'declined', reason: 'budget', scripted: { firstParsed: 'first', data: image } }
    const script = { ...finished, text: image }
    serve([first, { script, response: { failed: 'budget' } }])
    expect(await render()).toEqual(fallback)
    const mixed = serve([first, { response: step({ kind: 'assetUrls', requests: [{ path: 'a', image: true }] }), script }, { failed: 'budget' }])
    expect(await render()).toEqual(fallback)
    expect(mixed[2][1].reply).toEqual({ kind: 'assetUrls', urls: ['url:a:true'] })
})

it('runs the scripts over the messages of their turn and answers the steps of the page', async () => {
    const { source, read } = openHistory([saved, { ...saved, revision: 8, edits }])
    const commit = vi.fn()
    const calls = serve([
        step({ kind: 'scripts', text: 'first' }), scriptStep({ kind: 'avatar', avatar: 'persona' }),
        scriptStep({ kind: 'plugin', text: 'first', variables: [{ name: 'mood', value: 'calm' }] }), scriptStep(finished), done('ok'),
    ])
    expect(await renderDisplayNatively({ ...request, context: row(source) }, host({ scripts: scripted(true, commit) }))).toMatchObject({ kind: 'done' })
    expect(calls.slice(1).map(([, args]) => args.reply)).toEqual([
        expect.objectContaining({ kind: 'runScripts', live: true, requestedAt: 5, history: { revision: 8, totalMessages: 4, edits } }),
        { kind: 'scriptReply', value: { kind: 'avatar', error: 'no image' } },
        { kind: 'scriptReply', value: { kind: 'plugin', text: 'first!', variables: [['mood', null]] } },
        { kind: 'scripts', text: 'rendered' },
    ])
    expect(commit.mock.calls).toEqual([[[{ name: 'mood', value: 'calm' }]]])
    expect(read).toEqual([{ rows: [[1, 2]] }])
})

it('asks for the whole row again when the scripts decline before a page script ran, and never after one ran', async () => {
    vi.useFakeTimers()
    const plugin = scriptStep({ kind: 'plugin', text: 'first' })
    const calls = serve([
        step({ kind: 'scripts', text: 'first' }), { declined: 'display-stale' },
        step({ kind: 'scripts', text: 'first' }), plugin, { declined: 'display-stale' },
    ])
    const { source, read } = openHistory([saved])
    const rendered = renderDisplayNatively({ ...request, context: row(source) }, host({ scripts: scripted(true) }))
    await vi.runAllTimersAsync()
    // The input of the hooks is shown, since a hook that ran must not run again.
    expect(await rendered).toEqual({ kind: 'declined', reason: 'display-stale', scripted: { firstParsed: 'first', data: 'first' } })
    expect(calls.filter(([command]) => command === 'render_display_start')).toHaveLength(2)
    expect(read).toEqual([{ all: true }])
})

it('shows a row without the styles that the app core could not read', async () => {
    const { source, read } = openHistory([saved])
    serve([{ session: 7, step: { ...done('<p>row</p>').step, styleHistory: true } }, { declined: 'display-stale' }])
    const result = await renderDisplayNatively({ ...request, context: row(source) }, host())
    if (result.kind !== 'done') throw new Error('Expected a rendered row')
    expect(await result.styles!.resolve(['aa', 'bb'], true)).toMatchObject({ styles: [{ fallback: '' }, { fallback: '' }] })
    expect(read).toEqual([{ all: true }])
})
