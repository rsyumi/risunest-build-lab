import { afterEach, expect, it, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'
import { writable } from 'svelte/store'
import { language } from 'src/lang'
import type { Database, botPreset } from 'src/ts/storage/database.svelte'
import { DBState, popUpEditorStore, ScriptDisplayRefreshPointer } from 'src/ts/stores.svelte'
import { observeEffectivePresetDerive, presetMirrorMap, setEffectivePresetBinding } from 'src/ts/storage/effectiveIdentityState'
import { flushPresetEditorEdits, syncPresetEditorTarget } from 'src/ts/storage/presetEditor.svelte'
import { encodeWithTokenizer } from 'src/ts/tokenizer'
import PopupEditor from './PopupEditor.svelte'
import TextEditorPreview from './TextEditorPreview.svelte'

type Answer = { text: string, database: string, answer(text: string): Promise<void>, fail(): Promise<void> }
const app = vi.hoisted(() => {
    const app = { runtime: 'web' as 'web' | 'tauri', answers: [] as Answer[] }
    const invoke = (command: string, { request }: { request?: any } = {}) => new Promise((resolve, reject) => {
        if (command !== 'text_cbs') return
        const settle = async () => { await new Promise((done) => setTimeout(done)) }
        app.answers.push({
            text: request.texts[0].text, database: request.target.unsaved,
            answer: (text) => { resolve({ revision: 1, texts: [{ text, writes: [], reads: [], untracked: false }] }); return settle() },
            fail: () => { reject({ code: 'failed', name: null }); return settle() },
        })
    })
    Object.assign(window, { __TAURI_INTERNALS__: { invoke, transformCallback: () => 0,
        metadata: { currentWindow: { label: 'main' }, currentWebview: { label: 'main', windowLabel: 'main' } } } })
    return app
})
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule(() => ({ runtime: app.runtime, os: 'windows' })))
// The settings window shows.
vi.mock('src/ts/stores.svelte', () => {
    const DBState = $state({ db: {} as Database })
    const popUpEditorStore = $state({ open: true, value: '', mode: 'default' as const, language: 'markdown' })
    return {
        DBState, popUpEditorStore, selIdState: { selId: 0 }, selectedCharID: writable(0), settingsOpen: writable(true),
        ScriptDisplayRefreshPointer: writable(0), CurrentTriggerIdStore: writable(null), MobileGUI: writable(false), MobileGUIStack: writable(0), MobileSideBar: writable(0),
    } satisfies Partial<typeof import('src/ts/stores.svelte')>
})
vi.mock('src/ts/storage/database.svelte', async () => {
    const { DBState } = await import('src/ts/stores.svelte')
    return {
        appVer: '1.0.0', getDatabase: () => DBState.db, getCurrentCharacter: () => DBState.db.characters[0],
        getCurrentChat: () => DBState.db.characters[0]?.chats[0], getEffectivePresetId: () => 'preset',
    } satisfies Partial<typeof import('src/ts/storage/database.svelte')>
})
vi.mock('src/ts/globalApi.svelte', () => ({ aiWatermarkingLawApplies: () => false, getFileSrc: async () => '', globalFetch: vi.fn() }))
vi.mock('src/ts/plugins/plugins.svelte', () => ({ pluginV2: { providerOptions: new Map() } }))
const toggles = vi.hoisted(() => ({ props: undefined as { presetDatabase?: Database, editorPreview?: boolean } | undefined }))
vi.mock('./MonacoEditor.svelte', () => ({ default: () => {} }))
// The toggle list is covered by Toggles.svelte.test.ts; here it exposes the preset it receives.
vi.mock('../SideBars/Toggles.svelte', () => ({ default: (_anchor: unknown, props: typeof toggles.props) => { toggles.props = props } }))

function apply(db: Database, preset: botPreset): void {
    const fields = db as unknown as Record<string, unknown>
    const record = preset as unknown as Record<string, unknown>
    for (const [key, field] of Object.entries(presetMirrorMap)) {
        if (Object.hasOwn(record, field)) fields[key] = $state.snapshot(record[field])
    }
}

let instance: ReturnType<typeof mount> | undefined
afterEach(async () => {
    if (instance) await unmount(instance)
    instance = undefined
    observeEffectivePresetDerive(undefined)
    document.body.replaceChildren()
})

const text = '합성 테스트 문장입니다. Synthetic sentence.'

async function preview(presetEditor: boolean, tokens: number): Promise<[string, string | undefined]> {
    instance = mount(TextEditorPreview, { target: document.body, props: { value: '{{mainprompt}}{{moduleenabled::synthetic}}', presetEditor } })
    await tick()
    const parsed = document.querySelector('[data-text-editor-preview]')!.textContent!
    await vi.waitFor(() => expect(document.body.textContent).toContain(`${language.tokens}: ${tokens}`))
    toggles.props = undefined
    const showToggles = [...document.querySelectorAll('button')].find(button => button.textContent === language.customPromptTemplateToggle)!
    showToggles.click()
    await tick()
    const toggleTemplate = toggles.props?.presetDatabase?.customPromptTemplateToggle
    // The panel leaves out the binding controls other than the toggle binding's save.
    expect(toggles.props?.editorPreview).toBe(true)
    await unmount(instance)
    instance = undefined
    return [parsed, toggleTemplate]
}

it('previews, counts and lists toggles with the preset the settings window edits when opened from it', async () => {
    DBState.db = {
        botPresetsId: 0,
        botPresets: [
            { id: 'selected', name: 'Selected', mainPrompt: text, aiModel: 'gpt4', customPromptTemplateToggle: 'selected=Selected', moduleIntergration: 'synthetic' },
            { id: 'bound', name: 'Bound', mainPrompt: `Bound ${text}`, aiModel: 'gpt4o', customPromptTemplateToggle: 'bound=Bound' },
        ],
        modules: [{ id: 'synthetic-module', name: 'Synthetic module', namespace: 'synthetic', description: '' }],
        characters: [{ chaId: 'synthetic', name: 'Synthetic', chatPage: 0, chats: [{ message: [], scriptstate: {} }] }],
        globalChatVariables: {},
        customTokenizer: 'tik',
        currentPluginProvider: '',
    } as unknown as Database
    observeEffectivePresetDerive({
        beforeDerive: flushPresetEditorEdits,
        afterDerive: (db) => syncPresetEditorTarget(db, apply),
    })
    setEffectivePresetBinding(DBState.db, 'bound', apply)

    // The presets use different tokenizers, so the count shows which model it follows.
    const selectedTokens = (await encodeWithTokenizer(`${text}1`, 'tik')).length
    const boundTokens = (await encodeWithTokenizer(`Bound ${text}0`, 'o200k_base')).length
    expect(selectedTokens).not.toBe(boundTokens)
    // Only the selected preset enables the module.
    expect(await preview(true, selectedTokens)).toEqual([`${text}1`, 'selected=Selected'])
    expect(await preview(false, boundTokens)).toEqual([`Bound ${text}0`, 'bound=Bound'])

    app.runtime = 'tauri'
    try {
        instance = mount(TextEditorPreview, { target: document.body, props: { value: '{{mainprompt}}', presetEditor: true } })
        await vi.waitFor(() => expect(app.answers).toHaveLength(1))
        expect(JSON.parse(app.answers[0].database).settings).toMatchObject({ mainPrompt: text })
    } finally {
        app.runtime = 'web'
    }
})

it('keeps the last text until the app core answers for the newest one, and offers a retry after a failure', async () => {
    app.runtime = 'tauri'
    app.answers.length = 0
    DBState.db = {
        botPresetsId: 0, botPresets: [{ id: 'preset', name: 'Preset' }], mainPrompt: 'Edited prompt', modules: [], customTokenizer: 'tik',
        characters: [{ chaId: 'synthetic', name: 'Synthetic', chatPage: 0, chats: [{ id: 'chat', message: [], scriptstate: {} }] }],
        globalChatVariables: { toggle: '0' },
    } as unknown as Database
    const props = $state({ value: 'one {{toggle}}' })
    const shown = () => document.querySelector('[data-text-editor-preview]')?.textContent
    const last = () => app.answers.at(-1)!
    const asked = (count: number) => vi.waitFor(() => expect(app.answers).toHaveLength(count))
    try {
        instance = mount(TextEditorPreview, { target: document.body, props })
        await asked(1)
        expect(JSON.parse(last().database).settings).toMatchObject({ mainPrompt: 'Edited prompt' })
        await last().answer('one')
        expect(shown()).toBe('one')

        props.value = 'two {{toggle}}'
        await asked(2)
        props.value = 'three {{toggle}}'
        await tick()
        await app.answers[1].answer('two')
        expect(shown()).toBe('one')
        await asked(3)
        await last().answer('three')
        expect([last().text, shown()]).toEqual(['three {{toggle}}', 'three'])

        DBState.db.globalChatVariables.toggle = '1'
        await asked(4)
        await last().answer('three on')
        ScriptDisplayRefreshPointer.set(1)
        await asked(5)
        expect(shown()).toBe('three on')
        await last().fail()
        expect(shown()).toBeUndefined()
        ;[...document.querySelectorAll('button')].find(button => button.textContent === language.hypaV3Modal.retry)!.click()
        await asked(6)
        await last().answer('again')
        expect(shown()).toBe('again')
    } finally {
        app.runtime = 'web'
    }
})

it.each([
    ['the text preview', () => mount(TextEditorPreview, { target: document.body, props: { value: '{{toggle}}' } })],
    ['the popup editor', () => {
        const editor = mount(PopupEditor, { target: document.body })
        ;[...document.querySelectorAll('button')].find(button => button.textContent?.trim() === language.preview)!.click()
        return editor
    }],
])('evaluates %s again when a toggle gets a definition or a value of the chat', async (_name, open) => {
    app.runtime = 'tauri'
    app.answers.length = 0
    popUpEditorStore.value = '{{toggle}}'
    DBState.db = {
        botPresetsId: 0, botPresets: [{ id: 'preset', name: 'Preset' }], modules: [], customTokenizer: 'tik',
        characters: [{ chaId: 'synthetic', name: 'Synthetic', chatPage: 0, chats: [{ id: 'chat', message: [], scriptstate: {} }] }],
        globalChatVariables: {},
    } as unknown as Database
    const evaluated = async (count: number) => {
        await vi.waitFor(() => expect(app.answers).toHaveLength(count))
        await app.answers.at(-1)!.answer(`${count}`)
    }
    try {
        instance = open()
        await evaluated(1)
        DBState.db.customPromptTemplateToggle = 'flag=Flag'
        await evaluated(2)
        DBState.db.characters[0].chats[0].GLGlobalVariables = { toggle_flag: '1' }
        await evaluated(3)
    } finally {
        app.runtime = 'web'
    }
})
