// @vitest-environment jsdom

import { beforeEach, expect, it, vi } from 'vitest'
import { flushSync, mount, unmount } from 'svelte'
import { toStore, writable } from 'svelte/store'

const selection = vi.hoisted(() => {
    const selected = { chaId: 'route-character', image: '', chatPage: 0, chats: [{ id: 'route-chat' }] }
    // The open conversation, and the revision whose records match the screen.
    const session = { isActive: true, characterId: 'route-character', conversationId: 'route-chat', storeRevision: 1, totalMessages: 1, contentVersion: 0, persistedVersion: 0 }
    return { selected, session, revision: 1 as number | null, current: selected as typeof selected | undefined, runtime: 'tauri' as 'tauri' | 'web' }
})

vi.mock('localforage', async () => (await import('src/ts/plugins/localforage.testSupport')).localforageModule(new Map()))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() => ({ runtime: selection.runtime, os: 'windows' })))
vi.mock('@tauri-apps/api/core', async () => (await import('../globalApi.testSupport')).tauriCoreModule())
vi.mock('@tauri-apps/api/webviewWindow', async () => (await import('../globalApi.testSupport')).webviewWindowModule())
vi.mock('../process/index.svelte', () => import('../process/generationState'))
vi.mock('../process/request/request', () => ({ requestChatData: vi.fn() }))

vi.mock(import('../storage/database.svelte'), () => ({
    appVer: '1.0.0',
    getCurrentCharacter: () => selection.current,
    getEffectivePresetId: () => undefined,
    getDatabase: () => ({}),
} as unknown as typeof import('../storage/database.svelte')))

vi.mock(import('../globalApi.svelte'), () => ({
    aiWatermarkingLawApplies: () => false,
    getFileSrc: async (path: string) => `resolved:${path}`,
    getFileImageSource: async () => null,
}))

vi.mock(import('../stores.svelte'), async () => ({
    DBState: {
        db: (await import('./nativeDisplayRoute.testSupport.svelte')).reactiveCopy({
            assetWidth: -1,
            hideAllImages: false,
            legacyMediaFindings: false,
            assetMaxDifference: 1,
            customQuotes: false,
            customQuotesData: null,
            unformatQuotes: false,
            blockquoteStyling: false,
            characters: [],
            globalChatVariables: {},
            templateDefaultVariables: '',
        }),
    },
    selIdState: { selId: -1 },
    alertStore: writable({ type: 'none', msg: '' }),
    selectedCharID: writable(-1),
    CurrentTriggerIdStore: writable(null),
} as unknown as typeof import('../stores.svelte')))

vi.mock(import('../process/modules'), () => ({
    getModuleAssets: () => [],
    getModuleLorebooks: () => [],
    getModules: () => [],
}))

vi.mock(import('../storage/persistentDataRuntime.svelte'), async (original) => ({
    ...await original(),
    flushPendingDataLocallyForCheckpoint: async () => { selection.revision = ++selection.session.storeRevision; return true },
    peekActiveConversationSession: () => selection.session as never,
    peekDisplayRecordRevision: () => selection.revision,
    peekSelectedConversationAuthority: () => null,
}))

vi.mock(import('../process/scripts'), () => ({
    processScriptFull: vi.fn(async (_char: unknown, data: string) => ({ data: data.replace('first', '**scripted**'), emoChanged: false })),
} as unknown as typeof import('../process/scripts')))

import { invoke } from '@tauri-apps/api/core'
import ChatBody from '../../lib/ChatScreens/ChatBody.svelte'
import { language } from 'src/lang'
import { alertStore, DBState, selIdState } from '../stores.svelte'
import { createCbsHistoryAccess } from '../cbsHistoryAccess'
import { reactiveCopy } from './nativeDisplayRoute.testSupport.svelte'
import type { BoundedLiveChatParserProjection } from '../selectedConversationLiveParserProjection'
import { pinnedDisplayHistory } from './displayHistory'
import { ParseMarkdown, prepareNativeDisplaySource, resetAssetsCache, type PreparedDisplayStyles, type simpleCharacterArgument } from './parser.svelte'
import * as native from './parser.svelte.native'
import { DeferredInlayMarkerRegistry } from '../process/files/inlayRenderSource'
import { processScriptFull } from '../process/scripts'
import { pluginV2 } from '../plugins/plugins.svelte'
import { DisplayReadRecord } from '../process/scriptVariableReads'
import { createLocalDeviceMarkers } from '../storage/deviceMarkers'
import { loadDeviceSettings } from '../storage/deviceSettings'

const character: simpleCharacterArgument = { type: 'simple', chaId: 'route-character', customscript: [], additionalAssets: [], emotionImages: [] }

function respond(answer: (command: string) => unknown) {
    vi.mocked(invoke).mockImplementation(async command => command === 'render_display_epoch' ? 17 : answer(command))
}

/** Answers start and resume with `responses` in turn. */
function serve(responses: unknown[]) {
    respond(command => command === 'render_display_cancel' ? null : responses.shift())
}

const commands = () => vi.mocked(invoke).mock.calls.map(([command]) => command)

/** The character part of the last request that started a render. */
const startedCharacter = () => (vi.mocked(invoke).mock.calls.filter(([command]) => command === 'render_display_start').at(-1)?.[1] as
    { request: { character: { sourcesThrow: boolean } } }).request.character

beforeEach(() => {
    selection.runtime = 'tauri'
    localStorage.clear()
    loadDeviceSettings(createLocalDeviceMarkers(localStorage))
    vi.mocked(invoke).mockReset()
    vi.mocked(processScriptFull).mockClear()
    selection.current = selection.selected
})

const stylePage = (html: string) => ({ session: null, step: {
    kind: 'done', html, registrations: [], trim: true, styleHistory: true,
} })

it('batches only sanitized style elements and evaluates duplicate CBS in order', async () => {
    const dynamic = '.row{order:{{randint::1::2}}}'
    const payloads = ['p{content:"</STYLE><img src=x>"}', dynamic, '.bad{'].map(text => Buffer.from(text).toString('hex'))
    const tag = (payload: string) => `<risu-style>${payload}</risu-style>`
    const page = stylePage(`<script>${tag('aa')}</script><p title="${tag('bb')}">x</p>`
        + [0, 1, 2, 1].map(index => tag(payloads[index])).join(''))
    const random = vi.spyOn(Math, 'random')
    try {
        respond(command => {
            if (command === 'render_display_start') return page
            random.mockReturnValueOnce(0).mockReturnValueOnce(0.9)
            return [{ css: '.chattext p{content:"</STYLE><img src=x>";}' }, { decoded: dynamic }, { fallback: 'CSS ERROR: <b>bad</b>' }]
        })
        const html = await ParseMarkdown('first', character, 'normal', 0, {}, { returnCSSError: true })
        expect(vi.mocked(invoke).mock.calls.filter(([name]) => name === 'render_display_styles'))
            .toEqual([['render_display_styles', { payloads, returnCssError: true }]])
        expect(html).toContain('<style>.chattext p{content:"<\\/STYLE><img src=x>";}</style>')
        expect(html).toContain('<style>.chattext .x-risu-row{order:1;}</style>CSS ERROR: &lt;b&gt;bad&lt;/b&gt;'
            + '<style>.chattext .x-risu-row{order:2;}</style>')
    } finally {
        random.mockRestore()
    }
})

it('preserves distinct native styles and variable reads for repeated surviving elements', async () => {
    const payload = Buffer.from('.row{order:{{getvar::order}}}').toString('hex')
    const tag = `<risu-style>${payload}</risu-style>`
    const page = stylePage(`<script>${tag}</script>${tag}${tag}`)
    const reads = new DisplayReadRecord()
    serve([{ ...page, session: 9 }, {
        styles: [1, 2].map(order => ({ css: `.chattext .x-risu-row{order:${order};}` })),
        reads: ['order'], untracked: false,
    }])
    const html = await ParseMarkdown('first', character, 'normal', 0, {}, { variableReads: reads })
    expect(html).toBe('<style>.chattext .x-risu-row{order:1;}</style><style>.chattext .x-risu-row{order:2;}</style>')
    expect(reads.keys.has('order')).toBe(true)
    expect(vi.mocked(invoke)).toHaveBeenCalledWith('render_display_styles',
        expect.objectContaining({ session: 9, payloads: [payload, payload] }))
})

it('waits for the native style batch when ChatBody trims mixed-case markup after rendering', async () => {
    const page = stylePage('<p>row</p><RISU-STYLE>' + Buffer.from('.box{color:red}').toString('hex') + '</RISU-STYLE>')
    page.step.trim = false
    let resolveStyles: () => void
    const styles = new Promise(resolve => { resolveStyles = () => resolve([{ css: '.chattext .x-risu-box{color:red;}' }]) })
    respond(command => command === 'render_display_start' ? page : styles)
    const target = document.createElement('div')
    const mounted = mount(ChatBody, { target, props: {
        msgDisplay: 'first', role: 'char', bodyRoot: target, modelShortName: '', translated: false, translating: false, retranslate: false,
    } })
    try {
        await vi.waitFor(() => expect(commands()).toContain('render_display_styles'))
        expect(target.querySelector('p')).toBeNull()
        resolveStyles()
        await vi.waitFor(() => expect(target.querySelector('p')?.textContent).toBe('row'))
        expect(target.querySelector('style')?.textContent).toBe('.chattext .x-risu-box{color:red;}')
    } finally {
        resolveStyles()
        await unmount(mounted)
    }
})

it('uses the existing script result if native style processing is unavailable and honors cancellation', async () => {
    const page = stylePage('<b>scripted</b><risu-style>' + Buffer.from('.box{color:red}').toString('hex') + '</risu-style>')
    const controller = new AbortController()
    respond(command => {
        if (command === 'render_display_start') return { session: 4, step: { kind: 'scripts', text: 'first' } }
        if (command === 'render_display_resume') return page
        throw new Error('command unavailable')
    })
    expect(await ParseMarkdown('first', character)).toBe('<b>scripted</b><style>.chattext .x-risu-box{color:red;}</style>')
    expect(vi.mocked(processScriptFull).mock.calls.map(([, data]) => data)).toEqual(['first'])
    respond(command => {
        if (command === 'render_display_start') return page
        controller.abort()
        return null
    })
    await expect(ParseMarkdown('first', character, 'normal', 0, {}, { signal: controller.signal }))
        .rejects.toMatchObject({ name: 'AbortError' })
})

it('renders without a native command on the web', async () => {
    selection.runtime = 'web'
    serve([])
    expect(await ParseMarkdown('first', character, 'normal', 0)).toContain('<strong>scripted</strong>')
    expect(commands()).toEqual([])
})

it('uses the edited asset before scripts once an edited character is saved', async () => {
    const text = '{{img::portrait}}'
    const original = DBState.db.characters
    const selectedIndex = selIdState.selId
    try {
        DBState.db.characters = [{
            ...selection.selected, type: 'character', customscript: [], emotionImages: [],
            additionalAssets: [['portrait', 'old.png', 'png']],
            chats: [{ id: 'route-chat', message: [{ chatId: 'row', role: 'char', data: text }] }],
        } as unknown as import('../storage/database.svelte').character]
        selIdState.selId = 0
        const char = DBState.db.characters[0]
        if (char.type !== 'character') throw new Error('Expected a selected character')
        selection.current = char as typeof selection.selected
        flushSync()
        resetAssetsCache(char.additionalAssets!, char.emotionImages, [], `${selIdState.selId}:${char.chaId}`)
        const render = async () => {
            serve([
                { session: 4, step: { kind: 'assetLookups', pass: 0, lookups: [{ tag: 'img', name: 'portrait' }] } },
                { session: 4, step: { kind: 'scripts', text: 'portrait' } },
                { session: null, step: { kind: 'done', html: '<p>portrait</p>', registrations: [], trim: true, styleHistory: false } },
            ])
            await ParseMarkdown(text, char, 'normal', 0)
            const calls = vi.mocked(invoke).mock.calls
            return {
                start: calls.findLast(([command]) => command === 'render_display_start')?.[1],
                assets: calls.filter(([command]) => command === 'render_display_resume').at(-2)?.[1],
            }
        }
        const clean = await render()
        expect(clean.start).toMatchObject({ request: { context: { conversationId: 'route-chat' } } })
        expect(clean.assets).toMatchObject({ reply: { found: [{ srcPaths: ['old.png'] }] } })
        char.additionalAssets![0][1] = 'edited.png'
        selection.revision = null
        const dirty = await render()
        expect(dirty.start).toMatchObject({ request: { context: { revision: 2 } } })
        expect(dirty.assets).toMatchObject({ reply: { found: [{ srcPaths: ['edited.png'] }] } })
    } finally {
        selection.revision = selection.session.storeRevision = 1
        selection.current = selection.selected
        DBState.db.characters = original
        selIdState.selId = selectedIndex
        flushSync()
    }
})

it('sanitizes the HTML the app core renders, and returns it as it is for notrim', async () => {
    const done = (trim: boolean) => ({ session: null, step: {
        kind: 'done', html: '<p>native</p><img src="x" onerror="alert(1)">', registrations: [], trim, styleHistory: false } })
    serve([{ session: 4, step: { kind: 'scripts', text: 'first' } }, done(true)])
    const html = await ParseMarkdown('first', character, 'normal', 0)
    expect(html).toContain('<p>native</p>')
    expect(html).not.toContain('onerror')
    expect(vi.mocked(processScriptFull).mock.calls.map(([, data]) => data)).toEqual(['first'])

    serve([done(false)])
    expect(await ParseMarkdown('first', character, 'notrim', 0)).toBe('<p>native</p><img src="x" onerror="alert(1)">')
})

it('goes on in TS from the script result after a decline, without running the scripts again', async () => {
    selection.runtime = 'web'
    serve([])
    const expected = await ParseMarkdown('first', character, 'normal', 0)
    vi.mocked(processScriptFull).mockClear()
    selection.runtime = 'tauri'
    serve([{ session: 4, step: { kind: 'scripts', text: 'first' } }, { declined: 'markdown-x' }])
    expect(await ParseMarkdown('first', character, 'normal', 0)).toBe(expected)
    expect(vi.mocked(processScriptFull)).toHaveBeenCalledTimes(1)
    expect(commands().filter(command => command !== 'render_display_epoch')).toEqual(['render_display_start', 'render_display_resume', 'render_display_cancel'])

    vi.mocked(processScriptFull).mockClear()
    serve([{ declined: 'markdown-x' }])
    expect(await ParseMarkdown('first', character, 'normal', 0)).toBe(expected)
    expect(vi.mocked(processScriptFull)).toHaveBeenCalledTimes(1)
})

/** The last of eight messages, of which the page holds only this one. */
function lastRow(data: string) {
    const message = { role: 'char' as const, data, chatId: 'row' }
    const chat = { id: 'route-chat', message: [message], fmIndex: -1 }
    const owner = { ...selection.selected, type: 'character', name: 'Synthetic', chats: [chat], customscript: [], additionalAssets: [], emotionImages: [], globalLore: [] }
    const prepareHistory = vi.fn(async () => { throw new Error('The page must not read the other messages') })
    const projection = {
        kind: 'bounded', characterId: owner.chaId, conversationId: chat.id, revision: 1, totalMessages: 8, chatID: 7, projectedChatID: 0,
        historyOffset: 7, messages: [message],
        context: { presetRegex: [], moduleRegexScripts: [], moduleAssets: [], dynamicAssets: false, dynamicAssetsEditDisplay: false, parserContext: {
            database: { characters: [owner], globalChatVariables: {} }, character: owner, selectedCharID: 0, userName: 'User', personaPrompt: '',
            modules: [], moduleLorebooks: [], chatVariables: { mood: 'calm' }, globalChatVariables: {}, currentTime: 1, historyOffset: 7,
            historyAccess: createCbsHistoryAccess({ length: 8, rows: new Map([[7, message]]) }), prepareHistory,
            displayHistory: pinnedDisplayHistory({ revision: 1, totalMessages: 8, edits: [] }),
        } },
    } as unknown as BoundedLiveChatParserProjection
    return { owner, projection, prepareHistory }
}

it('shows a row the app core declines over the messages the page holds, without the scripts', async () => {
    const source = 'first {{lastmessageid}}<style>p{color:red}</style><style>.whole{content:"{{history}}"}</style>'
    const { owner, projection, prepareHistory } = lastRow(source)
    const rendered = () => ParseMarkdown(source, owner as never, 'normal', 7, { chatRole: 'char' }, {
        scriptContext: projection.context, parserProjection: projection, projectedChatID: 0, returnCSSError: false,
    })
    serve([{ declined: 'markdown-x' }])
    const html = await rendered()
    expect(html).toContain('first')
    expect(html).toContain('.chattext p{color:red;}')
    expect(html).not.toContain('whole')
    expect(vi.mocked(processScriptFull)).not.toHaveBeenCalled()

    // From the scripts on, the page goes on with what they made.
    serve([{ session: 4, step: { kind: 'scripts', text: 'first' } }, { declined: 'markdown-x' }])
    expect(await rendered()).toContain('<strong>scripted</strong>')
    expect(vi.mocked(processScriptFull)).toHaveBeenCalledOnce()
    expect(prepareHistory).not.toHaveBeenCalled()
})

it('shows a text that no script touches without waiting for the save of its row', async () => {
    const { owner, projection } = lastRow('first')
    const { parserContext } = projection.context
    const { displayHistory } = parserContext
    const rendered = () => ParseMarkdown('first', owner as never, 'normal', 7, { chatRole: 'char' }, {
        scriptContext: projection.context, parserProjection: projection, projectedChatID: 0, returnCSSError: false,
    })
    parserContext.displayHistory = { pass: 'live', capture: () => null, settle: () => new Promise(() => {}) }
    serve([stylePage('<p>of the app core</p>')])
    expect(await rendered()).toBe('<p>of the app core</p>')

    // Declined, it is asked for again as any other row.
    parserContext.displayHistory = displayHistory
    serve([{ declined: 'display-memory' }, stylePage('<p>of its conversation</p>')])
    expect(await rendered()).toBe('<p>of its conversation</p>')
})

const displayRegex = [{ comment: '', in: 'first', out: 'second', type: 'editdisplay' }]
it('keeps a settled inline image across an unrelated reply and renders again for a changed rule, binding or listener', async () => {
    const image = (caption: string) => `<p>${caption}<img src="data:image/png;base64,AAAA" onerror="alert(1)"></p>`
    const { owner, projection } = lastRow('first')
    const history = projection.context.parserContext.displayHistory!
    let saved = true
    projection.context.parserContext.displayHistory = { ...history, pass: 'live', capture: () => saved ? history.capture() : null }
    const rule = { ...displayRegex[0], out: image('original') }
    Object.assign(owner, { customscript: [rule] })
    const page = (caption: string) => ({ session: null, step: {
        kind: 'done', html: image(caption), registrations: [], trim: false, styleHistory: false,
    } })
    serve([page('original'), page('original'), page('changed'), page('rebound'), page('hook'), page('updated')])
    const target = document.createElement('div')
    let settled = 0
    const props = reactiveCopy({
        character, msgDisplay: 'first', role: 'char', idx: 7, modelShortName: '', translated: false, translating: false, retranslate: false,
        bodyRoot: target, parserProjection: projection, renderRevision: 0, onDisplaySettled: () => settled++,
    })
    const mounted = mount(ChatBody, { target, props })
    const refresh = async () => {
        const before = settled
        props.renderRevision++
        await vi.waitFor(() => expect(settled).toBeGreaterThan(before))
    }
    const hook = async () => null
    try {
        await vi.waitFor(() => expect(settled).toBeGreaterThan(0))
        const shown = target.querySelector('img')!
        expect(shown.hasAttribute('onerror')).toBe(false)
        props.parserProjection = { ...projection, totalMessages: 9, revision: 2 }
        await refresh()
        expect(target.querySelector('img')).toBe(shown)
        expect(commands().filter(command => command === 'render_display_start')).toHaveLength(1)
        // While the rule save is delayed the renderer still uses the stored rule.
        saved = false
        props.parserProjection.context.parserContext.character.customscript![0].out = image('changed')
        await refresh()
        expect(target.textContent).toBe('original')
        saved = true
        await refresh()
        expect(target.textContent).toBe('changed')
        props.parserProjection.messages[0].chatId = 'another'
        await refresh()
        expect(target.textContent).toBe('rebound')
        pluginV2.editdisplay.add(hook as never)
        await refresh()
        expect(target.textContent).toBe('hook')
        await refresh()
        expect(target.textContent).toBe('updated')
    } finally {
        pluginV2.editdisplay.delete(hook as never)
        await unmount(mounted)
    }
})

const trigger = (type: string, effect: string) => [{ comment: '', type, conditions: [], effect: [{ type: effect, code: '' }] }]
it.each<[string, { text?: string, owner?: object, context?: object, modules?: object[], plugin?: true }]>([
    ['CBS', { text: 'first {{user}}' }],
    ['a style', { text: 'first<style>p{color:red}</style>' }],
    ['a script of the character', { owner: { customscript: displayRegex } }],
    ['a script of the preset', { context: { presetRegex: displayRegex } }],
    ['a script of a module', { context: { moduleRegexScripts: displayRegex } }],
    ['a listener of the character', { owner: { triggerscript: trigger('start', 'triggerlua') } }],
    ['a display trigger of a module', { modules: [{ trigger: trigger('display', 'setvar') }] }],
    ['a plugin', { plugin: true }],
])('renders a text with %s over its conversation', async (_name, { text = 'first', owner: scripts, context, modules, plugin }) => {
    const { owner, projection } = lastRow(text)
    Object.assign(owner, scripts)
    Object.assign(projection.context, context)
    if (modules) projection.context.parserContext.modules = modules as never
    const hook = async () => null
    if (plugin) pluginV2.editdisplay.add(hook as never)
    try {
        serve([stylePage('<p>first</p>')])
        await ParseMarkdown(text, owner as never, 'normal', 7, { chatRole: 'char' }, {
            scriptContext: projection.context, parserProjection: projection, projectedChatID: 0, returnCSSError: false,
        })
        const start = vi.mocked(invoke).mock.calls.find(([command]) => command === 'render_display_start')
        expect(start?.[1]).toMatchObject({ request: { context: { conversationId: 'route-chat', index: 7 } } })
    } finally {
        pluginV2.editdisplay.delete(hook as never)
    }
})

it('runs CBS over the whole conversation in the app core, and shows the source where it cannot', async () => {
    const { projection, prepareHistory } = lastRow('row')
    const prepare = async (source: string, answer: unknown) => {
        serve([answer])
        const { text, reads, failed } = await prepareNativeDisplaySource(projection, source, true)
        // The app build has no page engine to ask when the app core does not answer.
        serve([answer])
        const inApp = await native.prepareNativeDisplaySource(projection, source, true)
        expect(inApp).toEqual('text' in (answer as object) ? { source, text, reads } : { source, text: source, reads, failed: true })
        return { text, untracked: reads.untracked, keys: [...reads.keys], failed }
    }
    expect(await prepare('{{history}}', { text: 'eight messages', reads: ['mood'], untracked: false }))
        .toEqual({ text: 'eight messages', untracked: false, keys: ['mood'] })
    expect(await prepare('{{getvar::mood}}', { declined: 'cbs-x' })).toMatchObject({ text: 'calm', untracked: true, failed: undefined })
    expect(await prepare('{{history}}', { declined: 'cbs-x' })).toMatchObject({ text: '{{history}}', untracked: true, failed: true })
    expect(prepareHistory).not.toHaveBeenCalled()
})

it('tells the app core where TS throws on a source tag, so its decline leaves TS to throw', async () => {
    selection.current = undefined
    serve([{ declined: 'asset-source' }])
    await expect(ParseMarkdown('{{source::char}}', character, 'normal', 0)).rejects.toThrow("reading 'image'")
    expect(startedCharacter().sourcesThrow).toBe(true)

    serve([{ declined: 'asset-source' }])
    await ParseMarkdown('{{source::char}}', character, 'normal', 0, {}, { characterImageSource: '' })
    expect(startedCharacter().sourcesThrow).toBe(false)
    selection.current = selection.selected
    serve([{ declined: 'asset-source' }])
    await ParseMarkdown('{{source::char}}', character, 'normal', 0)
    expect(startedCharacter().sourcesThrow).toBe(false)
})

const settingKeys = ['assetWidth', 'hideAllImages', 'legacyMediaFindings', 'assetMaxDifference',
    'customQuotes', 'customQuotesData', 'unformatQuotes', 'blockquoteStyling'] as const

/** The settings whose change runs a reactive caller of the render of `text` again. */
async function trackedSettings(text: string, char: simpleCharacterArgument | null, base: Record<string, unknown> = {}) {
    const db = DBState.db as unknown as Record<string, unknown>
    const saved = Object.fromEntries(settingKeys.map((key) => [key, db[key]]))
    Object.assign(db, base)
    const renders: Promise<unknown>[] = []
    let runs = 0
    const stop = toStore(() => {
        runs++
        renders.push(ParseMarkdown(text, char, 'normal', 0))
    }).subscribe(() => {})
    const tracked: string[] = []
    for (const key of settingKeys) {
        const before = runs
        const value = db[key]
        db[key] = typeof value === 'boolean' ? !value : typeof value === 'number' ? value + 1 : ['<', '>', '[', ']']
        flushSync()
        if (runs > before) tracked.push(key)
        db[key] = value
        flushSync()
    }
    stop()
    await Promise.all(renders)
    Object.assign(db, saved)
    return tracked
}

it('makes a reactive caller track the settings the TS stages track', async () => {
    respond(command => command === 'render_display_cancel' ? null : { declined: 'markdown-x' })
    const renders: [string, simpleCharacterArgument | null, Record<string, unknown>?][] = [
        ['plain', character], ['plain', null], ['{{img::a}}', character], ['{{emotion::a}}', character],
        ['{{source::char}}', character], ['{{source::other}}', character], ['{{img::a}}', character, { hideAllImages: true }],
    ]
    for (const [text, char, base] of renders) {
        selection.runtime = 'web'
        const ts = await trackedSettings(text, char, base)
        selection.runtime = 'tauri'
        expect(await trackedSettings(text, char, base), `${text} ${char ? 'with' : 'without'} a character`).toEqual(ts)
    }
    selection.runtime = 'web'
    expect(await trackedSettings('{{img::a}}', character)).toEqual(['assetWidth', 'hideAllImages', 'legacyMediaFindings', 'assetMaxDifference'])
    expect(await trackedSettings('plain', null)).toEqual(['hideAllImages'])
})

it('keeps the first live display result when a translation cache lookup misses', async () => {
    const { LLMCacheStorage } = await import('../translator/translator')
    const random = vi.spyOn(Math, 'random').mockReturnValue(0)
    // The display pass picks 1. Any CBS evaluation after the cache lookup would pick 2.
    vi.mocked(LLMCacheStorage.getItem).mockImplementationOnce(async () => {
        random.mockReturnValue(0.9)
        return null
    })
    const source = '<style>p{content:"<svg>";order:{{randint::1::2}}}</style>\n\nfirst'
    const settings = { autoTranslate: true, autoTranslateCachedOnly: true, translatorType: 'llm', legacyTranslation: false }
    const db = DBState.db as unknown as Record<string, unknown>
    const saved = Object.fromEntries(Object.keys(settings).map(key => [key, db[key]]))
    Object.assign(db, settings)
    respond(command => command === 'render_display_start'
        ? { session: 4, step: { kind: 'scripts', text: source } }
        : { declined: 'markdown-x' })
    const target = document.createElement('div')
    const mounted = mount(ChatBody, { target, props: {
        character, msgDisplay: source, role: 'char', bodyRoot: target, modelShortName: '',
        translated: false, translating: false, retranslate: false,
    } })
    try {
        await vi.waitFor(() => expect(target.querySelector('strong')?.textContent).toBe('scripted'))
        expect(target.querySelector('style')?.textContent).toBe('.chattext p{content:"<svg>";order:1;}')
        expect(commands().filter(name => name === 'render_display_start')).toEqual(['render_display_start'])
    } finally {
        random.mockRestore()
        await unmount(mounted)
        Object.assign(db, saved)
    }
})

it.each(['a saved row', 'a streaming reply'])('shows inert source without repeating a failed live display pass of %s, and the next text after it', async (kind) => {
    const { projection } = lastRow('<b>first</b>')
    const { parserContext } = projection.context
    parserContext.displayHistory = { ...parserContext.displayHistory!, pass: 'ordered' }
    Object.assign(projection.context, { presetRegex: displayRegex })
    respond(command => command === 'render_display_start'
        ? { session: 4, step: { kind: 'scripts', text: 'first' } }
        : { declined: 'markdown-x' })
    vi.mocked(processScriptFull).mockRejectedValueOnce(new Error('lost display session'))
    const target = document.createElement('div')
    const settled = vi.fn()
    const props = reactiveCopy({
        character: { ...character, customscript: displayRegex }, msgDisplay: '<b>first</b>', role: 'char', bodyRoot: target, modelShortName: '',
        translated: false, translating: false, retranslate: false, onDisplaySettled: settled,
        ...(kind === 'a streaming reply' && { idx: 7, parserProjection: projection }),
    })
    const mounted = mount(ChatBody, { target, props })
    try {
        await vi.waitFor(() => expect(target.textContent).toBe('<b>first</b>'))
        expect(target.querySelector('b')).toBeNull()
        expect(commands().filter(name => name === 'render_display_start')).toEqual(['render_display_start'])
        // The reply reads its next text only once this one is on screen.
        await vi.waitFor(() => expect(settled).toHaveBeenCalledOnce())
        props.msgDisplay = 'first <i>second</i>'
        await vi.waitFor(() => expect(target.querySelector('strong')?.textContent).toBe('scripted'))
    } finally {
        await unmount(mounted)
    }
})

/** The app core, which declines the display session and scopes the styles. `answers` replaces single commands. */
function serveText(answers: Record<string, (request: any) => unknown> = {}) {
    const commands: Record<string, (args: any) => unknown> = {
        render_display_start: () => ({ declined: 'markdown-x' }),
        text_markdown: ({ request }) => request.texts.map(({ text }: { text: string }) => ({ kind: 'html', html: `<p>${text}</p>` })),
        text_cbs: ({ request }) => ({ revision: 1, texts: request.texts.map(({ text }: { text: string }) => ({
            text: text.replaceAll('{{getvar::order}}', '7'), writes: [], reads: ['order'], untracked: false,
        })) }),
        render_display_styles: ({ payloads }) => payloads.map((payload: string) => {
            const css = Buffer.from(payload, 'hex').toString('utf-8')
            return css.includes('{{') ? { decoded: css } : { css: `.chattext ${css}` }
        }),
        ...answers,
    }
    vi.mocked(invoke).mockImplementation(async (command, args) => command === 'render_display_epoch' ? 17 : commands[command]?.(args))
}
const styled = 'first<style>p{order:{{getvar::order}}}</style><style>i{order:1}</style><script>x()</script>'

it('formats a declined text without the page engine, sanitized and with its styles scoped', async () => {
    serveText()
    const reads = new DisplayReadRecord()
    const shown = '<p>first<style>.chattext p{order:7}</style><style>.chattext i{order:1}</style></p>'
    expect(await native.ParseMarkdown(styled, null, 'normal', 0, {}, { variableReads: reads })).toBe(shown)
    expect(reads.keys.has('order')).toBe(true)

    // The caller of a notrim render has the app core scope its styles too.
    const onNativeMarkup = vi.fn()
    const markup = await native.ParseMarkdown(styled, null, 'notrim', 0, {}, { onNativeMarkup })
    expect(onNativeMarkup).toHaveBeenCalledOnce()
    expect(await native.trimNativeMarkdown(markup, { chatID: 0 })).toBe(shown)
    expect(native.trimMarkdown(markup, { chatID: 0 })).toBe('<p>first</p>')

    // The original of a text that turned out to have no translation keeps the styles of its first render.
    const original: { format?: () => Promise<string>, preparedStyles?: PreparedDisplayStyles } = {}
    await native.ParseMarkdown(styled, null, 'pretranslate', 0, {}, { onUntranslated: (format, preparedStyles) => Object.assign(original, { format, preparedStyles }) })
    expect(native.trimMarkdown(await original.format!(), { preparedStyles: original.preparedStyles })).toBe(shown)
})

it('shows a text whose Markdown or styles the app core cannot render', async () => {
    const failed = () => { throw { code: 'limit', name: 'input' } }
    const error = vi.spyOn(console, 'error').mockImplementation(() => {})
    try {
        serveText({ text_markdown: failed })
        expect(await native.ParseMarkdown('**first**<script>x()</script>', null, 'normal', 0)).toBe('**first**')
        serveText({ text_cbs: failed })
        expect(await native.ParseMarkdown(styled, null, 'normal', 0)).toBe('<p>first<style>.chattext i{order:1}</style></p>')
        serveText({ render_display_styles: failed })
        expect(await native.ParseMarkdown(styled, null, 'normal', 0)).toBe('<p>first</p>')
    } finally {
        error.mockRestore()
    }
})

it('tells once for a conversation that a row is shown without its formatting after its scripts ran', async () => {
    const { owner, projection } = lastRow('first')
    const shown = () => native.ParseMarkdown('first', owner as never, 'normal', 7, { chatRole: 'char' }, {
        scriptContext: projection.context, parserProjection: projection, projectedChatID: 0, returnCSSError: false,
    })
    const scriptsOnly = {
        render_display_start: () => ({ session: 4, step: { kind: 'scripts', text: 'first' } }),
        render_display_resume: () => ({ failed: 'budget' }),
    }
    const toasts: string[] = []
    const stop = alertStore.subscribe(({ type, msg }) => { if (type === 'toast') toasts.push(msg) })
    const error = vi.spyOn(console, 'error').mockImplementation(() => {})
    try {
        // The formatting that the display had no room for can still fit by itself.
        serveText(scriptsOnly)
        expect(await shown()).toBe('<p>**scripted**</p>')
        expect(toasts).toEqual([])

        serveText({ ...scriptsOnly, text_markdown: () => { throw { code: 'limit', name: 'input' } } })
        expect([await shown(), await shown()]).toEqual(['**scripted**', '**scripted**'])
        expect(toasts).toEqual([language.risuNest.displayMarkdownLeftOut])
    } finally {
        stop()
        error.mockRestore()
    }
})

it('runs the CBS of onboarding HTML in the app core and keeps the variable bindings', async () => {
    serveText()
    const html = '<input risu-change-var-name="order" value="{{getvar::order}}"><style>p{order:{{getvar::order}}}</style>'
    expect(await native.parseOnboardingHTML(html, { ...character, type: 'character' } as never, new DeferredInlayMarkerRegistry()))
        .toBe('<input risu-change-var-name="order" value="7"><style>.chattext p{order:7}</style>')
})
