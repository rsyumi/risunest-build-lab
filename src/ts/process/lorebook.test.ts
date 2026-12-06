import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { get, writable } from 'svelte/store'

const live = vi.hoisted(() => ({
    session: null as import('../storage/activeConversationSession').ActiveConversationSession | null,
    deferTokenCounts: false,
}))
const native = vi.hoisted(() => ({
    platform: 'web' as 'web' | 'desktop' | 'android' | 'ios',
    invoke: vi.fn(),
    open: vi.fn(),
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
    ...await original<typeof import('@tauri-apps/plugin-dialog')>(), open: native.open,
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
}))

vi.mock('../alert', () => ({ alertError: vi.fn(), alertNormal: vi.fn() }))
vi.mock('../globalApi.svelte', () => ({ downloadFile: vi.fn(), saveAsset: vi.fn() }))
vi.mock('./modules', () => ({ getModuleLorebooks: vi.fn(() => []) }))
vi.mock('../storage/persistentDataRuntime.svelte', async (importOriginal) => ({
    ...await importOriginal<typeof import('../storage/persistentDataRuntime.svelte')>(),
    peekActiveConversationSession: () => live.session,
    mutatePersistentCharacterDetail: vi.fn(async (id, _reason, mutate) => {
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
import { ActiveConversationSession } from '../storage/activeConversationSession'
import {
    beginPinnedConversationHistoryOperation,
    createCompatibilityConversationHistorySnapshot,
} from '../storage/conversationHistoryOperation'
import { importLoreBook, loadLoreBookV3Prompt } from './lorebook.svelte'
import { selectSingleFile } from '../util'
import { alertError } from '../alert'
import { editSelectedChatList } from '../characters'
import { readableFile } from '../storage/tauriFs.testSupport'

describe('lorebook editor import', () => {
    const entries = [{ key: 'Synthetic one', id: 'retained' }, { key: 'Synthetic two', mode: 'child' }]
    const file = { path: '/owned/selection/source', name: 'synthetic.lorebook', bytes: 36, mimeType: 'application/json' }
    const jobId = 'lorebook-1'
    const prepareJob = (entries: unknown[], state = 'succeeded') => {
        native.invoke.mockImplementation(async (cmd: string) => {
            if (cmd === 'app_paths_roots') return { data: '/owned' }
            if (cmd === 'plugin:ios-native|pick_files') return native.pick(false)
            if (cmd === 'plugin:ios-native|discard_file') return native.discard()
            if (cmd === 'native_file_job_start') return { jobId }
            if (cmd === 'native_file_job_status') return {
                jobId, state: state === 'limit' ? 'failed' : state, kind: 'prepare-content-import', phase: 'complete',
                progress: { completedBytes: file.bytes, completedItems: 1 },
                ...(state === 'failed' && { error: { code: 'invalid-input', message: 'Invalid synthetic lorebook' } }),
                ...(state === 'limit' && { error: { code: 'native-lorebook-import-limit', message: 'Synthetic native import budget' } }),
            }
            if (cmd === 'native_file_job_prepared_content') return {
                casSessionId: jobId, format: 'lorebook-json', assets: [], metadata: {},
                nativeMapping: { outcome: 'mapped', entries },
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
        native.openBytes.mockReset()
        native.readFile.mockReset()
    })
    afterEach(() => {
        native.platform = 'web'
        selectedCharID.set(0)
        delete window.RisuNativeFileSelection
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
        const pending = importLoreBook(mode)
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
        await importLoreBook('local')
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
        await importLoreBook('local')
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
