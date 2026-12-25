// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

type Request = Record<string, any>
const app = vi.hoisted(() => {
    const app = { answer: (_command: string, _request: Record<string, any>): unknown => { throw new Error('no answer') }, chat: vi.fn() }
    const invoke = async (command: string, args: Record<string, any>) => /^text_/.test(command) ? app.answer(command, structuredClone(args.request)) : new Promise(() => {})
    Object.assign(window, { __TAURI_INTERNALS__: { invoke, transformCallback: () => 0,
        metadata: { currentWindow: { label: 'main' }, currentWebview: { label: 'main', windowLabel: 'main' } } } })
    return app
})
// The page has no TypeScript text engine here.
vi.mock('../text/webParser', () => import('../text/webParser.native'))
// The effects of the application stores would run while its modules are still loading.
vi.mock('svelte/internal/client', async (original) => ({
    ...await original<typeof import('svelte/internal/client')>(), effect_root: () => () => {},
}))
vi.mock('../process/request/request', async (original) => ({ ...await original<typeof import('../process/request/request')>(), requestChatData: app.chat }))
vi.mock('localforage', async () => (await import('../plugins/localforage.testSupport')).localforageModule(new Map()))
vi.mock('./nativeTranslation', async (original) => ({ ...await original<typeof import('./nativeTranslation')>(), nativeTranslationRoute: () => false }))

import { getDatabase, setDatabaseLite, type customscript, type Database } from '../storage/database.svelte'
import { pinnedDisplayHistory } from '../parser/displayHistory'
import { createLocalDeviceMarkers } from '../storage/deviceMarkers'
import { loadDeviceSettings } from '../storage/deviceSettings'
import { selectedCharID } from '../stores.svelte'
import { translateHTML, type TranslateHTMLContext } from './translator'

const script = (fields: Partial<customscript>): customscript => ({ comment: '', in: '', out: '', type: 'edittrans', ...fields })
const cbs = (text: string) => text.replaceAll('{{user}}', 'Rin')
const markdown = (text: string) => text.replace(/_(.+?)_/g, '<em>$1</em>')
/** What the app core answers for the texts of a request. */
const answers: Record<string, (request: Request) => unknown> = {
    text_cbs: ({ texts }) => ({ revision: 1, texts: texts.map(({ text }: Request) => ({ text: cbs(text), writes: [], reads: [], untracked: false })) }),
    text_scripts: ({ text }) => ({ revision: 1, text: text.replace('**cat**', '_dog_'), edits: [], emotions: [], skipped: false }),
    text_display: ({ text }) => ({ session: null, step: { kind: 'done', text: text.replace('**cat**', '_dog_'), edits: [], emotions: [], reads: [], untracked: false } }),
    text_markdown: ({ texts, inline }) => texts.map(({ text }: Request) => ({ kind: 'html', html: inline ? markdown(text) : `<p>${markdown(text)}</p>\n` })),
}
const requests: [string, Request][] = []

beforeEach(() => {
    localStorage.clear()
    loadDeviceSettings(createLocalDeviceMarkers(localStorage))
    setDatabaseLite({
        username: 'Rin', botPresets: [{ id: 'preset', name: 'Preset' }], botPresetsId: 0, presetRegex: [], modules: [], translator: 'ko',
        translatorInputLanguage: 'en', translatorType: 'google', aiModel: 'gpt', combineTranslation: true,
        characters: [{ type: 'character', chaId: 'character', name: 'Aria', chatPage: 0, customscript: [], chats: [
            { id: 'conversation', name: 'Chat', note: '', message: [{ role: 'user', data: 'a' }], scriptstate: {}, localLore: [] },
        ] }],
    } as unknown as Database)
    selectedCharID.set(0)
    requests.length = 0
    app.answer = (command, request) => {
        requests.push([command, request])
        return answers[command](request)
    }
    vi.stubGlobal('fetch', async (_url: string, { body }: { body: string }) => Response.json([[[`ko ${new URLSearchParams(body).get('q')}`]]]))
})

afterEach(() => vi.unstubAllGlobals())

function row(fields: Partial<TranslateHTMLContext> = {}): TranslateHTMLContext {
    const database = getDatabase()
    return {
        scriptContext: {
            presetRegex: database.presetRegex, moduleRegexScripts: [], moduleAssets: [], dynamicAssets: false, dynamicAssetsEditDisplay: false,
            parserContext: {
                database, character: { ...database.characters[0], chats: [{ ...database.characters[0].chats[0], scriptstate: { $mood: 'then' } }] },
                userName: 'Mina', personaPrompt: 'Persona', currentTime: 5, selectedCharID: 0,
                displayHistory: pinnedDisplayHistory({ revision: 4, totalMessages: 1, edits: [] }),
            },
        },
        ...fields,
    } as unknown as TranslateHTMLContext
}

describe('translated markup in the app', () => {
    it('runs the display scripts and the Markdown of a text without a message in the app core', async () => {
        const translated = (html: string) => translateHTML(html, false, '', -1)
        await expect(translated('<p>one <b>cat</b></p>')).resolves.toBe('<p><span>ko one <em>dog</em></span></p>')
        expect(requests.map(([command]) => command)).toEqual(['text_scripts', 'text_markdown'])
        await expect(translated('<p style="color: red">_warm_</p>')).resolves
            .toBe('<p style="color: red"><span style="color: red;">ko <em>warm</em></span></p>')
    })

    it.each([
        ['user', '<p><span>ko one <em>dog</em></span></p>', ['text_display', 'text_markdown']],
        // The page holds another message at this index, so the core is not asked to run the scripts on it.
        ['char', '<p>ko one **cat**</p>', ['text_markdown']],
    ] as const)('runs the display scripts of a translated %s message in the app core only', async (chatRole, expected, commands) => {
        getDatabase().presetRegex = [script({ in: 'one', out: 'two', type: 'editdisplay' })]
        const context = row({ projectedChatID: 0, cbsConditions: { chatRole } })
        await expect(translateHTML('<p>one <b>cat</b></p>', false, 'character', 0, false, context)).resolves.toBe(expected)
        expect(requests.map(([command]) => command)).toEqual(commands)
        if (chatRole === 'user') expect(requests[0][1]).toMatchObject({
            text: 'ko one **cat**', live: false, context: { characterId: 'character', conversationId: 'conversation', index: 0, revision: 4 },
        })
    })

    it('evaluates the translation patterns in the app core and leaves out only the one that fails', async () => {
        getDatabase().combineTranslation = false
        getDatabase().presetRegex = [
            script({ in: '{{user}}', out: 'Master', flag: 'g<cbs>', ableFlag: true }),
            script({ in: 'broken', out: 'never', flag: 'g<cbs>', ableFlag: true }),
            script({ in: 'plain', out: 'simple', flag: 'g', ableFlag: true }),
        ]
        const reported = vi.spyOn(console, 'error').mockImplementation(() => {})
        app.answer = (command, request) => {
            requests.push([command, request])
            if (request.texts[0].text === 'broken') throw { code: 'failed', name: null }
            return answers[command](request)
        }
        await expect(translateHTML('<p>Rin broken plain</p>', false, 'character', 0)).resolves.toContain('ko Master broken simple')
        expect(reported).toHaveBeenCalledOnce()
        reported.mockRestore()
    })

    it.each([
        ['a captured row keeps its records', undefined, { userName: 'Mina', personaPrompt: 'Persona', scriptstate: { $mood: 'then' } }],
        ['a live row follows the variables of the chat', true as const, { userName: 'Mina', personaPrompt: 'Persona', scriptstate: { $mood: 'now' } }],
    ])('%s', async (_name, liveProjection, expected) => {
        getDatabase().combineTranslation = false
        getDatabase().characters[0].chats[0].scriptstate = { $mood: 'now' }
        getDatabase().presetRegex = [script({ in: '{{user}}', out: 'Master', flag: 'g<cbs>', ableFlag: true })]
        const context = row({ liveProjection, cbsConditions: { chatRole: 'user' } })
        await translateHTML('<p>Rin</p>', false, 'character', 0, false, context)
        const [[command, request]] = requests
        expect(command).toBe('text_cbs')
        expect(request.texts[0]).toMatchObject({ text: '{{user}}', index: 0, chatRole: 'user' })
        expect(request.target).toMatchObject({ characterId: 'character', conversationId: 'conversation' })
        const { userName, personaPrompt, conversation } = JSON.parse(request.target.unsaved)
        expect({ userName, personaPrompt, scriptstate: conversation.scriptstate }).toEqual(expected)
    })

    it('evaluates a ChatML translation prompt in the app core', async () => {
        Object.assign(getDatabase(), {
            translatorType: 'llm', translatorPrompt: '<|im_start|>system\nFor {{user}}<|im_end|><|im_start|>user\n<Thoughts>quiet</Thoughts>{{slot::content}}<|im_end|>',
        })
        app.chat.mockResolvedValue({ type: 'success', result: 'translated' })
        await expect(translateHTML('<p>Hello {{user}}</p>', false, '', -1)).resolves.toBe('translated')
        expect(app.chat.mock.lastCall![0].formated).toEqual([
            { role: 'system', content: 'For Rin', thoughts: [] },
            { role: 'user', content: '<p>Hello Rin</p>', thoughts: ['quiet'] },
        ])
    })
})
