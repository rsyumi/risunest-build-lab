import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { get, writable } from 'svelte/store'
import { language } from 'src/lang'
import { androidSafReservationFixture } from '../../../tests/support/androidSafReservation'

const live = vi.hoisted(() => ({
    session: null as import('../storage/activeConversationSession').ActiveConversationSession | null,
    deferTokenCounts: false,
}))
const native = vi.hoisted(() => ({
    platform: 'web' as 'web' | 'desktop' | 'android' | 'ios',
    invoke: vi.fn(),
    open: vi.fn(),
    save: vi.fn(),
    pick: vi.fn(),
    discard: vi.fn(async () => {}),
    openBytes: vi.fn(),
    readFile: vi.fn(),
}))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() => ({
    runtime: native.platform === 'web' ? 'web' : 'tauri',
    os: native.platform === 'ios' || native.platform === 'android' ? native.platform : 'windows',
})))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), invoke: native.invoke,
}))
vi.mock('@tauri-apps/plugin-dialog', async original => ({
    ...await original<typeof import('@tauri-apps/plugin-dialog')>(), open: native.open, save: native.save,
}))
vi.mock('@tauri-apps/plugin-fs', async () => (await import('../storage/tauriFs.testSupport')).pluginFsModule({
    open: native.openBytes, readFile: native.readFile,
}))
vi.mock('../mobileBackgroundTask', async () => (await import('../mobileBackgroundTask.testSupport')).mobileBackgroundTaskModule())

vi.mock('../parser/chatVar.svelte', () => ({
    getChatVar: vi.fn(),
    setChatVar: vi.fn(),
}))

vi.mock('../stores.svelte', () => ({
    DBState: { db: {} },
    selectedCharID: writable(0),
    ReloadChatPointer: writable({}),
    ScriptDisplayRefreshPointer: writable(0),
}))

vi.mock('../tokenizer', async () => (await import('./tests/sendChatTestHarness')).tokenizerModule({
    tokenize: vi.fn(async (text: string) => text.length),
    deferChatCounts: () => live.deferTokenCounts,
}))

vi.mock('../parser/parser.svelte', async () => (await import('src/ts/parser/parser.testSupport')).parserStubModule({
    risuChatParser: vi.fn((text: string) => text),
}))

vi.mock('../util', async original => ({
    fileAccept: (await original<typeof import('../util')>()).fileAccept,
    findCharacterbyId: vi.fn(),
    pickHashRand: vi.fn(() => 0),
    selectSingleFile: vi.fn(),
    selectMultipleFile: vi.fn(),
}))

vi.mock('../alert', () => ({ alertError: vi.fn(), alertNormal: vi.fn() }))
vi.mock('../globalApi.svelte', () => ({ downloadFile: vi.fn(), saveAsset: vi.fn() }))
vi.mock('./modules', () => ({ getModuleLorebooks: vi.fn(() => []) }))
vi.mock('../storage/persistentDataRuntime.svelte', async (importOriginal) => ({
    ...await importOriginal<typeof import('../storage/persistentDataRuntime.svelte')>(),
    peekActiveConversationSession: () => live.session,
    mutateCharacterDetailFields: vi.fn(async (id, _reason, mutate) => {
        const character = DBState.db.characters.find(character => character.chaId === id)
        if (!character) return false
        mutate({ character })
        return true
    }),
}))
vi.mock('../characters', async (importOriginal) => ({
    ...await importOriginal<typeof import('../characters')>(),
    editSelectedChatList: vi.fn(async (id, _reason, edit) => {
        const character = DBState.db.characters[get(selectedCharID)]
        return character?.chaId === id ? edit(character) !== false : false
    }),
}))

import { DBState, selectedCharID } from '../stores.svelte'
import type { Chat } from '../storage/database.svelte'
import { createConversationSummaryStubFromChat } from '../storage/conversationResidency'
import { ActiveConversationSession } from '../storage/activeConversationSession'
import {
    beginPinnedConversationHistoryOperation,
    createCompatibilityConversationHistorySnapshot,
} from '../storage/conversationHistoryOperation'
import { downloadFile } from '../globalApi.svelte'
// Load lorebook before editorJsonExport reaches it through the util mock's importOriginal cycle.
import * as webLorebook from './lorebook.svelte'
import * as appLorebook from './lorebook.svelte.native'
import { exportRegex, exportTriggers } from './editorJsonExport'
import { importTriggers } from './triggerImport'
import { selectMultipleFile, selectSingleFile } from '../util'
import { alertError, alertNormal } from '../alert'
import { editSelectedChatList } from '../characters'
import { readableFile } from '../storage/tauriFs.testSupport'

const { exportLoreBook, exportLorebookEntries, loadLoreBookV3Prompt } = webLorebook
const lorebook = () => native.platform === 'web' ? webLorebook : appLorebook

describe('lorebook editor import', () => {
    const entries = [{ key: 'Synthetic one', id: 'retained' }, { key: 'Synthetic two', mode: 'child' }]
    const file = { path: '/owned/selection/source', name: 'synthetic.lorebook', bytes: 36, mimeType: 'application/json' }
    const jobId = 'lorebook-1'
    const prepareJob = (entries: unknown[] | (() => unknown[]), state = 'succeeded', format = 'lorebook') => {
        native.invoke.mockImplementation(async (cmd: string) => {
            if (cmd === 'app_paths_roots') return { data: '/owned' }
            if (cmd === 'plugin:ios-native|pick_files') return native.pick(false)
            if (cmd === 'plugin:ios-native|discard_file') return native.discard()
            if (cmd === 'native_file_job_start') return { jobId }
            if (cmd === 'native_file_job_status') return {
                jobId, state: state === 'limit' ? 'failed' : state, kind: 'prepare-content-import', phase: 'complete',
                progress: { completedBytes: file.bytes, completedItems: 1 },
                ...(state === 'failed' && { error: { code: 'invalid-input', message: 'Invalid synthetic lorebook' } }),
                ...(state === 'limit' && { error: { code: `native-${format}-import-limit`, message: 'Synthetic native import budget' } }),
            }
            if (cmd === 'native_file_job_prepared_content') return {
                casSessionId: jobId, format: `${format}-json`, assets: [], metadata: {},
                nativeMapping: { outcome: 'mapped', [format === 'trigger' ? 'triggers' : 'entries']: typeof entries === 'function' ? entries() : entries },
            }
            if (cmd === 'asset_cas_job_release' || cmd === 'native_file_job_forget') return true
            throw new Error(cmd)
        })
    }
    beforeEach(() => {
        selectedCharID.set(0)
        const fixture = (id: string) => ({ type: 'character', chaId: id, globalLore: [], chatPage: 0,
            chats: [{ id: 'original-chat', localLore: [], message: [] }, { id: 'other-chat', localLore: [], message: [] }] })
        DBState.db = { characters: [fixture('First'), fixture('Second')] } as any
        vi.mocked(selectSingleFile).mockReset()
        vi.mocked(alertError).mockClear()
        vi.mocked(editSelectedChatList).mockClear()
        native.open.mockReset()
        native.pick.mockReset()
        native.discard.mockClear()
        native.invoke.mockReset()
        native.save.mockReset()
        vi.mocked(alertNormal).mockClear()
        vi.mocked(downloadFile).mockReset()
        vi.mocked(selectMultipleFile).mockReset()
        native.openBytes.mockReset()
        native.readFile.mockReset()
    })
    afterEach(() => {
        native.platform = 'web'
        selectedCharID.set(0)
        delete window.RisuNativeFileSelection
    })

    const book = (key: string) => ({
        key, secondkey: '', insertorder: 100, comment: '', content: 'Edited', mode: 'normal' as const,
        alwaysActive: false, selective: false,
    })

    test.each(['desktop', 'web'] as const)('appends %s module files in selection order to the republished module', async platform => {
        native.platform = platform
        const target = { id: 'module', name: 'Selected', description: '', lorebook: [book('old')] }
        const other = { ...target, id: 'other', lorebook: [] }
        DBState.db.modules = [target, other]
        const files = [book('z'), book('a')]
        const picker = platform === 'desktop' ? native.open : vi.mocked(selectMultipleFile)
        let choose!: () => void
        const selection = new Promise<void>(resolve => { choose = resolve })
        if (platform === 'desktop') {
            native.open.mockReturnValueOnce(selection.then(() => ['/chosen/z.lorebook', '/chosen/a.json']))
            let index = 0
            prepareJob(() => [files[index++]])
        } else {
            vi.mocked(selectMultipleFile).mockReturnValueOnce(selection.then(() => files.map(entry => ({
                name: entry.key + '.json',
                data: new TextEncoder().encode(JSON.stringify({ type: 'risu', data: [entry] })),
            }))))
        }
        const task = lorebook().importModuleLorebook(target.id)
        await vi.waitFor(() => expect(picker).toHaveBeenCalled())
        DBState.db.modules = [other, { ...target, lorebook: [book('concurrent')] }]
        choose()
        await task
        expect(alertError).not.toHaveBeenCalled()
        expect(DBState.db.modules.map(module => module.lorebook)).toEqual([[], [book('concurrent'), ...files]])
        expect(target.lorebook).toEqual([book('old')])
        if (platform === 'desktop') {
            expect(native.open).toHaveBeenCalledWith(expect.objectContaining({ multiple: true }))
            expect(native.invoke.mock.calls.filter(([cmd]) => cmd === 'native_file_job_start')
                .map(([, args]) => args.request.source.path)).toEqual(['/chosen/z.lorebook', '/chosen/a.json'])
            expect(native.readFile).not.toHaveBeenCalled()
        }
    })

    test('keeps valid Android module entries and releases the full selection after a malformed file', async () => {
        native.platform = 'android'
        window.RisuNativeFileSelection = { pick: native.pick, discard: native.discard }
        const files = ['first', 'invalid', 'last'].map(name => ({ ...file, path: file.path + name, name: name + '.json' }))
        native.pick.mockResolvedValueOnce({ cancelled: false, files })
        DBState.db.modules = [{ id: 'module', name: 'Selected', description: '', lorebook: [book('original')] }]
        prepareJob(() => {
            prepareJob([], 'failed')
            return [book('first')]
        })
        await lorebook().importModuleLorebook('module')
        expect(DBState.db.modules[0].lorebook).toEqual([book('original'), book('first')])
        expect(alertError).toHaveBeenCalledWith(expect.objectContaining({ code: 'invalid-input' }))
        expect(native.pick).toHaveBeenCalledWith(true)
        for (const selected of files) expect(native.discard).toHaveBeenCalledWith(selected.path)
    })

    const sourcePath = '/owned/native-file-jobs/handoffs/risu-download-123e4567-e89b-42d3-a456-426614174004.bin'
    function prepareExport(handoffPath?: string) {
        const chunks: Buffer[] = []
        native.invoke.mockImplementation(async (command, args) => {
            if (command === 'native_download_handoff_create') return sourcePath
            if (command === 'native_download_handoff_append' && args.path === sourcePath) {
                const chunk = Buffer.from(args.chunk, 'base64')
                chunks.push(chunk)
                return args.offset + chunk.length
            }
            if (command === 'native_file_job_start') return { jobId }
            if (command === 'native_file_job_status') return {
                jobId, kind: 'export-editor-json', state: 'succeeded', phase: 'complete',
                progress: { completedBytes: 12, completedItems: 1 },
                result: { revision: 0, sourceBytes: 12, sourceFingerprintKind: 'whole-file-sha256',
                    sourceSha256: 'a'.repeat(64), characterCount: 0, presetCount: 0, warningCodes: [], handoffPath },
            }
            if (command === 'native_file_job_forget' || command === 'native_download_handoff_cleanup') return true
            throw new Error(command)
        })
        return chunks
    }

    test('warns about a partial Android editor export and cleans both files when publication fails', async () => {
        native.platform = 'android'
        const handoffPath = '/owned/native-file-jobs/handoffs/risu-download-123e4567-e89b-42d3-a456-426614174005.bin'
        prepareExport(handoffPath)
        const { bridge } = androidSafReservationFixture()
        bridge.reserveExport.mockImplementation(requestId => {
            window.dispatchEvent(new CustomEvent('risunest-android-saf-reserved', { detail: { requestId } }))
        })
        bridge.copyReservedExport.mockImplementation((requestId, path) => {
            if (path !== handoffPath) throw new Error('Unexpected publication source')
            window.dispatchEvent(new CustomEvent('risu-android-saf-destination', { detail: {
                requestId, state: 'failed', code: 'destination-write-failed', message: 'Storage full',
                warningCodes: ['partial-destination-may-remain'],
            } }))
        })
        window.RisuSafBridge = bridge
        try {
            await exportLorebookEntries([book('Edited')])
            expect(alertError).toHaveBeenCalledWith(`Storage full ${language.screenshotPartialDestinationMayRemain}`)
            expect(alertNormal).not.toHaveBeenCalled()
            for (const path of [sourcePath, handoffPath]) {
                expect(native.invoke).toHaveBeenCalledWith('native_download_handoff_cleanup', { path })
            }
            expect(native.invoke).toHaveBeenCalledWith('native_file_job_forget', { jobId })
            expect(bridge.releaseExport).toHaveBeenCalled()
        } finally {
            delete window.RisuSafBridge
        }
    })

    test.each(['global', 'local', 'module', 'preset', 'globalscript'] as const)(
        'stages the selected %s editor snapshot before later edits and releases it after export', async scope => {
            native.platform = 'desktop'
            const lore = [book('한글🌱'), book('Second')]
            if (scope === 'module') lore[0].content = '한🌱'.repeat(150_000)
            const scripts = [{ type: 'editinput', comment: 'Draft', in: 'a', out: 'b', flag: 'gi' }]
            const regex = scope === 'preset' || scope === 'globalscript'
            const format = regex ? 'regex' : 'lorebook'
            const snapshot = structuredClone(regex ? scripts : lore)
            const character = DBState.db.characters[0]
            if (scope === 'global') character.globalLore = lore
            if (scope === 'local') character.chats[0].localLore = lore
            DBState.db.globalscript = scope === 'globalscript' ? scripts : []
            const destination = '/chosen/edited.json'
            native.save.mockImplementationOnce(async () => {
                lore[0].key = 'Later edit'
                scripts[0].comment = 'Later edit'
                selectedCharID.set(1)
                return destination
            })
            const chunks = prepareExport()
            if (scope === 'module') await exportLorebookEntries(lore)
            else if (scope === 'preset') await exportRegex(scripts)
            else if (scope === 'globalscript') await exportRegex()
            else await exportLoreBook(scope)
            expect(alertError).not.toHaveBeenCalled()
            expect(native.save).toHaveBeenCalledWith(expect.objectContaining({
                defaultPath: regex ? 'regexscript_export.json' : 'lorebook_export.json',
            }))
            expect(native.invoke).toHaveBeenCalledWith('native_file_job_start', { request: {
                kind: 'export-editor-json', format, sourcePath, destination,
            } })
            const staged = Buffer.concat(chunks)
            expect(staged.length).toBe(Buffer.byteLength(JSON.stringify(snapshot)))
            expect(JSON.parse(staged.toString())).toEqual(snapshot)
            expect(native.invoke).toHaveBeenCalledWith('native_download_handoff_cleanup', { path: sourcePath })
            expect(alertNormal).toHaveBeenCalled()
        },
    )

    test('round trips native trigger drafts through editor jobs', async () => {
        native.platform = 'desktop'
        const path = '/chosen/triggers.json'
        const snapshot = [
            { comment: '첫째', type: 'manual', conditions: [], effect: [], extra: { test: 1 } },
            { comment: null, type: false, conditions: [], effect: [] },
        ]
        native.open.mockResolvedValueOnce(path)
        prepareJob(structuredClone(snapshot), 'succeeded', 'trigger')
        const drafts = await importTriggers()
        expect(drafts).toEqual(snapshot)
        expect(native.invoke).toHaveBeenCalledWith('native_file_job_start', { request: {
            kind: 'prepare-content-import', source: { type: 'desktopPath', path },
            displayName: 'triggers.json', importDestination: 'triggerJson',
        } })
        expect(native.invoke).toHaveBeenCalledWith('asset_cas_job_release', { sessionId: jobId, outcome: 'aborted' })
        expect(native.readFile).not.toHaveBeenCalled()

        const chunks = prepareExport()
        const destination = '/chosen/export.json'
        native.save.mockImplementationOnce(async () => {
            drafts[0].comment = 'Later edit'
            return destination
        })
        await exportTriggers(drafts)
        expect(native.save).toHaveBeenCalledWith(expect.objectContaining({ defaultPath: expect.stringMatching(/^triggers-\d+\.json$/) }))
        expect(native.invoke).toHaveBeenCalledWith('native_file_job_start', { request: {
            kind: 'export-editor-json', format: 'trigger', sourcePath, destination,
        } })
        const staged = Buffer.concat(chunks).toString()
        expect(staged).toBe(JSON.stringify(snapshot, null, 2))
        expect(native.invoke).toHaveBeenCalledWith('native_download_handoff_cleanup', { path: sourcePath })
        expect(alertNormal).not.toHaveBeenCalled()
        expect(alertError).not.toHaveBeenCalled()
    })

    test('reads trigger bytes only on the native trigger limit', async () => {
        native.platform = 'desktop'
        const rows = [{ comment: 'Fallback', type: 'manual', conditions: [], effect: [] }]
        const path = '/chosen/triggers.json'
        native.open.mockResolvedValue(path)
        native.readFile.mockResolvedValue(new TextEncoder().encode('\ufeff' + JSON.stringify(rows)))
        prepareJob([], 'cancelled', 'trigger')
        expect(await importTriggers()).toEqual([])
        expect(native.readFile).not.toHaveBeenCalled()
        prepareJob([], 'limit', 'trigger')
        expect(await importTriggers()).toEqual(rows)
        expect(native.readFile).toHaveBeenCalledWith(path)

        const invalid = [...rows, { type: 'manual', conditions: [], effect: [] }]
        native.readFile.mockResolvedValueOnce(new TextEncoder().encode(JSON.stringify(invalid)))
        expect(await importTriggers()).toEqual([])
    })

    test('cancels desktop editor export without publishing or announcing success', async () => {
        native.platform = 'desktop'
        native.save.mockResolvedValueOnce(null)
        await exportLoreBook('global')
        expect(native.save).toHaveBeenCalled()
        expect(native.invoke).not.toHaveBeenCalledWith('native_file_job_start', expect.anything())
        expect(alertNormal).not.toHaveBeenCalled()
        expect(alertError).not.toHaveBeenCalled()
    })

    test('downloads the web editor envelopes with their original filenames', async () => {
        const lore = [book('Selected')]
        const scripts = [{ type: 'editinput', comment: 'Draft', in: 'a', out: 'b' }]
        vi.mocked(downloadFile).mockResolvedValue(true)
        await exportLorebookEntries(lore)
        await exportRegex(scripts)
        expect(vi.mocked(downloadFile).mock.calls.map(([name, data]) => [name, JSON.parse(Buffer.from(data as Uint8Array).toString())])).toEqual([
            ['lorebook_export.json', { type: 'risu', ver: 1, data: lore }],
            ['regexscript_export.json', { type: 'regex', data: scripts }],
        ])
        expect(native.invoke).not.toHaveBeenCalled()
    })

    test.each([
        ['web', 'global'], ['web', 'local'], ['desktop', 'global'], ['desktop', 'local'],
        ['android', 'global'], ['ios', 'local'],
    ] as const)('imports %s %s lore into the original ID after list replacement and reorder', async (platform, mode) => {
        native.platform = platform
        const mobile = platform === 'android' || platform === 'ios'
        const path = mobile ? file.path : '/chosen/synthetic.lorebook'
        const picker = platform === 'web' ? vi.mocked(selectSingleFile) : mobile ? native.pick : native.open
        let choose!: () => void
        const choice = new Promise<void>(resolve => { choose = resolve })
        if (platform === 'web') {
            vi.mocked(selectSingleFile).mockReturnValueOnce(choice.then(() => ({
                name: file.name, data: new TextEncoder().encode(JSON.stringify({ type: 'risu', data: entries })),
            })))
        } else {
            const nativePicker = mobile ? native.pick : native.open
            nativePicker.mockReturnValueOnce(choice.then(() => mobile ? { cancelled: false, files: [file] } : path))
        }
        if (platform === 'android') window.RisuNativeFileSelection = { pick: native.pick, discard: native.discard }
        prepareJob(entries)
        const pending = lorebook().importLoreBook(mode)
        await vi.waitFor(() => expect(picker).toHaveBeenCalledOnce())
        DBState.db.characters = DBState.db.characters.map(character => structuredClone(character)).reverse()
        DBState.db.characters[1].chats.reverse()
        selectedCharID.set(1)
        choose()
        await pending
        const original = DBState.db.characters[1]
        const lore = mode === 'global' ? original.globalLore : original.chats.find(chat => chat.id === 'original-chat')!.localLore
        expect(lore).toEqual(entries)
        expect(original.chats.find(chat => chat.id === 'other-chat')!.localLore).toEqual([])
        expect(DBState.db.characters[0].globalLore).toEqual([])
        expect(DBState.db.characters[0].chats.every(chat => chat.localLore.length === 0)).toBe(true)
        expect(alertError).not.toHaveBeenCalled()
        if (platform === 'web') {
            expect(native.invoke).not.toHaveBeenCalled()
        } else {
            expect(selectSingleFile).not.toHaveBeenCalled()
            expect(native.openBytes).not.toHaveBeenCalled()
            expect(native.readFile).not.toHaveBeenCalled()
            expect(native.invoke).toHaveBeenCalledWith('native_file_job_start', { request: {
                kind: 'prepare-content-import', source: { type: 'desktopPath', path },
                displayName: file.name, importDestination: 'lorebookJson',
            } })
            expect(native.invoke).toHaveBeenCalledWith('asset_cas_job_release', { sessionId: jobId, outcome: 'aborted' })
            if (mobile) expect(native.discard).toHaveBeenCalledOnce()
        }
    })

    test('leaves both chats untouched when the local import target becomes a summary during selection', async () => {
        native.platform = 'desktop'
        const character = DBState.db.characters[0]
        const original = character.chats[0]
        original.localLore = [book('Saved')]
        character.chats[1].localLore = [book('Selected')]
        native.open.mockImplementationOnce(async () => {
            character.chatPage = 1
            character.chats[0] = createConversationSummaryStubFromChat(character.chaId, original, 0)
            return '/chosen/synthetic.lorebook'
        })
        prepareJob(entries)
        let draft: Chat[] = []
        vi.mocked(editSelectedChatList).mockImplementationOnce(async (_id, _reason, edit) => {
            // Windowed edits spread the chats, dropping the non-enumerable summary marker.
            draft = character.chats.map(chat => ({ ...chat }))
            return edit({ ...character, chats: draft }) !== false
        })

        await lorebook().importLoreBook('local')

        expect(draft.map(chat => chat.localLore)).toEqual([[], [book('Selected')]])
        expect(character.chats.map(chat => chat.localLore)).toEqual([[], [book('Selected')]])
        expect(original.localLore).toEqual([book('Saved')])
        expect(alertError).not.toHaveBeenCalled()
    })

    test.each(['desktop', 'android'] as const)('reuses the selected %s path after a native budget refusal', async platform => {
        native.platform = platform
        const bytes = new TextEncoder().encode(JSON.stringify({ type: 'risu', data: entries }))
        const handle = readableFile(bytes)
        const path = platform === 'android' ? file.path : '/chosen/synthetic.lorebook'
        prepareJob([], 'limit')
        if (platform === 'android') {
            window.RisuNativeFileSelection = { pick: native.pick, discard: native.discard }
            native.pick.mockResolvedValue({ cancelled: false, files: [{ ...file, bytes: bytes.length }] })
            native.openBytes.mockImplementation(async () => {
                expect(native.discard).not.toHaveBeenCalled()
                return handle
            })
        } else {
            native.open.mockResolvedValue(path)
            native.readFile.mockResolvedValue(bytes)
        }
        await lorebook().importLoreBook('local')
        expect(DBState.db.characters[0].chats[0].localLore).toEqual(entries)
        expect(selectSingleFile).not.toHaveBeenCalled()
        expect(alertError).not.toHaveBeenCalled()
        expect(native.invoke).toHaveBeenCalledWith('native_file_job_forget', { jobId })
        expect(native.invoke.mock.calls.map(([command]) => command)).not.toContain('native_file_job_prepared_content')
        if (platform === 'android') {
            expect(native.pick).toHaveBeenCalledExactlyOnceWith(false)
            expect(native.openBytes).toHaveBeenCalledExactlyOnceWith(path, { read: true })
            expect(handle.close).toHaveBeenCalledBefore(native.discard)
            expect(native.discard).toHaveBeenCalledExactlyOnceWith(path)
        } else {
            expect(native.open).toHaveBeenCalledOnce()
            expect(native.readFile).toHaveBeenCalledExactlyOnceWith(path)
        }
    })

    test.each(['picker cancelled', 'empty', 'failed', 'cancelled', 'removed chat'] as const)('does not append after %s', async outcome => {
        native.platform = 'desktop'
        native.open.mockImplementationOnce(async () => {
            if (outcome === 'removed chat') DBState.db.characters[0].chats.shift()
            return outcome === 'picker cancelled' ? null : '/chosen/synthetic.lorebook'
        })
        prepareJob(outcome === 'empty' ? [] : entries, outcome === 'failed' || outcome === 'cancelled' ? outcome : 'succeeded')
        await lorebook().importLoreBook('local')
        expect(DBState.db.characters[0].chats.flatMap(chat => chat.localLore)).toEqual([])
        if (outcome !== 'removed chat') expect(editSelectedChatList).not.toHaveBeenCalled()
        expect(native.readFile).not.toHaveBeenCalled()
        if (outcome === 'failed') expect(alertError).toHaveBeenCalledWith(expect.objectContaining({ code: 'invalid-input' }))
        else expect(alertError).not.toHaveBeenCalled()
        if (outcome === 'picker cancelled') expect(native.invoke).not.toHaveBeenCalled()
        else expect(native.invoke).toHaveBeenCalledWith('native_file_job_forget', { jobId })
    })
})

type Lore = {
    key: string
    content: string
    comment?: string
    alwaysActive?: boolean
    secondkey?: string
    selective?: boolean
    useRegex?: boolean
    insertorder?: number
    mode?: 'normal' | 'child'
    id?: string
}

function setLorebook(lore: Lore[], messages = [{ role: 'user', data: '' }], tokenBudget = 10_000) {
    DBState.db = {
        username: 'User',
        loreBookDepth: 10,
        loreBookToken: tokenBudget,
        characters: [{
            name: 'Char',
            chatPage: 0,
            globalLore: lore.map((entry) => ({
                comment: '',
                alwaysActive: false,
                secondkey: '',
                selective: false,
                insertorder: 100,
                mode: 'normal',
                ...entry,
            })),
            chats: [{ localLore: [], message: messages }],
            loreSettings: { recursiveScanning: true },
        }],
    } as never
}

async function activePrompts() {
    const character = DBState.db.characters[0]
    const operation = createCompatibilityConversationHistorySnapshot({
        characterId: character.chaId ?? 'character-test',
        conversationId: character.chats[0].id ?? 'conversation-test',
        messages: character.chats[0].message,
        storeRevision: 0,
    })
    try {
        const result = await loadLoreBookV3Prompt(operation)
        return result.actives.map((active) => active.prompt)
    } finally {
        operation.dispose()
    }
}

beforeEach(() => {
    vi.restoreAllMocks()
    live.session = null
    live.deferTokenCounts = false
})

describe('loadLoreBookV3Prompt characterization', () => {
    test('normalizes case, comments, and spaces for partial matching', async () => {
        setLorebook(
            [{ key: 'alpha beta', content: 'matched' }],
            [{ role: 'user', data: 'ALPHA{{// hidden}} beta' }],
        )

        await expect(activePrompts()).resolves.toEqual(['matched'])
    })

    test('uses split(\' \') semantics for full-word matching', async () => {
        setLorebook(
            [
                { key: 'alpha', content: 'space-match' },
                { key: 'beta', content: '@@match_full_word\ntab-no-match' },
            ],
            [{ role: 'user', data: 'alpha  beta\tgamma' }],
        )

        await expect(activePrompts()).resolves.toEqual(['space-match'])
    })

    test('requires selective keys and rejects entries with matching negative keys', async () => {
        setLorebook(
            [
                { key: 'alpha', secondkey: 'beta', selective: true, content: 'selective' },
                { key: 'alpha', content: '@@exclude_keys gamma\nnegative' },
            ],
            [{ role: 'user', data: 'alpha beta gamma' }],
        )

        await expect(activePrompts()).resolves.toEqual(['selective'])
    })

    test('makes recursive prompts visible in activation order unless recursive search is disabled', async () => {
        setLorebook(
            [
                { key: 'alpha', content: 'beta' },
                { key: 'beta', content: 'recursive' },
                { key: 'beta', content: '@@no_recursive_search\nnot-recursive' },
            ],
            [{ role: 'user', data: 'alpha' }],
        )

        await expect(activePrompts()).resolves.toEqual(['recursive', 'beta'])
    })

    test.each([false, true])('applies priority before token budget and insertion order afterward (counted after the loop: %s)', async (deferred) => {
        live.deferTokenCounts = deferred
        setLorebook(
            [
                { key: 'alpha', content: '@@priority 10\nAAAA', insertorder: 1 },
                { key: 'alpha', content: '@@priority 0\nBBBB', insertorder: 200 },
            ],
            [{ role: 'user', data: 'alpha' }],
            4,
        )

        await expect(activePrompts()).resolves.toEqual(['AAAA'])
    })

    test('matches repeated global and sticky regex tests and skips invalid flags', async () => {
        setLorebook(
            [
                { key: '/foo/g', useRegex: true, content: 'global-one' },
                { key: '/foo/g', useRegex: true, content: 'global-two' },
                { key: '/foo/y', useRegex: true, content: 'sticky-one' },
                { key: '/foo/y', useRegex: true, content: 'sticky-two' },
                { key: '/foo/z', useRegex: true, content: 'invalid' },
                { key: 'alpha', content: 'after-invalid' },
            ],
            [{ role: 'user', data: 'foo alpha' }],
        )

        await expect(activePrompts()).resolves.toEqual([
            'after-invalid',
            'sticky-two',
            'sticky-one',
            'global-two',
            'global-one',
        ])
    })

    test.each([
        { case: 'a message without a slash', key: '/alpha beta/i', messages: ['ALPHA BETA'], activates: true },
        { case: 'a flagless pattern', key: '/alpha/', messages: ['alpha'], activates: true },
        { case: 'a match in a later message', key: '/alpha/i', messages: ['beta', 'ALPHA'], activates: true },
        { case: 'a match of the second key', key: '/absent/,/alpha/', messages: ['alpha'], activates: true },
        { case: 'a key without slashes', key: 'alpha', messages: ['alpha'], activates: false },
        { case: 'an invalid pattern', key: '/alpha(/,/alpha/', messages: ['alpha'], activates: false },
    ])('activates a regex entry for $case: $activates', async ({ key, messages, activates }) => {
        setLorebook(
            [{ key, useRegex: true, content: 'regex-entry' }],
            messages.map((data) => ({ role: 'user', data })),
        )

        await expect(activePrompts()).resolves.toEqual(activates ? ['regex-entry'] : [])
    })

    test('normalizes each depth view once', async () => {
        setLorebook([
            { key: 'alpha', content: 'one' },
            { key: 'alpha', content: 'two' },
            { key: 'alpha', content: 'three' },
        ], [{ role: 'user', data: 'ALPHA' }])
        const lowerCase = vi.spyOn(String.prototype, 'toLocaleLowerCase')

        await expect(activePrompts()).resolves.toEqual(['three', 'two', 'one'])
        expect(lowerCase).toHaveBeenCalledTimes(11)
    })

    test('compiles each exact slash regex once per invocation', async () => {
        setLorebook([
            { key: '/foo/g', useRegex: true, content: 'one' },
            { key: '/foo/g', useRegex: true, content: 'two' },
            { key: '/foo/g', useRegex: true, content: 'three' },
        ], [{ role: 'user', data: '/foo' }])
        const NativeRegExp = globalThis.RegExp
        let constructorCalls = 0
        vi.stubGlobal('RegExp', new Proxy(NativeRegExp, {
            construct(target, args, newTarget) {
                constructorCalls += 1
                return Reflect.construct(target, args, newTarget)
            },
        }))

        await expect(activePrompts()).resolves.toEqual(['three', 'two', 'one'])
        expect(constructorCalls).toBe(1)
    })

    test('commits match flags through the session that owns the selected conversation', async () => {
        setLorebook(
            [{
                key: 'alpha',
                content: '@@keep_activate_after_match\n@@dont_activate_after_match\nflagged',
                id: 'flagged',
            }],
            [{ role: 'user', data: 'alpha' }],
        )
        const conversation = DBState.db.characters[0].chats[0]
        // A live session owns an identified conversation of the selected character.
        DBState.db.characters[0].chaId = 'character-test'
        conversation.id = 'conversation-test'
        const session = new ActiveConversationSession({
            characterId: 'character-test',
            conversationId: 'conversation-test',
            conversation,
            storeRevision: 0,
        })
        live.session = session

        await expect(activePrompts()).resolves.toEqual(['flagged'])
        expect(session.version).toBe(2)
        expect(session.readChatVariable('__internal_ka_flagged')).toBe('true')
        expect(session.readChatVariable('__internal_da_flagged')).toBe('true')
    })

    test('sets no match flag for an entry whose count fails while counts are deferred', async () => {
        live.deferTokenCounts = true
        setLorebook(
            [{
                key: 'alpha',
                content: '@@keep_activate_after_match\n@@dont_activate_after_match\nflagged',
                id: 'flagged',
            }],
            [{ role: 'user', data: 'alpha' }],
        )
        const conversation = DBState.db.characters[0].chats[0]
        DBState.db.characters[0].chaId = 'character-test'
        conversation.id = 'conversation-test'
        const session = new ActiveConversationSession({
            characterId: 'character-test',
            conversationId: 'conversation-test',
            conversation,
            storeRevision: 0,
        })
        live.session = session
        const { tokenize } = await import('../tokenizer')
        vi.mocked(tokenize).mockRejectedValueOnce(new Error('synthetic count failure'))

        await expect(activePrompts()).rejects.toThrow('synthetic count failure')
        expect(session.readChatVariable('__internal_ka_flagged')).toBeUndefined()
        expect(session.readChatVariable('__internal_da_flagged')).toBeUndefined()
    })

    test.each([true, false])('does not carry match flags from an earlier entry (activated: %s)', async (matched) => {
        setLorebook([
            { key: matched ? 'alpha' : 'absent', content: '@@keep_activate_after_match\n@@dont_activate_after_match\nflagged', id: 'flagged' },
            { key: 'alpha', content: 'plain', id: 'plain' },
        ], [{ role: 'user', data: 'alpha' }])
        const conversation = DBState.db.characters[0].chats[0]
        live.session = new ActiveConversationSession({
            characterId: 'character-test', conversationId: 'conversation-test', conversation, storeRevision: 0,
        })
        await activePrompts()
        expect(live.session.readChatVariable('__internal_ka_plain')).toBeUndefined()
        expect(live.session.readChatVariable('__internal_da_plain')).toBeUndefined()
    })

    test('reads lore depth from the pinned operation instead of the live DBState array', async () => {
        setLorebook(
            [{ key: 'pinned', content: 'matched-pinned-history' }],
            [{ role: 'user', data: 'live value does not match' }],
        )
        DBState.db.characters[0].loreSettings.scanDepth = 2
        const conversation: Chat = {
            id: 'conversation-pinned',
            name: 'Pinned',
            note: '',
            localLore: [],
            message: [
                { role: 'user', data: 'older' },
                { role: 'char', data: 'pinned' },
            ],
        }
        const session = new ActiveConversationSession({
            characterId: 'character-pinned',
            conversationId: 'conversation-pinned',
            conversation,
            storeRevision: 8,
        })
        const readLatest = vi.spyOn(session, 'readLatest')
        const operation = beginPinnedConversationHistoryOperation(session)

        try {
            const result = await loadLoreBookV3Prompt(operation)
            expect(result.actives.map((active) => active.prompt)).toEqual([
                'matched-pinned-history',
            ])
            expect(readLatest).toHaveBeenCalledTimes(1)
            expect(readLatest).toHaveBeenCalledWith(2)
            expect(session.pinCount('prompt')).toBe(1)
        } finally {
            operation.dispose()
        }
        expect(session.pinCount('prompt')).toBe(0)
    })
})
