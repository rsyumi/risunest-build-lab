import { readFileSync } from 'node:fs'
import { afterEach, expect, it, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'
import { writable } from 'svelte/store'
import { language } from 'src/lang'
import { DBState } from 'src/ts/stores.svelte'
import { tokenizePreset } from 'src/ts/process/prompt'
import { getCharToken } from 'src/ts/tokenizer'
import { alertError, alertNormal } from 'src/ts/alert'
import { createHypaV3Preset } from 'src/ts/process/memory/hypav3'
import { isLibraryFileOperationReserved, registerLibraryFileOperationGate } from 'src/ts/storage/libraryFileOperation'
import OtherBotSettings from './OtherBotSettings.svelte'

const picker = vi.hoisted(() => ({ native: false, open: vi.fn(), invoke: vi.fn(), readFile: vi.fn() }))
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule(() => ({
    runtime: picker.native ? 'tauri' : 'web', os: 'windows',
})))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), invoke: picker.invoke,
}))
vi.mock('@tauri-apps/plugin-dialog', async original => ({
    ...await original<typeof import('@tauri-apps/plugin-dialog')>(), open: picker.open,
}))
vi.mock('@tauri-apps/plugin-fs', async () => (await import('src/ts/storage/tauriFs.testSupport')).pluginFsModule({
    readFile: picker.readFile,
}))
vi.mock('src/ts/mobileBackgroundTask', async () => (await import('src/ts/mobileBackgroundTask.testSupport')).mobileBackgroundTaskModule())
vi.mock('src/ts/storage/database.svelte', () => ({ getDatabase: () => DBState.db }))
vi.mock('src/ts/stores.svelte', () => {
    const DBState = $state({ db: {} })
    return { DBState, selIdState: { selId: 0 }, selectedCharID: writable(0) }
})
vi.mock('src/ts/process/prompt', () => ({ tokenizePreset: vi.fn() }))
vi.mock('src/ts/tokenizer', async () => (await import('src/ts/tokenizer.testSupport')).tokenizerStubModule({
    getCharToken: vi.fn(),
}))
vi.mock('src/ts/process/transformers', () => ({ runEmbedding: vi.fn() }))
vi.mock('src/ts/process/request/request', () => ({ requestChatData: vi.fn() }))
vi.mock('src/ts/process/webllm', () => ({ chatCompletion: vi.fn(), unloadEngine: vi.fn() }))
vi.mock('src/ts/globalApi.svelte', () => ({ saveAsset: vi.fn(), downloadFile: vi.fn(), globalFetch: vi.fn() }))
vi.mock('src/ts/characters', () => ({ getCharImage: vi.fn(async () => '') }))
vi.mock('src/ts/alert', () => ({ alertError: vi.fn(), alertInput: vi.fn(), alertConfirm: vi.fn(), alertNormal: vi.fn() }))
vi.mock('src/lib/Others/Help.svelte', () => ({ default: () => {} }))
vi.mock('src/lib/UI/GUI/TextAreaInput.svelte', () => ({ default: () => {} }))

let instance: ReturnType<typeof mount> | undefined

function deferred<T>() {
    let resolve!: (value: T) => void
    const promise = new Promise<T>((done) => { resolve = done })
    return { promise, resolve }
}

afterEach(async () => {
    picker.native = false
    vi.clearAllMocks()
    if (instance) await unmount(instance)
    instance = undefined
    document.body.replaceChildren()
})

it('counts the prompt template and the character together for the HypaV3 memory ratio', async () => {
    const template = deferred<number>()
    const character = deferred<{ persistant: number, dynamic: number }>()
    vi.mocked(tokenizePreset).mockReturnValue(template.promise)
    vi.mocked(getCharToken).mockReturnValue(character.promise)
    DBState.db = {
        useLegacyGUI: false,
        hypaV3: true,
        hypaV3PresetId: 0,
        hypaV3Presets: [{ name: 'Default', settings: { recentMemoryRatio: 0.4, similarMemoryRatio: 0.4 } }],
        characters: [{ name: 'Char', chaId: 'char' }],
        promptTemplate: [],
        maxContext: 1000,
        maxResponse: 100,
        loreBookToken: 200,
        supaModelType: 'none',
    } as any
    instance = mount(OtherBotSettings, { target: document.body })

    await vi.waitFor(() => expect(getCharToken).toHaveBeenCalledOnce())
    expect(tokenizePreset).toHaveBeenCalledOnce()
    template.resolve(100)
    character.resolve({ persistant: 50, dynamic: 500 })

    // One minus (100 + 50 + 200 + 100 * 3) / 1000.
    const ratio = () => [...document.querySelectorAll('span')]
        .find((span) => span.textContent === language.hypaV3Settings.maxMemoryTokensRatioLabel)
        ?.nextElementSibling as HTMLInputElement | undefined
    await vi.waitFor(() => expect(ratio()?.value).toBe('0.35'))
})

const path = '/chosen/memory.json'
const settings = { summarizationPrompt: 'write\n{{char}}', maxChatsPerSummary: 7, alwaysToggleOn: true }
const input = { type: 'risu', ver: 99, data: { name: 'Memory', settings: { ...settings, queryChatCount: '8', unknown: 42 } } }
const defaults = JSON.parse(readFileSync('crates/core/formats/src/defaults_constants.json', 'utf8')).hypaV3Settings

async function mountAndUpload() {
    instance = mount(OtherBotSettings, { target: document.body })
    await tick()
    const presets = [...document.querySelectorAll('select')].find(select => select.options[0]?.textContent === 'Default')!
    presets.nextElementSibling!.querySelectorAll('button')[4].click()
}

async function startImport(code?: string, waitingForSync = false) {
    picker.native = true
    const selection = deferred<string | null>()
    picker.open.mockReturnValueOnce(selection.promise)
    picker.invoke.mockImplementation(async (command: string) => {
        if (command === 'native_file_job_start') return { jobId: 'hypa-job' }
        if (command === 'native_file_job_status') return {
            kind: 'prepare-content-import', jobId: 'hypa-job', state: code ? 'failed' : 'succeeded', phase: 'complete',
            progress: { completedBytes: 80, completedItems: 1 },
            ...(code && { error: { code, message: 'Synthetic preset error' } }),
        }
        if (command === 'native_file_job_prepared_content') return {
            casSessionId: 'hypa-job', format: 'hypa-v3-preset-json', assets: [], metadata: {},
            nativeMapping: { outcome: 'mapped', preset: { name: 'Memory', settings: { ...defaults, ...settings } } },
        }
        if (command === 'asset_cas_job_release' || command === 'native_file_job_forget') return true
        throw new Error(command)
    })
    vi.mocked(tokenizePreset).mockResolvedValue(100)
    vi.mocked(getCharToken).mockResolvedValue({ persistant: 50, dynamic: 500 })
    DBState.db = {
        useLegacyGUI: false, hypaV3: true, hypaV3PresetId: 0, hypaV3Presets: [createHypaV3Preset('Default')],
        characters: [{ name: 'Char', chaId: 'char' }], promptTemplate: [], maxContext: 1000,
        maxResponse: 100, loreBookToken: 200, supaModelType: 'none',
    } as any
    await mountAndUpload()
    if (waitingForSync) await vi.waitFor(() => expect(isLibraryFileOperationReserved()).toBe(true))
    else await vi.waitFor(() => expect(picker.open).toHaveBeenCalledOnce())
    return async (file: string | null = path) => {
        selection.resolve(file)
        await vi.waitFor(() => expect(isLibraryFileOperationReserved()).toBe(false))
    }
}

it('appends and selects the prepared HypaV3 preset once', async () => {
    const submit = await startImport()
    DBState.db.hypaV3Presets.push(createHypaV3Preset('Concurrent'))
    await submit()
    expect(DBState.db.hypaV3Presets).toEqual([
        createHypaV3Preset('Default'), createHypaV3Preset('Concurrent'), createHypaV3Preset(input.data.name, input.data.settings),
    ])
    expect(DBState.db.hypaV3PresetId).toBe(2)
    expect(alertNormal).toHaveBeenCalledExactlyOnceWith(language.successImport)
    expect(picker.invoke).toHaveBeenCalledWith('native_file_job_start', { request: {
        kind: 'prepare-content-import', source: { type: 'desktopPath', path },
        displayName: 'memory.json', importDestination: 'hypaV3PresetJson',
    } })
    expect(picker.invoke).toHaveBeenCalledWith('asset_cas_job_release', { sessionId: 'hypa-job', outcome: 'aborted' })
    expect(picker.readFile).not.toHaveBeenCalled()
})

it.each(['save switch', 'unmount'])('discards the pending HypaV3 preset on %s', async change => {
    const submit = await startImport()
    const original = DBState.db
    if (change === 'save switch') {
        DBState.db = { ...original, hypaV3Presets: [createHypaV3Preset('Other')] }
    } else {
        await unmount(instance!)
        instance = undefined
    }
    await submit()
    expect(original.hypaV3Presets).toEqual([createHypaV3Preset('Default')])
    expect(DBState.db.hypaV3Presets).toEqual([createHypaV3Preset(change === 'save switch' ? 'Other' : 'Default')])
    expect(DBState.db.hypaV3PresetId).toBe(0)
    expect(alertNormal).not.toHaveBeenCalled()
})

it('skips a stale HypaV3 picker after waiting for sync', async () => {
    const sync = deferred<void>()
    const unregister = registerLibraryFileOperationGate(() => sync.promise)
    try {
        const submit = await startImport(undefined, true)
        DBState.db = { ...DBState.db, hypaV3Presets: [createHypaV3Preset('Other')] }
        sync.resolve()
        await submit(null)
        expect(picker.open).not.toHaveBeenCalled()
        expect(alertError).not.toHaveBeenCalled()
    } finally {
        sync.resolve()
        unregister()
        picker.open.mockReset()
    }
})

it('reports a busy HypaV3 import to a remounted editor', async () => {
    const sync = deferred<void>()
    const unregister = registerLibraryFileOperationGate(() => sync.promise)
    const submit = await startImport(undefined, true)
    try {
        await unmount(instance!)
        await mountAndUpload()
        await vi.waitFor(() => expect(alertError).toHaveBeenCalledWith(expect.stringContaining('NativeFileOperationBusyError')))
    } finally {
        unregister()
        sync.resolve()
        await submit(null)
        picker.open.mockReset()
    }
    expect(picker.open).not.toHaveBeenCalled()
})

it('ignores a cancelled HypaV3 picker', async () => {
    const submit = await startImport()
    await submit(null)
    expect(picker.invoke).not.toHaveBeenCalled()
    expect(alertError).not.toHaveBeenCalled()
    expect(alertNormal).not.toHaveBeenCalled()
})

it('ignores an invalid HypaV3 envelope', async () => {
    const submit = await startImport('invalid-hypa-preset-file')
    await submit()
    expect(DBState.db.hypaV3Presets).toEqual([createHypaV3Preset('Default')])
    expect(picker.readFile).not.toHaveBeenCalled()
    expect(alertError).not.toHaveBeenCalled()
    expect(alertNormal).not.toHaveBeenCalled()
})

it('imports the selected HypaV3 file through the factory on native limit', async () => {
    const submit = await startImport('native-hypa-preset-import-limit')
    picker.readFile.mockResolvedValueOnce(new TextEncoder().encode(JSON.stringify(input)))
    await submit()
    expect(picker.readFile).toHaveBeenCalledExactlyOnceWith(path)
    expect(DBState.db.hypaV3Presets).toEqual([createHypaV3Preset('Default'), { name: 'Memory', settings: { ...defaults, ...settings } }])
    expect(DBState.db.hypaV3PresetId).toBe(1)
})
