// @vitest-environment jsdom
import DOMPurify from 'dompurify'
import { get } from 'svelte/store'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { language } from '../../lang'

type Request = Record<string, any>
const app = vi.hoisted(() => {
    const app = {
        answer: (_command: string, _args: Record<string, any>): unknown => { throw new Error('no answer') },
        session: null as unknown, authority: null as unknown, revision: null as number | null, flush: async () => {},
    }
    const invoke = async (command: string, args: Record<string, any>) => /^text_/.test(command) ? app.answer(command, structuredClone(args)) : new Promise(() => {})
    Object.assign(window, { __TAURI_INTERNALS__: { invoke, transformCallback: () => 0,
        metadata: { currentWindow: { label: 'main' }, currentWebview: { label: 'main', windowLabel: 'main' } } } })
    return app
})
// The conversation the store and the page hold; each test gives the real session or overlay of the unsaved edits.
vi.mock('../storage/persistentDataRuntime.svelte', async (original) => ({
    ...await original<typeof import('../storage/persistentDataRuntime.svelte')>(),
    peekActiveConversationSession: () => app.session,
    captureSelectedConversationAuthority: () => app.authority,
    peekDisplayRecordRevision: () => app.revision,
    flushPendingDataLocally: () => app.flush(),
}))
// The effects of the app's modules start while their import cycle is still loading.
vi.mock('svelte/internal/client', async (original) => ({
    ...await original<typeof import('svelte/internal/client')>(), effect_root: () => () => {},
}))
vi.unmock('katex')
vi.mock('../tokenizer', async () => (await import('../process/tests/sendChatTestHarness')).tokenizerModule({ tokenize: async (text: string) => text.length }))

import { LLMFlags, LLMModels } from '../model/modellist'
import { ActiveConversationSession } from '../storage/activeConversationSession'
import { setDatabaseLite, type Database, type Message } from '../storage/database.svelte'
import { createLocalDeviceMarkers } from '../storage/deviceMarkers'
import { loadDeviceSettings } from '../storage/deviceSettings'
import { WindowedConversationOverlay } from '../storage/windowedConversationOverlay'
import { alertStore, DBState, selectedCharID } from '../stores.svelte'
import type { NativeDisplayContext } from '../parser/nativeDisplayRender'
import { pluginV2 } from '../plugins/plugins.svelte'
import {
    activateLore, displayScriptRunner, evaluateText, evaluateTexts, renderMarkdownTexts, renderPostTranslation, renderReleaseNotes,
    renderSafeMarkdown, runEditDisplay, runEditProcess, selectedTextTarget, TextServiceError, type MessageEdit,
} from './textService'

const row = (data: string): Message => ({ role: 'user', data, chatId: data })
const texts = (...values: unknown[]) => ({ revision: 1, texts: values.map((text) => ({ text, writes: [], reads: [], untracked: false })) })
const unsaved = (request: Request) => JSON.parse(request.target.unsaved)
const chat = () => DBState.db.characters[0].chats[0]

function load(messages = ['a', 'b', 'c']) {
    setDatabaseLite({
        username: 'Rin', botPresets: [{ id: 'preset', name: 'Preset' }], botPresetsId: 0, globalChatVariables: { g: '1' }, mainPrompt: 'Main',
        characters: [{ type: 'character', chaId: 'character', name: 'Aria', chatPage: 0, chats: [
            { id: 'conversation', name: 'Chat', note: 'Note', message: messages.map(row), scriptstate: { $mood: 'calm' }, localLore: [] },
        ] }],
    } as unknown as Database)
    selectedCharID.set(0)
}

beforeEach(() => {
    localStorage.clear()
    loadDeviceSettings(createLocalDeviceMarkers(localStorage))
    Object.assign(app, { session: null, authority: null, revision: 5 })
    load()
})
afterEach(() => {
    pluginV2.editprocess.clear()
    pluginV2.editdisplay.clear()
})

describe('the records of a request', () => {
    async function sent(run: () => Promise<unknown> = () => evaluateText('x')): Promise<Request> {
        let request: Request = {}
        app.answer = (_command, args) => { request = args.request; return texts('') }
        await run()
        return request
    }
    /** The messages the core reads: the stored ones with the edits of the request. */
    function applied(stored: Message[], edits: MessageEdit[]) {
        const messages = [...stored]
        for (const { start, deleteCount, messages: inserted } of edits) messages.splice(start, deleteCount ?? messages.length, ...inserted)
        return messages.map(({ data }) => data)
    }

    it('names the selected records and sends only the live variables of saved ones', async () => {
        const request = await sent()
        expect(request.target).toMatchObject({ characterId: 'character', conversationId: 'conversation', presetId: 'preset' })
        expect(unsaved(request)).toEqual({ settings: { globalChatVariables: { g: '1' } }, conversation: { GLGlobalVariables: null, scriptstate: { $mood: 'calm' } } })
    })

    it('sends every field while a save is pending and for the copy a screen edits', async () => {
        const settings = { username: 'Rin', mainPrompt: 'Main', jailbreak: null }
        app.revision = null
        expect(unsaved(await sent())).toMatchObject({ settings, character: { name: 'Aria', nickname: null }, conversation: { note: 'Note' } })
        app.revision = 5
        const copy = { ...DBState.db, mainPrompt: 'Edited' } as Database
        const request = await sent(() => evaluateText('x', { target: selectedTextTarget(copy) }))
        expect(unsaved(request)).toMatchObject({ settings: { ...settings, mainPrompt: 'Edited' }, character: { name: 'Aria' } })
    })

    it('sends the unsaved modules of the conversation for its lore only', async () => {
        const module = (id: string, fields = {}) => ({ id, name: id, description: '', lorebook: [], ...fields })
        DBState.db.modules = [module('off'), module('everywhere'), module('named', { namespace: 'space' }), module('of-chat')]
        DBState.db.enabledModules = ['everywhere']
        DBState.db.characters[0].modules = ['space']
        chat().modules = ['of-chat']
        let request: Request = {}
        const lore = () => {
            app.answer = (_command, args) => { request = args.request; return { revision: 1, actives: [], matchLog: [], writes: [], skipped: false } }
            return activateLore()
        }
        await lore()
        expect(unsaved(request).settings).not.toHaveProperty('modules')
        app.revision = null
        await lore()
        expect(unsaved(request).settings.modules.map(({ id }: { id: string }) => id)).toEqual(['everywhere', 'named', 'of-chat'])
        expect(unsaved(await sent()).settings).not.toHaveProperty('modules')
    })

    it('sends the record of a model only this page lists', async () => {
        const model = { ...LLMModels[0], id: 'dynamic_synthetic', name: 'Synthetic', internalID: 'synthetic', flags: [LLMFlags.hasPrefill] }
        LLMModels.push(model)
        try {
            for (const [aiModel, expected] of [
                ['dynamic_synthetic', { id: model.id, name: 'Synthetic', internalID: 'synthetic', format: model.format, flags: [LLMFlags.hasImageInput] }],
                [LLMModels[0].id, undefined], ['dynamic_removed', undefined], ['hf:::synthetic', undefined],
            ] as const) {
                const request = await sent(() => evaluateText('x', { target: selectedTextTarget({
                    ...DBState.db, aiModel, enableCustomFlags: true, customFlags: [LLMFlags.hasImageInput],
                }) }))
                if (expected) expect(request.host.pluginModel, aiModel).toMatchObject(expected)
                else expect(request.host.pluginModel, aiModel).toBeUndefined()
            }
        } finally { LLMModels.pop() }
    })

    it('sends no character when none is selected', async () => {
        selectedCharID.set(-1)
        const request = await sent()
        expect(Object.keys(request.target).filter((name) => request.target[name] !== undefined)).toEqual(['presetId', 'unsaved'])
        expect(Object.keys(unsaved(request))).toEqual(['settings'])
    })

    it('turns the stored messages into those of a resident conversation', async () => {
        const stored = ['a', 'b', 'c'].map(row)
        const session = new ActiveConversationSession({ characterId: 'character', conversationId: 'conversation', conversation: chat(), storeRevision: 9 })
        app.session = session
        expect(unsaved(await sent()).messages).toBeUndefined()
        session.edit(session.locate(0), row('A'))
        session.append(row('d'))
        session.delete(session.locate(1))
        const request = await sent()
        expect(request.target.revision).toBe(9)
        expect(applied(stored, unsaved(request).messages)).toEqual(['A', 'c', 'd'])
        // An edit of the caller counts from the messages the page shows.
        const messages: MessageEdit[] = [{ start: 1, deleteCount: 1, messages: [row('C')] }]
        const edited = await sent(() => evaluateText('x', { target: { ...selectedTextTarget(), overrides: { messages } } }))
        expect(edited.target.revision).toBe(9)
        expect(applied(stored, unsaved(edited).messages)).toEqual(['A', 'C', 'd'])
    })

    it('turns the stored messages into those of a windowed conversation', async () => {
        const stored = ['a', 'b', 'c', 'd'].map(row)
        const overlay = new WindowedConversationOverlay('character', 'conversation', 9, stored.length)
        app.authority = { kind: 'windowed', characterId: 'character', conversationId: 'conversation', overlay }
        expect(unsaved(await sent()).messages).toBeUndefined()
        overlay.applyRange(0, [stored[0]], [], 1)
        overlay.applyRange(1, [stored[2]], [row('C'), row('new')], 2)
        const request = await sent()
        expect(request.target.revision).toBe(9)
        expect(applied(stored, unsaved(request).messages)).toEqual(['b', 'C', 'new', 'd'])
    })

    it('captures unsaved messages again when a save overtakes them, and not for a revision the caller asked for', async () => {
        const overlay = new WindowedConversationOverlay('character', 'conversation', 9, 1)
        app.authority = { kind: 'windowed', characterId: 'character', conversationId: 'conversation', overlay }
        overlay.applyRange(1, [], [row('new')], 1)
        const revisions: number[] = []
        app.answer = (_command, { request }) => {
            revisions.push(request.target.revision)
            if (request.target.revision !== 9) return texts('done')
            overlay.revision = 10
            throw { code: 'stale', name: null }
        }
        await expect(evaluateText('x')).resolves.toBe('done')
        expect(revisions).toEqual([9, 10])
        overlay.revision = 9
        await expect(evaluateText('x', { target: { ...selectedTextTarget(), revision: 9 } })).rejects.toMatchObject({ code: 'stale' })
        expect(revisions).toEqual([9, 10, 9])
    })

    it('saves a record that is not stored yet, once', async () => {
        let stored = false
        app.flush = vi.fn(async () => { stored = true })
        app.answer = () => { if (stored) return texts('done'); throw { code: 'missing', name: null } }
        await expect(evaluateText('x')).resolves.toBe('done')
        app.flush = vi.fn(async () => {})
        app.answer = () => { throw { code: 'missing', name: null } }
        await expect(evaluateText('x')).rejects.toMatchObject({ code: 'missing' })
        expect(app.flush).toHaveBeenCalledOnce()
    })
})

it('returns the text and the writes of each text and notes what it read', async () => {
    app.answer = (_command, { request }) => ({ revision: 1, texts: [
        { text: request.texts[0].text, writes: [['a', '1'], ['b', null]], reads: ['mood'], untracked: true },
        { text: 'second', writes: [], reads: ['other'], untracked: false },
    ] })
    const reads: string[] = []
    const recorder = { note: (key: string) => { reads.push(key) }, markUntracked: () => { reads.push('*') } }
    // An isolated surrogate does not survive JSON as a string.
    await expect(evaluateTexts([{ text: 'one \ud83d', runVar: true, reads: recorder }, { text: 'two' }])).resolves.toEqual([
        { text: 'one \ud83d', writes: [['a', '1'], ['b', null]] }, { text: 'second', writes: [] },
    ])
    expect(reads).toEqual(['mood', '*'])
    expect(chat().scriptstate).toEqual({ $mood: 'calm' })
})

it('gives the core the local time of a message that a text shows', async () => {
    const timestamp = Date.UTC(2026, 0, 15, 12)
    const date = new Date(timestamp)
    app.answer = (_command, { request }) => {
        const time = request.texts[1].messageTime
        return time ? texts('a', `${time.timestamp} ${time.date} ${time.time}`) : { messageTimes: [[1, timestamp]] }
    }
    const [, shown] = await evaluateTexts([{ text: 'a' }, { text: '{{messagetime}}', index: 1 }])
    expect(shown.text).toBe(`${timestamp} ${date.toLocaleDateString()} ${date.toLocaleTimeString()}`)
    app.answer = () => ({ messageTimes: [[0, timestamp]] })
    await expect(evaluateText('{{messagetime}}')).rejects.toMatchObject({ code: 'failed' })
})

it('reports a text the core cannot evaluate instead of running another engine', async () => {
    app.answer = () => { throw { code: 'unsupported', name: 'rng-loop-limit' } }
    const failure = await evaluateText('x').catch((error: unknown) => error)
    expect(failure).toBeInstanceOf(TextServiceError)
    expect(failure).toMatchObject({ code: 'unsupported', detail: 'rng-loop-limit', message: language.risuNest.textServiceFailed })
})

it('runs the plugin hooks before the scripts and returns the edits for the caller to apply', async () => {
    pluginV2.editprocess.add(async (text: string) => `${text}!`)
    pluginV2.editprocess.add(async () => null as unknown as string)
    let request: Request = {}
    app.answer = (_command, args) => {
        request = args.request
        return { revision: 1, text: 'out', edits: [[1, 'injected']], emotions: [['happy', 'image']], skipped: false }
    }
    await expect(runEditProcess({ text: 'in', index: 1, conditions: { chatRole: 'char' } })).resolves
        .toEqual({ text: 'out', edits: [{ index: 1, data: 'injected' }], emotions: [['happy', 'image']] })
    expect(request).toMatchObject({ text: 'in!', index: 1, chatRole: 'char', regexExcluded: false })
    expect(chat().message[1].data).toBe('b')
})

it('runs the plugin hooks of a text without a message between its triggers and its scripts', async () => {
    const parts: Request[] = []
    app.answer = (_command, { request }) => {
        parts.push(request)
        return { revision: 1, text: `${request.text} ${request.display}`, edits: [], emotions: [], skipped: false }
    }
    await expect(runEditDisplay('in')).resolves.toBe('in all')
    pluginV2.editdisplay.add(async (text: string) => {
        chat().scriptstate = { $mood: 'bright' }
        return `${text}!`
    })
    pluginV2.editdisplay.add(async () => null as unknown as string)
    await expect(runEditDisplay('in')).resolves.toBe('in triggers! scripts')
    expect(parts.map((request) => unsaved(request).conversation.scriptstate)).toEqual([{ $mood: 'calm' }, { $mood: 'calm' }, { $mood: 'bright' }])
})

it('stops a text without a message once its caller has gone', async () => {
    const controller = new AbortController()
    pluginV2.editdisplay.add(async (text: string) => {
        controller.abort()
        return text
    })
    const parts: string[] = []
    app.answer = (_command, { request }) => {
        parts.push(request.display)
        return { revision: 1, text: 'x', edits: [], emotions: [], skipped: false }
    }
    await expect(runEditDisplay('in', undefined, controller.signal)).rejects.toThrow('abort')
    expect(parts).toEqual(['triggers'])
    pluginV2.editdisplay.clear()
    const late = new AbortController()
    app.answer = () => {
        late.abort()
        return { revision: 1, text: 'x', edits: [], emotions: [], skipped: false }
    }
    await expect(runEditDisplay('in', undefined, late.signal)).rejects.toThrow('abort')
    app.answer = () => { throw new Error('asked') }
    await expect(runEditDisplay('in', undefined, late.signal)).rejects.toThrow('abort')
})

it('counts the lore the core asks for and sets the variables of the activated entries', async () => {
    app.answer = (_command, { request }) => {
        if (!request.counted) return { revision: 6, count: ['four', 'seven77'], draws: [0.5] }
        expect(request.counted).toEqual({ tokens: [4, 7], draws: [0.5] })
        expect(request.target.revision).toBe(6)
        return { revision: 6, skipped: true, matchLog: [{ prompt: 'p', source: 's', activated: 'a' }], writes: [['__internal_ka_x', 'true']], actives: [{
            role: 'system', tokens: 4, depth: null, pos: '', prompt: 'p', order: 100, priority: 1, source: 's', inject: null,
        }] }
    }
    const { actives, matchLog } = await activateLore()
    expect(actives).toEqual([{ depth: NaN, pos: '', prompt: 'p', role: 'system', order: 100, tokens: 4, priority: 1, source: 's', inject: null }])
    // `/test_lorebook` prints the entries as JSON.
    expect(Object.keys(actives[0])).toEqual(['depth', 'pos', 'prompt', 'role', 'order', 'tokens', 'priority', 'source', 'inject'])
    expect(matchLog).toEqual([{ prompt: 'p', source: 's', activated: 'a' }])
    expect(get(alertStore)).toMatchObject({ type: 'toast', msg: language.regexScriptTimeout })
    expect(chat().scriptstate).toEqual({ $mood: 'calm', $__internal_ka_x: 'true' })
})

it('renders the formulas and code blocks the core asks for', async () => {
    const answers: Request[] = []
    app.answer = (_command, { request }) => request.texts.map((item: Request) => {
        if (item.text === 'plain') return { kind: 'html', html: '<p>plain</p>' }
        if (!item.math) return { kind: 'math', tex: ['x', '\\bad{'] }
        if (!item.highlights) return { kind: 'highlights', blocks: [{ language: 'javascript', code: 'let a' }, { language: 'none', code: 'b' }] }
        answers.push(item)
        return { kind: 'html', html: '<p>done</p>' }
    })
    await expect(renderMarkdownTexts(['plain', 'code'])).resolves.toEqual(['<p>plain</p>', '<p>done</p>'])
    expect(answers).toEqual([{ text: 'code', math: [expect.stringContaining('<math'), null], highlights: [expect.stringContaining('hljs-keyword'), null] }])
    await expect(renderPostTranslation('code')).resolves.toBe('<p>done</p>')
    // A captured row keeps the quote settings of its capture.
    const quotes: Request[] = []
    app.answer = (_command, { request }) => { quotes.push(request.quotes); return [{ kind: 'html', html: '' }] }
    const captured = { customQuotes: true, customQuotesData: ['a', 'b', 'c', 'd'] as [string, string, string, string], unformatQuotes: true, blockquoteStyling: true }
    await renderPostTranslation('x', captured)
    await renderPostTranslation('x')
    expect(quotes).toEqual([captured, { customQuotes: false, customQuotesData: null, unformatQuotes: false, blockquoteStyling: false }])
    app.answer = (_command, { request }) => [{ kind: 'html', html: request.releaseNotes ? 'notes' : 'message' }]
    await expect(renderReleaseNotes('# 1')).resolves.toBe('notes')
})

it('sanitizes the Markdown that is shown', async () => {
    expect(DOMPurify.isSupported).toBe(true)
    app.answer = (_command, { request }) => request.texts.map(({ text }: Request) => ({ kind: 'html', html: text }))
    await expect(renderSafeMarkdown(['<b onclick="x()">a</b><script>x()</script><a href="x">link</a>', '<mark>m</mark>'], { forbidTags: ['mark'] })).resolves
        .toEqual(['<b>a</b>link', 'm'])
})

describe('the display scripts of a text', () => {
    const history = { revision: 4, totalMessages: 3, edits: [{ start: 2, deleteCount: 1, messages: [row('typed')] }] }
    const reads: unknown[] = []
    const context: NativeDisplayContext = {
        characterId: 'character', conversationId: 'conversation', index: 1, currentTime: 10,
        history: { pass: 'ordered', capture: () => ({ history, read: (read) => { reads.push(read) } }), settle: async () => null },
    }
    const input = (plugin: (text: string) => Promise<{ text: string, variables: [string, string | null][] }>, commit = (_variables: unknown[]) => {}) => ({
        live: true, scripts: { regexExcluded: false, displayRecovery: false, pluginEditDisplay: 1 }, scriptstate: { $mood: 'calm' }, requestedAt: 9,
        commit, avatar: async (owner: string) => `{{inlayed::${owner}}}`, plugin,
    })
    const unanswered = async () => { throw new Error('no page script runs') }
    const done = { session: null, step: { kind: 'done', text: 'a cat', edits: [], emotions: [], reads: [], untracked: false } }
    beforeEach(() => { reads.length = 0 })

    it('reads the messages the page shows and waits for the scripts of the page', async () => {
        const calls: unknown[] = []
        const steps = [
            { session: 7, step: { kind: 'avatar', avatar: 'persona' } },
            { session: 8, step: { kind: 'plugin', text: 'a dog', variables: [{ name: 'seen', value: '1' }] } },
            { session: null, step: { kind: 'done', text: 'a cat', edits: [{ index: 1, data: 'edited' }], emotions: [['happy', 'image']],
                reads: ['mood'], untracked: true, history: { rows: [[1, 3]] } } },
        ]
        app.answer = (command, args) => { calls.push([command, args]); return steps.shift() }
        const run = displayScriptRunner('text', context)
        expect({ ...run }).toMatchObject({ characterId: 'character', conversationId: 'conversation', index: 1, history: context.history })
        await expect(run(input(async (text) => {
            calls.push('plugin')
            return { text: `${text}!`, variables: [['mood', null]] }
        }, (variables) => { calls.push(['commit', variables]) }))).resolves.toMatchObject({
            text: 'a cat', edits: [{ index: 1, data: 'edited' }], emotions: [['happy', 'image']], reads: ['mood'], untracked: true,
        })
        expect(calls).toMatchObject([
            ['text_display', { request: { text: 'text', live: true, scriptstate: { $mood: 'calm' }, requestedAt: 9, context: {
                characterId: 'character', index: 1, revision: 4, totalMessages: 3, nativeHistory: { edits: history.edits },
            } } }],
            ['text_display_resume', { session: 7, reply: { kind: 'avatar', text: '{{inlayed::persona}}' } }],
            ['commit', [{ name: 'seen', value: '1' }]], 'plugin',
            ['text_display_resume', { session: 8, reply: { kind: 'plugin', text: 'a dog!', variables: [['mood', null]] } }],
        ])
        expect(reads).toEqual([{ rows: [[1, 3]] }])
    })

    it('asks again when a save overtook the messages', async () => {
        const answers = [() => { throw { code: 'stale', name: null } }, () => { throw { code: 'missing', name: 'display-edits' } }, () => done]
        app.answer = () => answers.shift()!()
        await expect(displayScriptRunner('text', context)(input(unanswered))).resolves.toMatchObject({ text: 'a cat' })
        expect(answers).toEqual([])
    })

    it.each([[false, ['text_display']], [true, ['text_display', 'text_display_resume']]])(
        'leaves a text whose scripts the core cannot run (after a page script: %s)', async (started, expected) => {
            const commands: string[] = []
            app.answer = (command) => {
                commands.push(command)
                if (started && command === 'text_display') return { session: 7, step: { kind: 'plugin', text: 'x' } }
                throw started ? { code: 'stale', name: null } : { code: 'unsupported', name: 'display-regex' }
            }
            await expect(displayScriptRunner('text', context)(input(async (text) => ({ text, variables: [] })))).resolves.toBeNull()
            expect(commands).toEqual(expected)
            // Any later change can let the scripts run.
            expect(reads).toEqual([{ all: true }])
        })

    it('tells that a text past the limits of the core stays without its scripts', async () => {
        app.answer = () => { throw { code: 'limit', name: 'owned-bytes' } }
        await expect(displayScriptRunner('text', context)(input(unanswered))).resolves.toBeNull()
        expect(get(alertStore)).toMatchObject({ type: 'toast', msg: language.risuNest.displayScriptsLeftOut })
    })

    it('stops between two steps once the caller aborts', async () => {
        const controller = new AbortController()
        const commands: string[] = []
        app.answer = (command) => {
            commands.push(command)
            return { session: 7, step: { kind: 'plugin', text: 'x' } }
        }
        await expect(displayScriptRunner('text', context, undefined, controller.signal)(input(async (text) => {
            controller.abort()
            return { text, variables: [] }
        }))).rejects.toMatchObject({ name: 'AbortError' })
        expect(commands).toEqual(['text_display'])
    })
})
