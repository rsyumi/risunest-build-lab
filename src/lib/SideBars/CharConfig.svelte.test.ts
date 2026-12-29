import { zipSync } from 'fflate'
import { imageFixture } from '../../../tests/support/imageFixtures'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'
import { get, writable } from 'svelte/store'
import { languageEnglish } from 'src/lang/en'
import { DBState, CharConfigSubMenu, selectedCharID } from 'src/ts/stores.svelte'
import { isLibraryFileOperationReserved } from 'src/ts/storage/libraryFileOperation'
import CharConfig from './CharConfig.svelte'

const mocks = vi.hoisted(() => ({
    alertError: vi.fn(), selectMultiple: vi.fn(), selectSingle: vi.fn(),
    runtime: vi.fn(), native: false, openFile: vi.fn(), invoke: vi.fn(), readFile: vi.fn(),
    saveAsset: vi.fn(async () => 'assets/synthetic.bin'), mutate: vi.fn(), fileSrc: vi.fn(async () => ''),
    tokenizeAccurateList: vi.fn(async (texts: string[]) => texts.map(() => 1)),
}))
vi.mock('src/ts/stores.svelte', () => {
    const DBState = $state({ db: {} })
    return { DBState, CharConfigSubMenu: writable(4), selectedCharID: writable(0),
        MobileGUI: writable(false), ShowRealmFrameStore: writable(false), hypaV3ModalOpen: writable(false) }
})
vi.mock('src/ts/tokenizer', () => ({ tokenizeAccurateList: mocks.tokenizeAccurateList }))
vi.mock('src/ts/storage/database.svelte', () => ({ getDatabase: () => DBState.db }))
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule(() => ({
    runtime: mocks.native ? 'tauri' : 'web', os: 'windows',
})))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), invoke: mocks.invoke,
}))
vi.mock('@tauri-apps/api/path', async original => ({
    ...await original<typeof import('@tauri-apps/api/path')>(), basename: async (path: string) => path.split('/').at(-1),
}))
vi.mock('@tauri-apps/plugin-dialog', async original => ({
    ...await original<typeof import('@tauri-apps/plugin-dialog')>(), open: mocks.openFile,
}))
vi.mock('@tauri-apps/plugin-fs', async () => (await import('src/ts/storage/tauriFs.testSupport')).pluginFsModule({
    readFile: mocks.readFile,
}))
vi.mock('src/ts/mobileBackgroundTask', async () => (await import('src/ts/mobileBackgroundTask.testSupport')).mobileBackgroundTaskModule())
vi.mock('src/ts/characters', () => ({ getCharImage: vi.fn(async () => ''), addingEmotion: writable(false) }))
vi.mock('src/ts/storage/characterArchive', () => ({ archiveIsAvailable: () => false }))
vi.mock('src/ts/alert', () => ({ alertError: mocks.alertError }))
vi.mock('src/ts/util', async importOriginal => ({ ...await importOriginal<typeof import('src/ts/util')>(), selectMultipleFile: mocks.selectMultiple, selectSingleFile: mocks.selectSingle }))
vi.mock('src/ts/characterCards', () => ({}))
vi.mock('src/ts/process/tts', () => ({}))
vi.mock('src/ts/globalApi.svelte', () => ({ getFileSrc: mocks.fileSrc, saveAsset: mocks.saveAsset }))
vi.mock('src/ts/process/inlayScreen', () => ({}))
vi.mock('src/ts/process/modules', () => ({}))
vi.mock('src/ts/process/scripts', async () => ({
    importRegex: (await import('src/ts/process/regexImport')).importRegex,
}))
vi.mock('src/ts/interchangeability', () => ({}))
vi.mock('src/ts/storage/persistentDataRuntime.svelte', () => ({
    mutateCharacterDetailFields: mocks.mutate,
    getPersistentDataRuntime: mocks.runtime,
    getPersistentStorageAuthorityEpoch: () => 0,
}))
vi.mock('./LoreBook/LoreBookSetting.svelte', () => ({ default: () => {} }))
vi.mock('./Scripts/RegexList.svelte', () => ({ default: () => {} }))
vi.mock('./Scripts/TriggerList.svelte', () => ({ default: () => {} }))
vi.mock('./OnboardingEditor.svelte', () => ({ default: () => {} }))
vi.mock('./Toggles.svelte', () => ({ default: () => {} }))
vi.mock('../UI/GUI/TextAreaInput.svelte', () => ({ default: () => {} }))
vi.mock('../UI/GUI/MultiLangInput.svelte', () => ({ default: () => {} }))
vi.mock('../Others/Help.svelte', () => ({ default: () => {} }))
// The editor itself is covered by ToggleDefinitionEditor.svelte.test.ts; here it exposes what it receives.
const toggleEditor = vi.hoisted(() => ({ props: {} as { value?: unknown, onChange?: (value: string) => void } }))
vi.mock('../UI/ToggleDefinitionEditor.svelte', () => ({
    default: (_anchor: unknown, props: typeof toggleEditor.props) => { toggleEditor.props = props },
}))
vi.mock('src/lib/Gallery/AssetGallery.svelte', () => ({ default: () => {} }))

let instance: ReturnType<typeof mount> | undefined
function deferred<T>() {
    let resolve!: (value: T) => void
    const promise = new Promise<T>(done => { resolve = done })
    return { promise, resolve }
}
async function setup(menu: number) {
    CharConfigSubMenu.set(menu)
    instance = mount(CharConfig, { target: document.body })
    await tick()
}
function button(text: string) {
    return [...document.querySelectorAll<HTMLButtonElement>('button')].find(button => button.textContent?.trim() === text)!
}
beforeEach(() => {
    vi.clearAllMocks()
    mocks.native = false
    mocks.invoke.mockReset()
    mocks.runtime.mockReset()
    mocks.openFile.mockReset()
    mocks.readFile.mockReset()
    mocks.fileSrc.mockReset().mockResolvedValue('')
    selectedCharID.set(0)
    DBState.db = { characters: ['First', 'Second'].map(chaId => ({
        chaId, type: 'character', name: chaId, chatPage: 0, chats: [{ note: '' }],
        customscript: [], additionalAssets: [], emotionImages: [], desc: '', firstMessage: '', ttsMode: '',
    })) } as any
    mocks.mutate.mockImplementation(async (id, _reason, mutate) => {
        const character = DBState.db.characters.find(character => character.chaId === id)
        if (!character) return false
        mutate({ character })
        return true
    })
})
afterEach(async () => {
    if (instance) await unmount(instance)
    instance = undefined
    document.body.replaceChildren()
})

const firstScript = { comment: 'First import', in: 'a', out: 'b', type: 'editinput' }
const secondScript = { comment: 'Second import', in: 'c', out: 'd', type: 'editoutput', flag: 'gi', ableFlag: true, extra: { kept: true } }
const importedScripts = [firstScript, secondScript]
const regexPath = '/chosen/synthetic.json'

function prepareRegexReceipt(scripts: unknown[], code?: string) {
    mocks.invoke.mockImplementation(async (command: string) => {
        if (command === 'native_file_job_start') return { jobId: 'regex-job' }
        if (command === 'native_file_job_status') return {
            kind: 'prepare-content-import', jobId: 'regex-job', state: code ? 'failed' : 'succeeded', phase: 'complete',
            progress: { completedBytes: 34, completedItems: 1 },
            ...(code && { error: { code, message: 'Synthetic regex error' } }),
        }
        if (command === 'native_file_job_prepared_content') return {
            casSessionId: 'regex-job', format: 'regex-json', assets: [], metadata: {},
            nativeMapping: { outcome: 'mapped', scripts },
        }
        if (command === 'asset_cas_job_release' || command === 'native_file_job_forget') return true
        throw new Error(command)
    })
}

it('imports native regex into the current record of the original character after replacement and reorder', async () => {
    const selection = deferred<string>()
    mocks.native = true
    mocks.openFile.mockReturnValueOnce(selection.promise)
    prepareRegexReceipt(importedScripts)
    await setup(4)
    Array.from(document.querySelectorAll<HTMLButtonElement>('button.font-medium')).at(-1)!.click()
    await vi.waitFor(() => expect(mocks.openFile).toHaveBeenCalledOnce())
    const concurrent = { comment: 'Concurrent', in: '', out: '', type: 'editinput' as const }
    DBState.db.characters = [DBState.db.characters[1], { ...DBState.db.characters[0], customscript: [concurrent] }]
    await tick()
    selection.resolve(regexPath)
    await vi.waitFor(() => expect(DBState.db.characters[1].customscript).toEqual([concurrent, ...importedScripts]))
    expect(DBState.db.characters[0].customscript).toEqual([])
    expect(mocks.invoke).toHaveBeenCalledWith('native_file_job_start', { request: {
        kind: 'prepare-content-import', source: { type: 'desktopPath', path: regexPath },
        displayName: 'synthetic.json', importDestination: 'regexJson',
    } })
    expect(mocks.invoke).toHaveBeenCalledWith('asset_cas_job_release', { sessionId: 'regex-job', outcome: 'aborted' })
    expect(mocks.readFile).not.toHaveBeenCalled()
    expect(mocks.selectSingle).not.toHaveBeenCalled()
    expect(mocks.alertError).not.toHaveBeenCalled()
})

it.each(['cancelled', 'empty', 'invalid-regex-file', 'invalid-input', 'native-regex-import-limit'] as const)(
    'handles %s without changing which regex picker or character owns the import', async outcome => {
        mocks.native = true
        mocks.openFile.mockResolvedValueOnce(outcome === 'cancelled' ? null : regexPath)
        prepareRegexReceipt([], outcome === 'cancelled' || outcome === 'empty' ? undefined : outcome)
        mocks.readFile.mockResolvedValueOnce(new TextEncoder().encode(JSON.stringify({ type: 'regex', data: importedScripts })))
        await setup(4)
        Array.from(document.querySelectorAll<HTMLButtonElement>('button.font-medium')).at(-1)!.click()
        await vi.waitFor(() => expect(mocks.openFile).toHaveBeenCalledOnce())
        await vi.waitFor(() => expect(isLibraryFileOperationReserved()).toBe(false))
        expect(DBState.db.characters[1].customscript).toEqual([])
        expect(mocks.selectSingle).not.toHaveBeenCalled()
        if (outcome === 'native-regex-import-limit') {
            await vi.waitFor(() => expect(DBState.db.characters[0].customscript).toEqual(importedScripts))
            expect(mocks.readFile).toHaveBeenCalledExactlyOnceWith(regexPath)
        } else {
            expect(DBState.db.characters[0].customscript).toEqual([])
            expect(mocks.mutate).not.toHaveBeenCalled()
            expect(mocks.readFile).not.toHaveBeenCalled()
        }
        if (outcome === 'cancelled') expect(mocks.invoke).not.toHaveBeenCalled()
        else expect(mocks.invoke).toHaveBeenCalledWith('native_file_job_forget', { jobId: 'regex-job' })
        if (outcome === 'invalid-regex-file') expect(mocks.alertError).toHaveBeenCalledExactlyOnceWith('File invaid or corrupted')
        else if (outcome === 'invalid-input') expect(mocks.alertError).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ code: 'invalid-input' }))
        else expect(mocks.alertError).not.toHaveBeenCalled()
    },
)

it.each(['vits', 'gptsovits'])('applies a pending %s selection to the original character', async (mode) => {
    DBState.db.characters[0].ttsMode = mode
    const selected = deferred<{ name: string; data: Uint8Array }>()
    mocks.selectSingle.mockReturnValue(selected.promise)
    await setup(5)
    if (mode === 'vits') button(languageEnglish.selectModel).click()
    else document.querySelector<HTMLButtonElement>('button.h-10')!.click()
    selectedCharID.set(1)
    await tick()
    selected.resolve(mode === 'vits'
        ? { name: 'voice.zip', data: zipSync({ '/model.onnx': new Uint8Array([1]) }) }
        : { name: 'Synthetic.wav', data: new Uint8Array([1]) })
    await vi.waitFor(() => expect(mocks.mutate).toHaveBeenCalledOnce())
    expect(mocks.mutate.mock.calls[0][0]).toBe('First')
    if (mode === 'vits') {
        expect(DBState.db.characters[0].vits).toEqual({
            name: 'voice.zip', files: { 'model.onnx': 'assets/synthetic.bin' }, id: expect.stringMatching(/^[a-f0-9]{32}$/),
        })
        expect(mocks.invoke).not.toHaveBeenCalled()
    }
    expect((DBState.db.characters[1] as any)[mode === 'vits' ? 'vits' : 'gptSoVitsConfig']).toBeUndefined()
})

it('imports a native VITS ZIP for the original character and refreshes the committed revision', async () => {
    const selection = deferred<string>()
    const path = '/chosen/voice.zip'
    const refresh = vi.fn(async () => ({ kind: 'committed', revision: 8, projection: 'applied' }))
    mocks.native = true
    mocks.openFile.mockReturnValueOnce(selection.promise)
    mocks.runtime.mockReturnValue({
        getStorageAuthorityEpoch: () => 0,
        store: { readLibraryIdentity: async () => 'synthetic-library' },
        capturePersistentMutationToken: async () => ({ revision: 7, mutationGeneration: 1 }),
        acquireDestructiveReplacementFence: async () => ({ revision: 7, refreshCommittedWorkingSet: refresh, release: vi.fn() }),
    })
    let jobId = ''
    let committed = false
    mocks.invoke.mockImplementation(async (command: string, args) => {
        if (command === 'native_file_job_start') {
            jobId = args.request.jobId
            return { jobId }
        }
        if (command === 'native_file_job_finalize') {
            committed = true
            throw new Error('Synthetic lost finalize reply')
        }
        if (command === 'native_file_job_cancel') return 'tooLate'
        if (command === 'native_file_job_status') return {
            kind: 'import-vits-model', jobId, progress: { completedBytes: 128, completedItems: 1 },
            ...(committed
                ? { state: 'succeeded', phase: 'complete', result: { revision: 8, sourceBytes: 128, warningCodes: [] } }
                : { state: 'waitingForInput', phase: 'awaiting-activation' }),
        }
        if (command === 'native_file_job_forget') return true
        throw new Error(command)
    })
    DBState.db.characters[0].ttsMode = 'vits'
    await setup(5)
    button(languageEnglish.selectModel).click()
    await vi.waitFor(() => expect(mocks.openFile).toHaveBeenCalledOnce())
    selectedCharID.set(1)
    await tick()
    selection.resolve(path)
    await vi.waitFor(() => expect(isLibraryFileOperationReserved()).toBe(false))
    expect(mocks.alertError).not.toHaveBeenCalled()
    expect(jobId).toMatch(/^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/)
    expect(mocks.invoke.mock.calls.filter(([command]) => command === 'native_file_job_start')).toHaveLength(1)
    expect(mocks.invoke).toHaveBeenCalledWith('native_file_job_start', { request: {
        kind: 'import-vits-model', jobId, source: { type: 'desktopPath', path }, displayName: 'voice.zip',
        expectedRevision: 7, expectedGeneration: 'synthetic-library', characterId: 'First',
    } })
    expect(mocks.invoke).toHaveBeenCalledWith('native_file_job_finalize', { jobId, expectedRevision: 7 })
    expect(refresh).toHaveBeenCalledExactlyOnceWith(8, expect.objectContaining({
        changeSet: expect.objectContaining({ characterIds: ['First'] }),
    }))
    expect(mocks.invoke).toHaveBeenCalledWith('native_file_job_forget', { jobId })
    expect(mocks.readFile).not.toHaveBeenCalled()
    expect(mocks.selectSingle).not.toHaveBeenCalled()
    expect(mocks.mutate).not.toHaveBeenCalled()
})

it('adds files to the original character after selection changes during asset storage', async () => {
    const saved = deferred<string>()
    mocks.selectMultiple.mockResolvedValueOnce([
        { name: 'synthetic.png', data: imageFixture('png') },
        { name: 'bad.PNG', data: new Uint8Array([1]) },
        { name: 'generic.svg', data: new TextEncoder().encode('<svg/>') },
        { name: 'renamed.PNG', data: imageFixture('webp') },
    ])
    mocks.saveAsset.mockReturnValueOnce(saved.promise)
    await setup(1)
    button(languageEnglish.additionalAssets).click()
    await tick()
    document.querySelector<HTMLButtonElement>('table th button')!.click()
    await vi.waitFor(() => expect(mocks.saveAsset).toHaveBeenCalled())
    selectedCharID.set(1)
    await tick()
    saved.resolve('assets/synthetic.png')
    await vi.waitFor(() => expect(DBState.db.characters[0].additionalAssets.map(asset => [asset[0], asset[2]])).toEqual([['synthetic.png', 'png'], ['generic.svg', 'svg'], ['renamed.PNG', 'webp']]))
    expect(DBState.db.characters[1].additionalAssets).toEqual([])
    expect(mocks.alertError).toHaveBeenCalledWith(`bad.PNG: ${languageEnglish.risuNest.imageFormats.unsupported}`)
})

it('ignores an old asset preview that resolves after character navigation', async () => {
    const oldPreview = deferred<string>()
    const currentPreview = 'data:image/png;base64,Ag=='
    mocks.fileSrc.mockReturnValueOnce(oldPreview.promise).mockResolvedValue(currentPreview)
    DBState.db.useAdditionalAssetsPreview = true
    for (const character of DBState.db.characters) {
        character.additionalAssets = [['Synthetic image', `assets/${character.chaId}.png`, 'png']]
    }
    await setup(1)
    button(languageEnglish.additionalAssets).click()
    await tick()
    selectedCharID.set(1)
    await vi.waitFor(() => expect(document.querySelector('table img')?.getAttribute('src')).toBe(currentPreview))
    oldPreview.resolve('data:image/png;base64,AQ==')
    await tick()
    expect(document.querySelector('table img')?.getAttribute('src')).toBe(currentPreview)
})

it('resolves a large additional-asset list only while its submenu is open and ignores late results', async () => {
    const pending = deferred<string>()
    mocks.fileSrc.mockReturnValue(pending.promise)
    DBState.db.useAdditionalAssetsPreview = true
    DBState.db.characters[0].additionalAssets = Array.from({ length: 300 }, (_, index) => [`synthetic-${index}`, `assets/synthetic-${index}.png`, 'png']) as any
    await setup(4)
    expect(mocks.fileSrc).not.toHaveBeenCalled()
    CharConfigSubMenu.set(1)
    await tick()
    expect(mocks.fileSrc).toHaveBeenCalledTimes(300)
    CharConfigSubMenu.set(4)
    await tick()
    pending.resolve('data:,synthetic-late')
    await tick()
    expect(mocks.fileSrc).toHaveBeenCalledTimes(300)
    expect(document.querySelector('img[src="data:,synthetic-late"]')).toBeNull()
})

it('counts the changed fields together and shows the count of the latest text of each', async () => {
    const counts: Array<{ texts: string[], resolve: (counts: number[]) => void, reject: (error: Error) => void }> = []
    mocks.tokenizeAccurateList.mockImplementation((texts: string[]) => new Promise((resolve, reject) => counts.push({ texts, resolve, reject })))
    const labels = () => [...document.querySelectorAll('span.text-textcolor2.mb-6')].map(span => span.textContent?.trim())
    await setup(0)
    const character = DBState.db.characters[0] as any

    character.desc = 'first draft'
    character.chats[0].note = 'note'
    await tick()
    character.desc = 'second'
    await tick()
    expect(counts.map(({ texts }) => texts)).toEqual([['first draft', 'note'], ['second']])

    counts[1].resolve([6])
    counts[0].resolve([11, 4])
    await vi.waitFor(() => expect(labels()).toEqual([
        `6 ${languageEnglish.tokens}`, `0 ${languageEnglish.tokens}`, `4 ${languageEnglish.tokens}`,
    ]))

    character.desc = 'a text the tokenizer cannot read'
    await tick()
    counts[2].reject(new Error('unreadable'))
    await vi.waitFor(() => expect(labels()[0]).toBe(`? ${languageEnglish.tokens}`))
})

it('offers the asset style with new image handling even when the asset prompt is off', async () => {
    const assetStyle = () => [...document.querySelectorAll('span')].find(span => span.textContent?.trim() === languageEnglish.assetStyle)
    DBState.db.newImageHandlingBeta = true
    DBState.db.characters[0].prebuiltAssetCommand = false
    await setup(1)
    button(languageEnglish.additionalAssets).click()
    await tick()
    const select = assetStyle()!.nextElementSibling as HTMLSelectElement
    expect([...select.options].map(option => option.value)).toEqual(['', 'dynamic'])
    DBState.db.newImageHandlingBeta = false
    await tick()
    expect(assetStyle()).toBeUndefined()
})

it('edits the selected character custom toggles through the toggle editor', async () => {
    DBState.db.characters.forEach(character => Object.assign(character, {
        customModuleToggle: `${character.chaId}=On`, bias: [], alternateGreetings: [], personality: '', scenario: '',
        additionalData: {}, depth_prompt: { depth: 0, prompt: '' },
    }))
    selectedCharID.set(1)
    await setup(2)
    expect(toggleEditor.props.value).toBe('Second=On')
    toggleEditor.props.onChange!('edited=Edited')
    expect(DBState.db.characters.map(character => character.customModuleToggle)).toEqual(['First=On', 'edited=Edited'])
})

it('leaves an edit-protected character only the basic and share tabs, and only removal on the share tab', async () => {
    Object.assign(DBState.db.characters[0], { license: 'private' })
    await setup(3)
    expect(get(CharConfigSubMenu)).toBe(0)
    const tabs = document.querySelectorAll<HTMLButtonElement>('.risu-charconfig-tabs > button')
    expect(tabs).toHaveLength(2)
    tabs[1].click()
    await tick()
    expect(button(languageEnglish.removeCharacter)).toBeDefined()
    expect(button(languageEnglish.shareCloud)).toBeUndefined()
    expect(button(languageEnglish.exportCharacter)).toBeUndefined()
    expect(button(languageEnglish.risuNest.contentUpdate.updateAction)).toBeUndefined()
})
