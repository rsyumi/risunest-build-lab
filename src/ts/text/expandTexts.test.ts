// @vitest-environment jsdom
import fc from 'fast-check'
import { flushSync } from 'svelte'
import { toStore } from 'svelte/store'
import { beforeEach, describe, expect, it, vi } from 'vitest'

const app = vi.hoisted(() => {
    const app = { evaluate: (_request: Record<string, any>): unknown => { throw new Error('no answer') }, sent: [] as string[][] }
    const invoke = async (command: string, { request }: { request: Record<string, any> }) => {
        // The count of a text tells it from any other of these tests.
        const count = (text: string) => [...text].reduce((total, char, index) => total + char.charCodeAt(0) * (index + 1), 0)
        if (command === 'tokenize_batch') return { mode: request.mode, artifact_fingerprint: request.artifact_fingerprint, counts: request.texts.map(count) }
        if (command !== 'text_cbs') return new Promise(() => {})
        app.sent.push(request.texts.map(({ text }: { text: string }) => text))
        // The core reads no record of the page, so an effect that asks follows nothing the answer read.
        await Promise.resolve()
        return app.evaluate(request)
    }
    Object.assign(window, { __TAURI_INTERNALS__: { invoke, transformCallback: () => 0,
        metadata: { currentWindow: { label: 'main' }, currentWebview: { label: 'main', windowLabel: 'main' } } } })
    return app
})
// The effects of the app's modules start while their import cycle is still loading.
vi.mock('svelte/internal/client', async (original) => ({
    ...await original<typeof import('svelte/internal/client')>(), effect_root: () => () => {},
}))

import { parseChatML } from '../parser/chatML'
import { setDatabaseLite, type Database, type loreBook } from '../storage/database.svelte'
import { createLocalDeviceMarkers } from '../storage/deviceMarkers'
import { loadDeviceSettings } from '../storage/deviceSettings'
import { DBState, selectedCharID, selIdState } from '../stores.svelte'
import * as engine from '../tokenizer'
import * as sibling from '../tokenizer.native'
import { parseChatMLText } from './chatML'
import { selectedTextTarget } from './textService'
import { evaluateTexts } from './webEngine'

const character = () => DBState.db.characters[0]
const chat = () => character().chats[0]

/** Answers as the core does, with the engine the recorded cases compare it with. */
function answer({ texts, consistentChar, tokenizeAccurate }: Record<string, any>, database = DBState.db) {
    const evaluated = evaluateTexts(texts.map(({ text }: { text: string }) => ({ text })), selectedTextTarget(database), {
        consistantChar: consistentChar, tokenizeAccurate,
    })
    return { revision: 1, texts: evaluated.map(({ text }) => ({ text, writes: [], reads: [], untracked: false })) }
}

beforeEach(() => {
    localStorage.clear()
    loadDeviceSettings(createLocalDeviceMarkers(localStorage))
    setDatabaseLite({
        aiModel: 'gpt-5.5', username: 'Rin', personaPrompt: 'Prompt', mainPrompt: 'Main', globalChatVariables: { toggle_a: '1' },
        personas: [{ id: 'other', name: 'Mika', personaPrompt: 'Other', icon: '' }], botPresets: [], enabledModules: ['enabled'],
        modules: [{ id: 'module', name: 'Module', description: '', namespace: 'space' }, { id: 'enabled', name: 'Enabled', description: '' }],
        characters: [{ type: 'character', chaId: 'character', name: 'Aria', desc: 'Description', firstMessage: 'Welcome', alternateGreetings: ['Other'], emotionImages: [], globalLore: [], chatPage: 0,
            chats: [{ id: 'conversation', name: 'Chat', note: '', fmIndex: -1, localLore: [], scriptstate: { $mood: 'calm' }, message: [
                { role: 'user', data: 'first' }, { role: 'char', data: 'second' }, { role: 'user', data: 'third' },
            ] }] }],
    } as unknown as Database)
    selectedCharID.set(0)
    // The app follows the selection in an effect of its stores, which does not run here.
    selIdState.selId = 0
    app.evaluate = (request) => answer(request)
    app.sent = []
})

describe('accurate counts', () => {
    const texts = ['plain', '', '{{slot}}{{user}}{{slot}}', '{{char}} is {{getvar::mood}}', '{{lastmessage}} {{random::a,b}}', 'after']

    it.each([undefined, true])('are those of the web build (consistantChar=%s)', async (consistantChar) => {
        const counted = await sibling.tokenizeAccurateList(texts, consistantChar)
        expect(app.sent).toEqual([['{{user}}{{slot}}', '{{char}} is {{getvar::mood}}', '{{lastmessage}} {{random::a,b}}']])
        expect(counted).toEqual(await engine.tokenizeAccurateList(texts, consistantChar))
        await expect(sibling.tokenizeAccurate(texts[3], consistantChar)).resolves.toBe(counted[3])
    })

    it('read the settings a screen edits', async () => {
        const copy = { ...DBState.db, mainPrompt: 'Edited' } as Database
        app.evaluate = (request) => answer(request, { ...DBState.db, ...JSON.parse(request.target.unsaved).settings })
        const count = await sibling.tokenizeAccurate('{{mainprompt}}', false, copy)
        expect(count).toBe(await engine.tokenizeAccurate('Edited'))
        expect(count).not.toBe(await engine.tokenizeAccurate('{{mainprompt}}'))
    })

    it('take a text the core declines as it is written', async () => {
        app.evaluate = (request) => {
            if (request.texts.some(({ text }: { text: string }) => text.includes('declined'))) throw { code: 'unsupported', name: 'model-info' }
            return answer(request)
        }
        const counted = await sibling.tokenizeAccurateList(['{{user}}', '{{declined}}', '{{char}}'])
        expect(counted).toEqual(await engine.tokenizeAccurateList(['Rin', '{{declined}}', 'Aria']))
        app.evaluate = () => { throw { code: 'failed', name: 'store' } }
        await expect(sibling.tokenizeAccurateList(['{{user}}'])).rejects.toMatchObject({ code: 'failed' })
    })

    const lore: loreBook = { key: 'k', secondkey: '', insertorder: 1, comment: '', content: 'Lore', mode: 'normal', alwaysActive: false, selective: false }
    // A screen counts again when a value its texts show changes.
    const edits: [string, string, () => void][] = [
        ['a new variable', '{{getvar::fresh}}', () => { chat().scriptstate!.$fresh = 'x' }],
        ['a variable', '{{getvar::mood}}', () => { chat().scriptstate!.$mood = 'bright' }],
        ['a toggle', '{{getglobalvar::toggle_a}}', () => { DBState.db.globalChatVariables.toggle_a = '0' }],
        ['a toggle of the chat', '{{getglobalvar::toggle_a}}', () => { chat().GLGlobalVariables = { toggle_a: '2' } }],
        ['a toggle the preset defines', '{{getglobalvar::toggle_new}}', () => { DBState.db.customPromptTemplateToggle = 'new=New' }],
        ['a toggle the character defines', '{{getglobalvar::toggle_new}}', () => { character().customModuleToggle = 'new=New' }],
        ['a toggle an enabled module defines', '{{getglobalvar::toggle_new}}', () => { DBState.db.modules[1].customModuleToggle = 'new=New' }],
        ['the user name', '{{user}}', () => { DBState.db.username = 'Rena' }],
        ['the bound persona', '{{persona}}', () => { chat().bindedPersona = 'other' }],
        ['the persona prompt', '{{persona}}', () => { DBState.db.personaPrompt = 'Changed' }],
        ['the character name', '{{char}}', () => { character().name = 'Aki' }],
        ['the nickname', '{{char}}', () => { character().nickname = 'Aki' }],
        ['a character field', '{{description}}', () => { (character() as { desc: string }).desc = 'Changed' }],
        ['a default variable of the character', '{{getvar::fresh}}', () => { character().defaultVariables = 'fresh=1' }],
        ['a default variable of the preset', '{{getvar::fresh}}', () => { DBState.db.templateDefaultVariables = 'fresh=1' }],
        ['the images of the character', '{{emotionlist}}', () => { character().emotionImages.push(['happy', 'path']) }],
        ['the assets of the character', '{{assetlist}}', () => { (character().additionalAssets ??= []).push(['banner', 'path', 'png']) }],
        ['the lore of the character', '{{lorebook}}', () => { character().globalLore.push(lore) }],
        ['the lore of the chat', '{{lorebook}}', () => { chat().localLore.push(lore) }],
        ['a setting', '{{mainprompt}}', () => { DBState.db.mainPrompt = 'Changed' }],
        ['the model', '{{model}}', () => { DBState.db.aiModel = 'claude-sonnet-4-6' }],
        ['the submodel', '{{axmodel}}', () => { DBState.db.subModel = 'claude-sonnet-4-6' }],
        ['the context size', '{{maxcontext}}', () => { DBState.db.maxContext = 9000 }],
        ['the jailbreak switch', '{{jbtoggled}}', () => { DBState.db.jailbreakToggle = true }],
        ['a module of the app', '{{module_enabled::space}}', () => { DBState.db.enabledModules.push('module') }],
        ['a module of the preset', '{{module_enabled::space}}', () => { DBState.db.moduleIntergration = 'space' }],
        ['a module of the character', '{{module_enabled::space}}', () => { character().modules = ['module'] }],
        ['a module of the chat', '{{module_enabled::space}}', () => { chat().modules = ['module'] }],
        ['the greeting', '{{history}}', () => { character().firstMessage = 'Changed' }],
        ['the last message', '{{lastmessage}}', () => { chat().message[2].data = 'edited' }],
        ['a new message', '{{lastmessageid}}', () => { chat().message.push({ role: 'char', data: 'fourth' }) }],
        ['a reply', '{{lastcharmessage}}', () => { chat().message[1].data = 'edited' }],
        ['any message', '{{history}}', () => { chat().message[0].data = 'edited' }],
        ['a message by its index', '{{previous_chat_log::0}}', () => { chat().message[0].data = 'edited' }],
        ['another greeting', '{{history}}', () => { chat().fmIndex = 0 }],
        ['the chat', '{{lastmessage}}', () => {
            character().chats.push({ ...chat(), id: 'next', message: [{ role: 'user', data: 'next' }] })
            character().chatPage = 1
        }],
    ]
    async function runs(count: typeof sibling.tokenizeAccurateList, text: string, edit: () => void) {
        const pending: Promise<number[]>[] = []
        const stop = toStore(() => count([text])).subscribe((counted) => { pending.push(counted) })
        await Promise.all(pending)
        edit()
        flushSync()
        const counted = await Promise.all(pending)
        stop()
        return counted
    }

    it.each(edits)('follow %s', async (_name, text, edit) => {
        const counted = await runs(sibling.tokenizeAccurateList, text, edit)
        expect(counted).toHaveLength(2)
        expect(counted[1]).not.toEqual(counted[0])
        expect(counted[1]).toEqual(await engine.tokenizeAccurateList([text]))
    })

    it('follow a setting while no character is selected', async () => {
        selectedCharID.set(-1)
        for (const field of ['mainPrompt', 'jailbreak', 'globalNote'] as const) {
            const name = { mainPrompt: 'mainprompt', jailbreak: 'jb', globalNote: 'globalnote' }[field]
            await expect(runs(sibling.tokenizeAccurateList, `{{${name}}}`, () => { DBState.db[field] = 'Changed' }), field).resolves.toHaveLength(2)
        }
    })

    it.each([['a text without CBS', 'plain'], ['a text that shows no message', '{{user}}']])('of %s do not follow the messages', async (_name, text) => {
        const edit = () => { chat().message[2].data = 'edited' }
        await expect(runs(sibling.tokenizeAccurateList, text, edit)).resolves.toHaveLength(1)
        await expect(runs(engine.tokenizeAccurateList, text, edit)).resolves.toHaveLength(1)
    })
})

it('removes the stored result of a ban whose text has no CBS', () => {
    const stored = ['strongBan_a\nb', 'strongBan_{{user}}', 'strongBan_kept']
    for (const { forgetStrongBan } of [engine, sibling]) {
        for (const key of stored) localStorage.setItem(key, '{}')
        for (const text of ['a\\nb', '{{user}}', 'absent']) forgetStrongBan(text)
        expect(stored.filter((key) => localStorage.getItem(key) === null)).toEqual(['strongBan_a\nb'])
    }
})

it('reads the messages of a ChatML text that the web build reads', async () => {
    const part = fc.constantFrom('<|im_start|>', '<|im_end|>', '<|im_sep|>', 'user', 'system', 'assistant', '\n', ' ', 'text', '<Thoughts>', '</Thoughts>',
        '{{user}}', '{{getvar::mood}}')
    await fc.assert(fc.asyncProperty(fc.array(part, { maxLength: 14 }), fc.boolean(), async (parts, opens) => {
        const text = (opens ? '<|im_start|>' : '') + parts.join('')
        expect(await parseChatMLText(text)).toEqual(parseChatML(text))
    }), { numRuns: 400 })
    await expect(parseChatMLText(' <|im_start|>system\nFor {{user}}<|im_end|>\n<|im_start|>assistant<|im_sep|><Thoughts>why</Thoughts>Yes<|im_end|>')).resolves.toEqual([
        { role: 'system', content: 'For Rin', thoughts: [] }, { role: 'assistant', content: 'Yes', thoughts: ['why'] },
    ])
})
