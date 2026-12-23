// @vitest-environment jsdom
import { beforeEach, expect, it, vi } from 'vitest'
import { normalizeDatabaseDefaults, setDatabaseLite, type Database } from '../storage/database.svelte'
import { DBState, selectedCharID } from '../stores.svelte'
import { activateLore, evaluateTexts, renderSafeMarkdown, runEditProcess, selectedTextTarget } from './textService'

// The effects of the app's modules start while their import cycle is still loading.
vi.mock('svelte/internal/client', async (original) => ({
    ...await original<typeof import('svelte/internal/client')>(), effect_root: () => () => {},
}))
vi.mock('../tokenizer', async () => (await import('../process/tests/sendChatTestHarness')).tokenizerModule({ tokenize: async (text: string) => text.length }))

const chat = () => DBState.db.characters[0].chats[0]

beforeEach(() => {
    setDatabaseLite(normalizeDatabaseDefaults({
        username: 'Rin', loreBookDepth: 5, loreBookToken: 100,
        characters: [{
            type: 'character', chaId: 'character', name: 'Aria', chatPage: 0, firstMessage: 'Hi', emotionImages: [], triggerscript: [],
            customscript: [{ comment: '', in: 'cat', out: '{{char}}', type: 'editprocess' }],
            globalLore: [{ key: '', secondkey: '', insertorder: 100, comment: '', content: 'Lore', mode: 'normal', alwaysActive: true, selective: false }],
            chats: [{ id: 'conversation', name: 'Chat', note: '', message: [{ role: 'user', data: 'a' }], scriptstate: { $count: '1' }, localLore: [], fmIndex: -1 }],
        }],
    } as unknown as Database))
    selectedCharID.set(0)
})

it('returns the variable writes of the TypeScript engine without applying them', async () => {
    const [first, second] = await evaluateTexts([{ text: '{{addvar::count::2}}{{setvar::name::{{user}}}}', runVar: true }, { text: '{{getvar::count}} {{getvar::name}}' }])
    expect(first).toEqual({ text: '', writes: [['count', '3'], ['name', 'Rin']] })
    expect(second).toEqual({ text: '3 Rin', writes: [] })
    expect(chat().scriptstate).toEqual({ $count: '1' })
})

it('runs the scripts, the lore and the Markdown of the TypeScript engine', async () => {
    await expect(runEditProcess({ text: 'a cat' })).resolves.toEqual({ text: 'a Aria', edits: [], emotions: [] })
    expect((await activateLore()).actives.map(({ prompt }) => prompt)).toEqual(['Lore'])
    const [html] = await renderSafeMarkdown(['**b** <script>x()</script>'])
    expect(html).toContain('<strong>b</strong>')
    expect(html).not.toContain('script')
})

it('evaluates against the settings a screen edits', async () => {
    const edited = { ...DBState.db, mainPrompt: 'Edited' } as Database
    expect((await evaluateTexts([{ text: '{{mainprompt}}' }], selectedTextTarget(edited)))[0].text).toBe('Edited')
})
