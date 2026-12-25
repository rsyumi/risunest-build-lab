// @vitest-environment jsdom

import { beforeEach, describe, expect, it, onTestFinished, vi } from 'vitest'
import { readFileSync } from 'node:fs'
import allChatsGolden from './storage/tests/fixtures/allChatsExportGolden.json'
import type { NativeFileJobStatus } from './storage/nativeFileJobs'
import type { CommittedApplyOutcome } from './storage/persistentDataRuntime'
import { get } from 'svelte/store'
import { imageFixture } from '../../tests/support/imageFixtures'

const mocks = vi.hoisted(() => ({
    unexpectedNativeRuntimeAccess: () => {
        throw new Error('Unexpected native runtime access in this test')
    },
    database: { characters: [] as any[] },
    nextId: 0,
    navigationGeneration: 0,
    activateCharacter: vi.fn(async (_id?: string, _options?: any) => true),
    deactivateActiveWorkingSet: vi.fn(async () => true),
    getPersistentNavigationGeneration: vi.fn(() => mocks.navigationGeneration),
    fencePersistentNavigation: vi.fn(() => ++mocks.navigationGeneration),
    invalidatePersistentNavigation: vi.fn(() => {
        mocks.navigationGeneration++
    }),
    commitCharacterAddition: vi.fn(async (request: any, _reason: string) => request.install()),
    markPersistentDataDirty: vi.fn(),
    mutatePersistentCharacterDetail: vi.fn(),
    deletePersistentCharacters: vi.fn(),
    materializePersistentDatabaseSnapshotWithRevision: vi.fn(),
    replacePersistentDatabase: vi.fn(),
    readPersistentCharacterDetail: vi.fn(),
    readPersistentCompleteCharacter: vi.fn(),
    readPersistentConversation: vi.fn(),
    replacePersistentCompleteCharacter: vi.fn(),
    reconcilePersistentActiveCharacterIds: vi.fn(),
    captureSelectedConversationTarget: vi.fn((): any => null),
    acquireCompleteConversation: vi.fn(),
    flushPendingData: vi.fn(async (_reason: string) => {}),
    getSelectedConversationMode: vi.fn((): 'complete' | 'windowed' | null => null),
    editWindowedChatList: vi.fn(),
    alertConfirm: vi.fn(async (_options?: unknown) => true),
    alertSelect: vi.fn(async () => '0'),
    presentAlert: vi.fn((_alert: { type: string, msg: string, onSelect?(index: number): void }) => {}),
    alertAddCharacter: vi.fn(async () => 'createfromScratch'),
    alertClear: vi.fn(),
    alertError: vi.fn(),
    alertNormal: vi.fn(),
    alertToast: vi.fn(),
    changeChatTo: vi.fn(async (_idOrIndex?: string | number) => true),
    downloadFile: vi.fn(),
    desktopExport: false,
    authorityEpoch: 0,
    chooseExportDestination: vi.fn<() => Promise<string | null>>(),
    chooseImportSource: vi.fn<() => Promise<string | null>>(),
    readNativeFile: vi.fn<(path: string) => Promise<Uint8Array>>(),
    readLibraryIdentity: vi.fn<() => Promise<string>>(),
    capturePersistentMutationToken: vi.fn(),
    acquireDestructiveReplacementFence: vi.fn(),
    nativeInvoke: vi.fn<(command: string, args?: Record<string, unknown>) => Promise<unknown>>(),
    duplicateRuntime: null as object | null,
    yieldToUi: vi.fn(async () => {}),
    saveImage: vi.fn(async () => 'assets/synthetic.png'),
    saveAsset: vi.fn(async () => 'assets/synthetic.png'),
    selectSingleFile: vi.fn(),
    selectMultipleFile: vi.fn(),
}))

vi.mock('uuid', () => ({
    v4: () => `generated-${++mocks.nextId}`,
}))
vi.mock('./storage/database.svelte', () => ({
    saveImage: mocks.saveImage,
    defaultSdDataFunc: () => ({}),
    getDatabase: (options?: { snapshot?: boolean }) => options?.snapshot
        ? structuredClone(mocks.database)
        : mocks.database,
    getCharacterByIndex: (index: number) => mocks.database.characters[index],
    setCharacterByIndex: (index: number, character: unknown) => {
        mocks.database.characters[index] = character
    },
}))
vi.mock('./alert', () => ({
    alertAddCharacter: mocks.alertAddCharacter,
    alertConfirm: mocks.alertConfirm,
    alertCheckboxConfirm: async (options: unknown) => ({ confirmed: await mocks.alertConfirm(options), checked: true }),
    alertError: mocks.alertError,
    alertToast: mocks.alertToast,
    alertClear: mocks.alertClear,
    alertNormal: mocks.alertNormal,
    alertSelect: mocks.alertSelect,
    alertStore: { set: mocks.presentAlert },
    alertWait: vi.fn(),
}))
vi.mock('./platform', async importOriginal => ({
    ...await importOriginal<typeof import('./platform')>(),
    get isTauri() { return mocks.desktopExport },
    get isTauriDesktop() { return mocks.desktopExport },
}))
vi.mock('@tauri-apps/plugin-dialog', async importOriginal => ({
    ...await importOriginal<typeof import('@tauri-apps/plugin-dialog')>(),
    save: mocks.chooseExportDestination,
    open: mocks.chooseImportSource,
}))
vi.mock('@tauri-apps/plugin-fs', async importOriginal => ({
    ...await importOriginal<typeof import('@tauri-apps/plugin-fs')>(),
    readFile: mocks.readNativeFile,
}))
vi.mock('@tauri-apps/api/core', async importOriginal => ({
    ...await importOriginal<typeof import('@tauri-apps/api/core')>(),
    invoke: mocks.nativeInvoke,
}))
vi.mock('./util', async importOriginal => ({
    ...await importOriginal<typeof import('./util')>(),
    checkNullish: (value: unknown) => value === null || value === undefined,
    findCharacterIndexbyId: vi.fn(),
    selectMultipleFile: mocks.selectMultipleFile,
    selectSingleFile: mocks.selectSingleFile,
}))
vi.mock('./media', () => ({ getImageType: vi.fn() }))
vi.mock('./stores.svelte', async () => {
    const { writable } = await import('svelte/store')
    return {
        DBState: { db: mocks.database },
        MobileGUIStack: writable(0),
        MobileSideBar: writable(0),
        OpenRealmStore: writable(false),
        selectedCharID: writable(-1),
    }
})
vi.mock('./globalApi.svelte', () => ({
    AppendableBuffer: class {},
    changeChatTo: mocks.changeChatTo,
    checkCharOrder: vi.fn(),
    createChatCopyName: (name: string, type: string) => `${name} (${type})`,
    downloadFile: mocks.downloadFile,
    getFileSrc: vi.fn(),
    invalidateAssetSourceCache: vi.fn(),
    saveAsset: mocks.saveAsset,
}))
vi.mock('./process/inlayScreen', () => ({ updateInlayScreen: (value: unknown) => value }))
vi.mock('./parser/parser.svelte', async () => (await import('./parser/parser.testSupport')).parserStubModule())
vi.mock('./translator/translator', () => ({ translateHTML: vi.fn() }))
vi.mock('./mobileBackgroundTask', async () => (await import('./mobileBackgroundTask.testSupport')).mobileBackgroundTaskModule())
vi.mock('./process/index.svelte', async () => ({ doingChat: (await import('./process/generationState')).doingChat }))
vi.mock('./characterCards', () => ({ importCharacter: vi.fn() }))
vi.mock('./pngChunk', () => ({ PngChunk: {} }))
vi.mock('./ui/yieldToUi', () => ({ yieldToUi: mocks.yieldToUi }))
vi.mock('./storage/persistentDataRuntime.svelte', () => ({
    activateCharacter: mocks.activateCharacter,
    acquireDestructiveReplacementFence: mocks.unexpectedNativeRuntimeAccess,
    capturePersistentMutationToken: mocks.unexpectedNativeRuntimeAccess,
    getPersistentDataRuntime: () => {
        if (!mocks.desktopExport) return mocks.unexpectedNativeRuntimeAccess()
        if (mocks.duplicateRuntime) return mocks.duplicateRuntime
        return {
            revision: 0,
            flushPendingData: mocks.flushPendingData,
            store: { readLibraryIdentity: mocks.readLibraryIdentity },
            capturePersistentMutationToken: mocks.capturePersistentMutationToken,
            acquireDestructiveReplacementFence: mocks.acquireDestructiveReplacementFence,
            getStorageAuthorityEpoch: () => mocks.authorityEpoch,
            markCommittedWorkingSetRefreshRequired: vi.fn(),
        }
    },
    getPersistentStorageAuthorityEpoch: () => mocks.authorityEpoch,
    commitCharacterAddition: mocks.commitCharacterAddition,
    deactivateActiveWorkingSet: mocks.deactivateActiveWorkingSet,
    fencePersistentNavigation: mocks.fencePersistentNavigation,
    getPersistentNavigationGeneration: mocks.getPersistentNavigationGeneration,
    invalidatePersistentNavigation: mocks.invalidatePersistentNavigation,
    markPersistentDataDirty: mocks.markPersistentDataDirty,
    mutatePersistentCharacterDetail: mocks.mutatePersistentCharacterDetail,
    mutateCharacterDetailFields: mocks.mutatePersistentCharacterDetail,
    deletePersistentCharacters:
        mocks.deletePersistentCharacters,
    materializePersistentDatabaseSnapshotWithRevision:
        mocks.materializePersistentDatabaseSnapshotWithRevision,
    replacePersistentDatabase: mocks.replacePersistentDatabase,
    readPersistentCharacterDetail: mocks.readPersistentCharacterDetail,
    readPersistentCompleteCharacter: mocks.readPersistentCompleteCharacter,
    readPersistentConversation: mocks.readPersistentConversation,
    replacePersistentCompleteCharacter: mocks.replacePersistentCompleteCharacter,
    reconcilePersistentActiveCharacterIds: mocks.reconcilePersistentActiveCharacterIds,
    captureSelectedConversationTarget: mocks.captureSelectedConversationTarget,
    acquireCompleteConversation: mocks.acquireCompleteConversation,
    flushPendingData: mocks.flushPendingData,
    getSelectedConversationMode: mocks.getSelectedConversationMode,
    isCharacterGenerating: () => false,
    editWindowedChatList: mocks.editWindowedChatList,
}))

import {
    addCharacter,
    addNewChat,
    changeChar,
    characterFormatUpdate,
    createBlankChar,
    createNewCharacter,
    commitDetachedCharacter,
    commitDetachedCharacterAt,
    duplicateChat,
    editSelectedChatList,
    exportAllChats,
    exportChat,
    importChat,
    removeChar,
    removeChat,
    selectCharImg,
    addCharEmotion,
    addingEmotion,
    updateLorebooks,
} from './characters'
import { alertWait } from './alert'
import { buildNativeFileJobDialogModel } from './gui/nativeFileJobDialogModel'
import { beginMobileBackgroundTask } from './mobileBackgroundTask'
import {
    cancelActiveNativeFileOperation,
    dismissNativeFileOperationOutcome,
    nativeFileOperation,
    nativeFileOperationOutcome,
} from './storage/nativeFileJobManager'
import { createMetadataOnlySelectedConversation } from './storage/selectedConversationLifecycle'
import { language } from 'src/lang'
import { SelectedConversationPromotionStaleError } from './storage/activeWorkingSet.svelte'
import { PersistentMutationFencedError } from './storage/saveCoordinator'
import { MobileGUIStack, OpenRealmStore, selectedCharID } from './stores.svelte'
import { doingChat, reserveGeneration, allowNativeGenerationNavigation } from './process/generationState'
import { translateHTML } from './translator/translator'
import { createConversationSummaryStub } from './storage/conversationResidency'
import { installDisplayRecovery, isDisplayRecoveryMarked, type DisplayRecoveryTarget } from './displayRecovery.svelte'
import { recoveryStore } from './displayRecovery.testSupport'
import {
    beginNavigationActivity,
    navigationActivity,
} from './ui/navigationActivity'

function deferred<T>() {
    let resolve!: (value: T) => void
    const promise = new Promise<T>((resolvePromise) => {
        resolve = resolvePromise
    })
    return { promise, resolve }
}

async function markForDisplayRecovery(...marked: DisplayRecoveryTarget[]) {
    await installDisplayRecovery(recoveryStore({ working: [], marked }, { commitAtOnce: true }).store)
    onTestFinished(() => installDisplayRecovery(null))
}

describe('lorebook format update', () => {
    it('gives an entry without a key, name or content empty text', () => {
        const [entry] = updateLorebooks([{
            key: null, comment: null, content: null, secondkey: '', insertorder: 100,
            mode: 'normal', alwaysActive: false, selective: false,
        }])
        expect(entry).toMatchObject({ key: '', comment: '', content: '', bookVersion: 2 })
    })
})

describe('runtime chat identity', () => {
    it('keeps a newer portrait when the gallery selection changed while the picker was open', async () => {
        const character = {type: 'character', chaId: 'synthetic-gallery-owner', image: 'assets/old.png', emotionImages: [], chats: []}
        mocks.database.characters = [character]
        const chosen = deferred<any>()
        mocks.selectSingleFile.mockReturnValueOnce(chosen.promise)
        const pending = selectCharImg(0, current => {
            if (current.image !== 'assets/old.png') throw new Error('Synthetic stale portrait')
        })
        character.image = 'assets/newer.png'
        chosen.resolve({name: 'replacement.png', data: new Uint8Array([1])})
        await expect(pending).rejects.toThrow('Synthetic stale portrait')
        expect(character.image).toBe('assets/newer.png')
        expect(character).not.toHaveProperty('ccAssets')
    })

    it.each(['portrait', 'emotion'] as const)('applies a pending %s import to its original character after reordering', async (kind) => {
        const first = { type: 'character', chaId: 'first', image: 'assets/old.png', emotionImages: [], chats: [] }
        const second = { type: 'character', chaId: 'second', image: '', emotionImages: [], chats: [] }
        mocks.database.characters = [first, second]
        const chosen = deferred<any>()
        if (kind === 'portrait') mocks.selectSingleFile.mockReturnValueOnce(chosen.promise)
        else mocks.selectMultipleFile.mockReturnValueOnce(chosen.promise)
        const pending = kind === 'portrait' ? selectCharImg(0) : addCharEmotion(0)
        mocks.database.characters.reverse()
        const file = { name: 'synthetic.png', data: imageFixture('png') }
        chosen.resolve(kind === 'portrait' ? file : [file])
        await pending
        expect(second).toMatchObject({ image: '', emotionImages: [] })
        if (kind === 'portrait') {
            expect(first.image).toBe('assets/synthetic.png')
            expect((first as any).ccAssets[0].uri).toBe('assets/old.png')
        } else expect(first.emotionImages).toEqual([['synthetic', 'assets/synthetic.png']])
    })

    it.each(['portrait', 'emotion'] as const)('refuses a pending %s when a replacement library has the same character ID', async kind => {
        const original = { type: 'character', chaId: 'first', image: 'assets/old.png', emotionImages: [], chats: [] }
        mocks.database.characters = [original]
        const file = { name: 'synthetic.png', data: imageFixture('png') }
        if (kind === 'portrait') mocks.selectSingleFile.mockResolvedValueOnce(file)
        else mocks.selectMultipleFile.mockResolvedValueOnce([file])
        const saving = deferred<void>()
        const saved = deferred<string>()
        const save = kind === 'portrait' ? mocks.saveImage : mocks.saveAsset
        save.mockImplementationOnce(() => {
            saving.resolve()
            return saved.promise
        })
        const pending = kind === 'portrait' ? selectCharImg(0) : addCharEmotion(0)
        await saving.promise
        mocks.authorityEpoch++
        mocks.database.characters = [structuredClone(original)]
        saved.resolve('assets/synthetic.png')
        await expect(pending).rejects.toThrow(language.risuSaveRevisionConflict)
        expect(mocks.database.characters[0]).toEqual(original)
        expect(get(addingEmotion)).toBe(false)
    })

    it('releases emotion import state after a failed asset save', async () => {
        mocks.database.characters = [{ type: 'character', chaId: 'first', emotionImages: [], chats: [] }]
        mocks.selectMultipleFile.mockResolvedValueOnce([{ name: 'synthetic.png', data: imageFixture('png') }])
        mocks.saveAsset.mockRejectedValueOnce(new Error('Synthetic save failure'))
        await addCharEmotion(0)
        expect(mocks.alertError).toHaveBeenCalledWith('synthetic.png: Synthetic save failure')
        expect(mocks.database.characters[0].emotionImages).toEqual([])
        expect(get(addingEmotion)).toBe(false)
    })

    beforeEach(() => {
        mocks.database.characters = []
        mocks.nextId = 0
        mocks.navigationGeneration = 0
        OpenRealmStore.set(false)
        doingChat.set(false)
        vi.clearAllMocks()
        mocks.activateCharacter.mockResolvedValue(true)
        mocks.deactivateActiveWorkingSet.mockResolvedValue(true)
        mocks.alertConfirm.mockResolvedValue(true)
        mocks.alertSelect.mockResolvedValue('0')
        mocks.alertAddCharacter.mockResolvedValue('createfromScratch')
        mocks.commitCharacterAddition.mockImplementation(async (request) => request.install())
        mocks.yieldToUi.mockResolvedValue(undefined)
        mocks.mutatePersistentCharacterDetail.mockImplementation(async (id, _reason, mutate) => {
            const index = mocks.database.characters.findIndex((character) => character.chaId === id)
            if (index < 0) return false
            const { chats: _chats, ...detail } = structuredClone(mocks.database.characters[index])
            const state = { root: {}, character: detail }
            const result = await mutate(state)
            Object.assign(mocks.database, state.root)
            if (result?.delete) mocks.database.characters.splice(index, 1)
            else Object.assign(mocks.database.characters[index], state.character)
            return true
        })
        mocks.deletePersistentCharacters.mockImplementation(async (ids: string[]) => {
            const before = mocks.database.characters.length
            for (const id of ids) {
                const index = mocks.database.characters.findIndex((character) => character.chaId === id)
                if (index >= 0) mocks.database.characters.splice(index, 1)
            }
            return before - mocks.database.characters.length
        })
        mocks.materializePersistentDatabaseSnapshotWithRevision.mockImplementation(async () => ({
            database: structuredClone(mocks.database),
            revision: 1,
            mutationGeneration: 0,
        }))
        mocks.replacePersistentDatabase.mockImplementation(async (database) => {
            Object.assign(mocks.database, structuredClone(database))
        })
        mocks.readPersistentCharacterDetail.mockImplementation(async (id) => {
            const character = mocks.database.characters.find((candidate) => candidate.chaId === id)
            if (!character) return null
            const { chats: _chats, ...detail } = structuredClone(character)
            return detail
        })
        mocks.replacePersistentCompleteCharacter.mockImplementation(async (id, _reason, mutate) => {
            const index = mocks.database.characters.findIndex((character) => character.chaId === id)
            if (index < 0) return false
            mocks.database.characters[index] = await mutate(
                structuredClone(mocks.database.characters[index]),
            )
            return true
        })
    })

    it('navigates by the character ID captured before hydration', async () => {
        const first = createBlankChar()
        const second = createBlankChar()
        mocks.database.characters.push(first, second)
        mocks.activateCharacter.mockImplementation(async () => {
            mocks.database.characters.reverse()
            return true
        })

        const changed = await changeChar(0)

        expect(changed).toBe(true)
        expect(mocks.activateCharacter).toHaveBeenCalledWith(first.chaId, expect.objectContaining({
            normalize: expect.any(Function),
        }))
    })

    it('allows character navigation only after a native reservation hands off preparation', async () => {
        mocks.database.characters.push(createBlankChar())
        const reservation = reserveGeneration()!
        try {
            await expect(changeChar(0)).resolves.toBe(false)
            const release = allowNativeGenerationNavigation(reservation)
            await expect(changeChar(0)).resolves.toBe(true)
            release()
            await expect(changeChar(0)).resolves.toBe(false)
        } finally { reservation.release() }
    })

    it('publishes character navigation before yielding to the UI', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        const paint = deferred<void>()
        mocks.yieldToUi.mockReturnValueOnce(paint.promise)

        const pending = changeChar(0)

        expect(get(navigationActivity)?.kind).toBe('character')
        expect(mocks.fencePersistentNavigation).toHaveBeenCalledOnce()
        expect(mocks.activateCharacter).not.toHaveBeenCalled()

        paint.resolve()
        await expect(pending).resolves.toBe(true)
        expect(get(navigationActivity)).toBeNull()
    })

    it('keeps the open character without reloading it', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        mocks.captureSelectedConversationTarget.mockReturnValueOnce({
            characterId: character.chaId,
        })
        const reseter = vi.fn()
        doingChat.set(true)
        try {
            await expect(changeChar(0, { reseter })).resolves.toBe(true)
        } finally {
            doingChat.set(false)
            selectedCharID.set(-1)
        }

        expect(reseter).toHaveBeenCalledOnce()
        expect(mocks.fencePersistentNavigation).not.toHaveBeenCalled()
        expect(mocks.activateCharacter).not.toHaveBeenCalled()
        expect(get(navigationActivity)).toBeNull()
    })

    it('activates the selected index when another character is open', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        mocks.captureSelectedConversationTarget.mockReturnValueOnce({
            characterId: 'another-character',
        })
        try {
            await expect(changeChar(0)).resolves.toBe(true)
        } finally {
            selectedCharID.set(-1)
        }

        expect(mocks.fencePersistentNavigation).toHaveBeenCalledOnce()
        expect(mocks.activateCharacter).toHaveBeenCalledOnce()
    })

    it('clears character navigation when the screen reset fails', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)

        await expect(
            changeChar(0, {
                reseter: () => {
                    throw new Error('reset failed')
                },
            }),
        ).resolves.toBe(false)
        expect(get(navigationActivity)).toBeNull()
        expect(mocks.activateCharacter).not.toHaveBeenCalled()
    })

    it('refuses with product copy while a data replacement pauses editing', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        mocks.activateCharacter.mockRejectedValueOnce(new PersistentMutationFencedError())

        await expect(changeChar(0)).resolves.toBe(false)

        expect(mocks.alertToast).toHaveBeenCalledWith(language.navigationBlockedWhileEditingPaused)
        expect(mocks.alertError).not.toHaveBeenCalled()
        expect(get(navigationActivity)).toBeNull()
    })

    it.each([false, true])('reports exhausted activation only when navigation is current (superseded: %s)', async (superseded) => {
        mocks.database.characters.push(createBlankChar())
        let attempts = 0
        mocks.activateCharacter.mockImplementation(async (_id, options) => {
            options.onNavigation(++mocks.navigationGeneration)
            if (++attempts === 2 && superseded) mocks.navigationGeneration++
            return false
        })
        await expect(changeChar(0)).resolves.toBe(false)
        expect(attempts).toBe(2)
        if (superseded) expect(mocks.alertToast).not.toHaveBeenCalled()
        else expect(mocks.alertToast).toHaveBeenCalledWith(language.characterSelectionFailed)
    })

    it.each([false, true])('reports internal activation retry exhaustion only while current (%s)', async (superseded) => {
        mocks.database.characters.push(createBlankChar())
        mocks.activateCharacter.mockImplementation(async (_id, options) => {
            for (let attempt = 0; attempt < 4; attempt++) options.onNavigation(++mocks.navigationGeneration)
            options.onRetryExhausted(mocks.navigationGeneration)
            if (superseded) mocks.navigationGeneration++
            return false
        })
        await expect(changeChar(0)).resolves.toBe(false)
        if (superseded) expect(mocks.alertToast).not.toHaveBeenCalled()
        else expect(mocks.alertToast).toHaveBeenCalledWith(language.characterSelectionFailed)
    })

    it('normalizes navigation metadata without enumerating the selected chat body', async () => {
        const character = createBlankChar()
        const messages: any[] = []
        Object.defineProperty(messages, '0', {
            configurable: true,
            enumerable: true,
            get: () => {
                throw new Error('navigation enumerated the message body')
            },
        })
        messages.length = 1
        character.chats[0].message = messages
        mocks.database.characters.push(character)
        const { chats: _chats, ...detail } = character
        mocks.readPersistentCharacterDetail.mockResolvedValue(detail)
        mocks.activateCharacter.mockImplementationOnce(async (_id, options) => {
            options.normalize(character)
            return true
        })

        await expect(changeChar(0)).resolves.toBe(true)
        expect(mocks.markPersistentDataDirty).not.toHaveBeenCalled()
    })

    it('keeps a newer conversation visible while its UI yield outlives an older character activation', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        const activation = deferred<boolean>()
        const conversationPaint = deferred<void>()
        mocks.activateCharacter.mockReturnValueOnce(activation.promise)

        const older = changeChar(0)
        await vi.waitFor(() =>
            expect(mocks.activateCharacter).toHaveBeenCalledOnce(),
        )
        const newer = beginNavigationActivity('conversation')
        const newerPending = conversationPaint.promise.finally(() =>
            newer.finish(),
        )
        activation.resolve(true)

        await expect(older).resolves.toBe(false)
        expect(mocks.markPersistentDataDirty).not.toHaveBeenCalled()
        expect(get(navigationActivity)?.kind).toBe('conversation')
        conversationPaint.resolve()
        await newerPending
        expect(get(navigationActivity)).toBeNull()
    })

    it('commits a stable-ID character deletion through one authoritative replacement', async () => {
        const first = createBlankChar()
        const second = createBlankChar()
        mocks.database.characters.push(first, second)
        const firstChat = { characterId: first.chaId, conversationId: 'first-chat' }
        const secondChat = { characterId: second.chaId, conversationId: 'second-chat' }
        await markForDisplayRecovery(firstChat, secondChat)

        await removeChar(first.chaId, first.name, 'permanentForce')

        expect(mocks.deletePersistentCharacters).toHaveBeenCalledWith(
            [first.chaId],
            'character-removal',
        )
        expect(mocks.replacePersistentDatabase).not.toHaveBeenCalled()
        expect(mocks.database.characters.map((character: any) => character.chaId)).toEqual([second.chaId])
        expect([isDisplayRecoveryMarked(firstChat), isDisplayRecoveryMarked(secondChat)]).toEqual([false, true])
    })

    it.each([
        ['normal', 'characterTrashDescription'],
        ['permanent', 'characterDeletionDescription'],
    ] as const)('describes a %s removal by what it does', async (type, key) => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        mocks.alertConfirm.mockResolvedValueOnce(false)

        await removeChar(character.chaId, character.name, type)

        expect(mocks.alertConfirm).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ description: language.checkboxConfirmation[key] }))
    })

    it('removes the character ID captured before confirmation', async () => {
        const first = createBlankChar()
        const second = createBlankChar()
        mocks.database.characters.push(first, second)
        mocks.alertConfirm.mockImplementationOnce(async () => {
            mocks.database.characters.reverse()
            return true
        }).mockResolvedValueOnce(true)

        await removeChar(0, first.name, 'permanent')

        expect(mocks.deletePersistentCharacters).toHaveBeenCalledWith(
            [first.chaId],
            'character-removal',
        )
        expect(mocks.database.characters.map((character: any) => character.chaId)).toEqual([second.chaId])
    })

    it('does not trash a selected character when safe deactivation fails', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        mocks.deactivateActiveWorkingSet.mockResolvedValueOnce(false)

        await removeChar(character.chaId, character.name, 'normal')

        expect(mocks.database.characters[0].trashTime).toBeUndefined()
        expect(get(selectedCharID)).toBe(0)
        expect(mocks.deactivateActiveWorkingSet).toHaveBeenCalledOnce()
        expect(mocks.mutatePersistentCharacterDetail).not.toHaveBeenCalled()
        expect(mocks.alertToast).toHaveBeenCalledExactlyOnceWith(language.risuNest.catalog.removalBlocked)
    })

    it('leaves an open character open while another one is removed', async () => {
        const open = createBlankChar()
        const other = createBlankChar()
        mocks.database.characters.push(open, other)
        selectedCharID.set(0)
        // A response that started after the confirmation keeps the open character from closing.
        mocks.deactivateActiveWorkingSet.mockResolvedValue(false)

        await removeChar(other.chaId, other.name, 'permanentForce')

        expect(mocks.database.characters.map((character: any) => character.chaId)).toEqual([open.chaId])
        expect(get(selectedCharID)).toBe(0)
        expect(mocks.alertToast).not.toHaveBeenCalled()
    })

    it.each(['the open character stays open', 'another character opens'] as const)(
        'removes the open character although a navigation takes its closing back and %s', async (outcome) => {
            const target = createBlankChar()
            const other = createBlankChar()
            mocks.database.characters.push(target, other)
            selectedCharID.set(0)
            const closing = deferred<boolean>()
            mocks.deactivateActiveWorkingSet.mockImplementationOnce(() => {
                mocks.navigationGeneration++
                return closing.promise
            })

            const removal = removeChar(target.chaId, target.name, 'permanentForce')
            await vi.waitFor(() => expect(mocks.deactivateActiveWorkingSet).toHaveBeenCalledOnce())
            const navigation = beginNavigationActivity('character')
            mocks.navigationGeneration++
            closing.resolve(false)
            await new Promise((resolve) => setTimeout(resolve))
            expect(mocks.database.characters).toHaveLength(2)
            if (outcome === 'another character opens') selectedCharID.set(1)
            navigation.finish()
            await removal

            expect(mocks.database.characters.map((character: any) => character.chaId)).toEqual([other.chaId])
        })

    it('does not open a character whose removal is not saved yet', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        const deletion = deferred<number>()
        mocks.deletePersistentCharacters.mockReturnValueOnce(deletion.promise)

        const removal = removeChar(character.chaId, character.name, 'permanentForce')
        await expect(changeChar(0)).resolves.toBe(false)

        expect(mocks.activateCharacter).not.toHaveBeenCalled()
        expect(mocks.alertToast).toHaveBeenCalledExactlyOnceWith(language.risuNest.catalog.removing)
        deletion.resolve(0)
        await removal
        await expect(changeChar(0)).resolves.toBe(true)
    })

    it('keeps selection when the selected-character trash mutation does not commit', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        mocks.mutatePersistentCharacterDetail.mockResolvedValueOnce(false)

        await removeChar(character.chaId, character.name, 'normal')

        expect(mocks.deactivateActiveWorkingSet).toHaveBeenCalledOnce()
        expect(mocks.mutatePersistentCharacterDetail).toHaveBeenCalledOnce()
        expect(get(selectedCharID)).toBe(0)
        expect(mocks.activateCharacter).toHaveBeenCalledWith(character.chaId)
    })

    describe('when releasing the selected character clears the selection', () => {
        beforeEach(() => {
            mocks.deactivateActiveWorkingSet.mockImplementation(async () => {
                selectedCharID.set(-1)
                return true
            })
            mocks.activateCharacter.mockImplementation(async (id) => {
                selectedCharID.set(mocks.database.characters.findIndex((candidate) => candidate.chaId === id))
                return true
            })
        })

        it('reopens the character when the trash mutation does not commit', async () => {
            const character = createBlankChar()
            mocks.database.characters.push(createBlankChar(), character)
            selectedCharID.set(1)
            mocks.mutatePersistentCharacterDetail.mockResolvedValueOnce(false)

            await removeChar(character.chaId, character.name, 'normal')

            expect(mocks.activateCharacter).toHaveBeenCalledExactlyOnceWith(character.chaId)
            expect(get(selectedCharID)).toBe(1)
            expect(mocks.database.characters[1].trashTime).toBeUndefined()
        })

        it('reconciles the empty selection when reopening fails', async () => {
            const character = createBlankChar()
            mocks.database.characters.push(character)
            selectedCharID.set(0)
            mocks.mutatePersistentCharacterDetail.mockResolvedValueOnce(false)
            mocks.activateCharacter.mockResolvedValue(false)

            await removeChar(character.chaId, character.name, 'normal')

            expect(mocks.activateCharacter).toHaveBeenCalledWith(character.chaId)
            expect(get(selectedCharID)).toBe(-1)
            expect(mocks.reconcilePersistentActiveCharacterIds).toHaveBeenCalledWith(
                mocks.database,
                null,
            )
        })

        it('does not reopen the character after navigation moved on', async () => {
            const character = createBlankChar()
            mocks.database.characters.push(character)
            selectedCharID.set(0)
            const mutation = deferred<boolean>()
            mocks.mutatePersistentCharacterDetail.mockReturnValueOnce(mutation.promise)

            const removal = removeChar(character.chaId, character.name, 'normal')
            await vi.waitFor(() => expect(mocks.mutatePersistentCharacterDetail).toHaveBeenCalledOnce())
            mocks.navigationGeneration++
            mutation.resolve(false)
            await removal

            expect(mocks.activateCharacter).not.toHaveBeenCalled()
            expect(get(selectedCharID)).toBe(-1)
        })

        it('keeps the selection empty after the trash mutation commits', async () => {
            const character = createBlankChar()
            mocks.database.characters.push(character)
            selectedCharID.set(0)

            await removeChar(character.chaId, character.name, 'normal')

            expect(mocks.database.characters[0].trashTime).toEqual(expect.any(Number))
            expect(mocks.activateCharacter).not.toHaveBeenCalled()
            expect(get(selectedCharID)).toBe(-1)
            expect(mocks.reconcilePersistentActiveCharacterIds).toHaveBeenCalledWith(
                mocks.database,
                null,
            )
        })
    })

    it('deselects a released stub when busy generation blocks failure restoration', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        const mutation = deferred<boolean>()
        mocks.mutatePersistentCharacterDetail.mockReturnValueOnce(mutation.promise)
        mocks.activateCharacter.mockResolvedValueOnce(false)

        const removal = removeChar(character.chaId, character.name, 'normal')
        await vi.waitFor(() => expect(mocks.mutatePersistentCharacterDetail).toHaveBeenCalledOnce())
        doingChat.set(true)
        mutation.resolve(false)
        await removal

        expect(mocks.activateCharacter).toHaveBeenCalledWith(character.chaId)
        expect(get(selectedCharID)).toBe(-1)
        expect(mocks.reconcilePersistentActiveCharacterIds).toHaveBeenCalledWith(
            mocks.database,
            null,
        )
    })

    it('deselects a released stub when failure restoration rejects', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        mocks.mutatePersistentCharacterDetail.mockResolvedValueOnce(false)
        mocks.activateCharacter.mockRejectedValueOnce(new Error('restore read failed'))

        await expect(
            removeChar(character.chaId, character.name, 'normal'),
        ).resolves.toBeUndefined()

        expect(get(selectedCharID)).toBe(-1)
        expect(mocks.reconcilePersistentActiveCharacterIds).toHaveBeenCalledWith(
            mocks.database,
            null,
        )
    })

    it('preserves the mutation error when failure restoration also rejects', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        mocks.mutatePersistentCharacterDetail.mockRejectedValueOnce(
            new Error('mutation failed'),
        )
        mocks.activateCharacter.mockRejectedValueOnce(new Error('restore read failed'))

        await expect(
            removeChar(character.chaId, character.name, 'normal'),
        ).rejects.toThrow('mutation failed')

        expect(get(selectedCharID)).toBe(-1)
        expect(mocks.reconcilePersistentActiveCharacterIds).toHaveBeenCalledWith(
            mocks.database,
            null,
        )
    })

    it('does not restore an old selection after a newer navigation wins', async () => {
        const first = createBlankChar()
        const second = createBlankChar()
        mocks.database.characters.push(first, second)
        selectedCharID.set(0)
        const mutation = deferred<boolean>()
        mocks.mutatePersistentCharacterDetail.mockReturnValueOnce(mutation.promise)

        const removal = removeChar(first.chaId, first.name, 'normal')
        await vi.waitFor(() => expect(mocks.mutatePersistentCharacterDetail).toHaveBeenCalledOnce())
        mocks.navigationGeneration++
        selectedCharID.set(1)
        mutation.resolve(false)
        await removal

        expect(get(selectedCharID)).toBe(1)
        expect(mocks.activateCharacter).not.toHaveBeenCalled()
    })

    it('does not clear a newer selection when delayed removal succeeds', async () => {
        const first = createBlankChar()
        const second = createBlankChar()
        mocks.database.characters.push(first, second)
        selectedCharID.set(0)
        const mutation = deferred<boolean>()
        mocks.mutatePersistentCharacterDetail.mockReturnValueOnce(mutation.promise)

        const removal = removeChar(first.chaId, first.name, 'normal')
        await vi.waitFor(() => expect(mocks.mutatePersistentCharacterDetail).toHaveBeenCalledOnce())
        mocks.navigationGeneration++
        selectedCharID.set(1)
        mutation.resolve(true)
        await removal

        expect(get(selectedCharID)).toBe(1)
        expect(mocks.reconcilePersistentActiveCharacterIds).not.toHaveBeenCalled()
    })

    it('clears selection only after the selected-character trash mutation commits', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        selectedCharID.set(0)

        await removeChar(character.chaId, character.name, 'normal')

        expect(mocks.deactivateActiveWorkingSet.mock.invocationCallOrder[0]).toBeLessThan(
            mocks.mutatePersistentCharacterDetail.mock.invocationCallOrder[0],
        )
        expect(mocks.database.characters[0].trashTime).toEqual(expect.any(Number))
        expect(get(selectedCharID)).toBe(-1)
        expect(mocks.reconcilePersistentActiveCharacterIds).toHaveBeenCalledWith(
            mocks.database,
            null,
        )
    })

    it('keeps a locally committed trash when official publication fails', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        mocks.mutatePersistentCharacterDetail.mockImplementationOnce(
            async (id, _reason, mutate) => {
                const target = mocks.database.characters.find((candidate) => candidate.chaId === id)
                const { chats: _chats, ...detail } = structuredClone(target)
                await mutate({ root: {}, character: detail })
                Object.assign(target, detail)
                throw new Error('official publish failed')
            },
        )

        await expect(
            removeChar(character.chaId, character.name, 'normal'),
        ).rejects.toThrow('official publish failed')

        expect(mocks.database.characters[0].trashTime).toEqual(expect.any(Number))
        expect(get(selectedCharID)).toBe(-1)
        expect(mocks.activateCharacter).not.toHaveBeenCalled()
    })

    it('assigns an ID before a new character first chat is inserted', () => {
        const character = createBlankChar()

        expect(character.chats[0].id).toBeTruthy()
    })

    it('commits a detached scratch character before installing it', async () => {
        let installedDuringCommit = false
        mocks.commitCharacterAddition.mockImplementation(async (request) => {
            expect(mocks.database.characters).toEqual([])
            expect(request.characterId).toBeTruthy()
            request.install()
            installedDuringCommit = mocks.database.characters.length === 1
        })

        const characterId = await createNewCharacter()

        expect(installedDuringCommit).toBe(true)
        expect(characterId).toBe(mocks.database.characters[0].chaId)
        expect(mocks.database.characters[0].chats.every((chat) => chat.id)).toBe(true)
    })

    it('preserves an installed dirty character when addition publication fails', async () => {
        mocks.commitCharacterAddition.mockImplementation(async (request) => {
            request.install()
            throw new Error('publication failed')
        })

        await expect(createNewCharacter()).rejects.toThrow('publication failed')

        expect(mocks.database.characters).toHaveLength(1)
        expect(mocks.commitCharacterAddition).toHaveBeenCalledOnce()
    })

    it('activates the captured scratch character only after its commit succeeds', async () => {
        const events: string[] = []
        mocks.commitCharacterAddition.mockImplementation(async (request) => {
            events.push('commit')
            request.install()
        })
        mocks.activateCharacter.mockImplementation(async (id) => {
            events.push(`activate:${id}`)
            return true
        })

        await addCharacter()

        const characterId = mocks.database.characters[0].chaId
        expect(events).toEqual(['commit', `activate:${characterId}`])
    })

    it('adds a character without leaving the chat of a send that the app core claimed meanwhile', async () => {
        let reservation: ReturnType<typeof reserveGeneration> = null
        mocks.commitCharacterAddition.mockImplementation(async (request) => {
            request.install()
            reservation = reserveGeneration()
            allowNativeGenerationNavigation(reservation!)
        })
        try {
            await addCharacter()
        } finally { reservation!.release() }

        expect(mocks.database.characters).toHaveLength(1)
        expect(mocks.activateCharacter).not.toHaveBeenCalled()
        expect(mocks.alertToast).toHaveBeenCalledWith(language.navigationBlockedWhileGenerating)
    })

    it.each([
        ['local', 'createfromScratch'],
    ])('settles a %s addition rejection and restores the mobile stack', async (_kind, choice) => {
        mocks.alertAddCharacter.mockResolvedValue(choice)
        let installs = 0
        const failure = new Error(`${_kind} publication failed`)
        mocks.commitCharacterAddition.mockImplementation(async (request) => {
            installs++
            request.install()
            throw failure
        })

        await expect(addCharacter()).resolves.toBeUndefined()

        expect(installs).toBe(1)
        expect(mocks.database.characters).toHaveLength(1)
        expect(mocks.activateCharacter).not.toHaveBeenCalled()
        expect(mocks.alertError).toHaveBeenCalledOnce()
        expect(mocks.alertError).toHaveBeenCalledWith(failure)
        expect(get(MobileGUIStack)).toBe(1)
    })

    it('assigns an ID when formatting creates an empty-chat fallback', () => {
        const character = createBlankChar()
        character.chats = []

        const formatted = characterFormatUpdate(character)

        expect(formatted.chats[0].id).toBeTruthy()
    })
})

describe('character activation retry', () => {
    beforeEach(() => {
        mocks.database.characters = []
        mocks.nextId = 0
        mocks.navigationGeneration = 0
        OpenRealmStore.set(false)
        vi.clearAllMocks()
        mocks.deactivateActiveWorkingSet.mockResolvedValue(true)
        mocks.activateCharacter.mockReset()
        mocks.activateCharacter.mockImplementation(async () => {
            mocks.navigationGeneration++
            return true
        })
        mocks.readPersistentCharacterDetail.mockImplementation(async (id) => {
            const character = mocks.database.characters.find((candidate) => candidate.chaId === id)
            if (!character) return null
            const { chats: _chats, ...detail } = structuredClone(character)
            return detail
        })
    })

    it('deactivates the working set before opening the Realm catalog', async () => {
        mocks.alertAddCharacter.mockResolvedValue('importFromRealm')

        await addCharacter()

        expect(mocks.deactivateActiveWorkingSet).toHaveBeenCalledOnce()
    })

    it('keeps the current destination when Realm deactivation fails', async () => {
        mocks.alertAddCharacter.mockResolvedValue('importFromRealm')
        mocks.deactivateActiveWorkingSet.mockResolvedValueOnce(false)
        const reservation = reserveGeneration()!
        allowNativeGenerationNavigation(reservation)
        try {
            await addCharacter()
        } finally {
            reservation.release()
        }

        expect(get(OpenRealmStore)).toBe(false)
        expect(mocks.alertToast).toHaveBeenCalledWith(language.navigationBlockedWhileGenerating)
    })

    it('does not retry an activation superseded by newer character navigation', async () => {
        const first = createBlankChar()
        const second = createBlankChar()
        mocks.database.characters.push(first, second)
        const firstActivation = deferred<boolean>()
        mocks.activateCharacter.mockImplementation(async (id) => {
            mocks.navigationGeneration++
            if (id === first.chaId) return firstActivation.promise
            return true
        })

        const older = changeChar(0)
        await vi.waitFor(() =>
            expect(mocks.activateCharacter).toHaveBeenCalledWith(first.chaId, expect.objectContaining({
                normalize: expect.any(Function),
            })),
        )
        await expect(changeChar(1)).resolves.toBe(true)
        firstActivation.resolve(false)

        await expect(older).resolves.toBe(false)
        expect(mocks.activateCharacter.mock.calls.map(([id]) => id)).toEqual([
            first.chaId,
            second.chaId,
        ])
    })

    it('retries activation once when the first attempt fails', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        const results = [false, true]
        mocks.activateCharacter.mockImplementation(async (_id, options) => {
            options.onNavigation(++mocks.navigationGeneration)
            return results.shift() ?? false
        })

        const changed = await changeChar(0)

        expect(changed).toBe(true)
        expect(mocks.activateCharacter).toHaveBeenCalledTimes(2)
    })

    it('finishes a switch that the end of a reply interrupts after the character was read again', async () => {
        mocks.database.characters.push(createBlankChar())
        const results = [false, true]
        mocks.activateCharacter.mockImplementation(async (_id, options) => {
            for (let read = 0; read < 2; read++) options.onNavigation(++mocks.navigationGeneration)
            const activated = results.shift()!
            if (!activated) {
                doingChat.set(true)
                setTimeout(() => doingChat.set(false), 30)
            }
            return activated
        })

        await expect(changeChar(0)).resolves.toBe(true)
        expect(results).toEqual([])
        expect(mocks.alertToast).not.toHaveBeenCalled()
    })

    it('gives up after exactly one retry', async () => {
        const character = createBlankChar()
        mocks.database.characters.push(character)
        mocks.activateCharacter.mockImplementation(async (_id, options) => {
            options.onNavigation(++mocks.navigationGeneration)
            return false
        })

        const changed = await changeChar(0)

        expect(changed).toBe(false)
        expect(mocks.activateCharacter).toHaveBeenCalledTimes(2)
    })
})

describe('chat list operations', () => {
    const buildCharacter = () => {
        const character = createBlankChar()
        character.chats = [
            { message: [], note: '', name: 'Chat A', localLore: [], id: 'chat-a' },
            { message: [], note: '', name: 'Chat B', localLore: [], id: 'chat-b' },
            { message: [], note: '', name: 'Chat C', localLore: [], id: 'chat-c' },
        ]
        character.chatPage = 1
        return character
    }
    const buildSelectedCharacter = () => {
        const character = buildCharacter()
        mocks.database.characters.push(character)
        selectedCharID.set(mocks.database.characters.length - 1)
        return character
    }
    // Mirrors activation moving the selected page to the requested chat.
    const selectChat = async (id?: string | number) => {
        const character = mocks.database.characters[get(selectedCharID)]
        const index = character?.chats.findIndex((chat: any) => chat.id === id) ?? -1
        if (index === -1) return false
        character.chatPage = index
        return true
    }

    beforeEach(() => {
        doingChat.set(false)
        mocks.database.characters = []
        mocks.nextId = 0
        selectedCharID.set(-1)
        vi.clearAllMocks()
        mocks.readPersistentConversation.mockReset()
        mocks.changeChatTo.mockReset()
        mocks.changeChatTo.mockImplementation(selectChat)
        mocks.captureSelectedConversationTarget.mockReset()
        mocks.captureSelectedConversationTarget.mockReturnValue(null)
        mocks.acquireCompleteConversation.mockReset()
        mocks.flushPendingData.mockReset()
        mocks.getSelectedConversationMode.mockReset()
        mocks.getSelectedConversationMode.mockReturnValue(null)
        mocks.editWindowedChatList.mockReset()
    })

    it('refuses list edits during generation before promoting or changing the selected chat', async () => {
        const character = buildSelectedCharacter()
        mocks.captureSelectedConversationTarget.mockReturnValue({
            characterId: character.chaId, conversationId: 'chat-b',
        })
        mocks.getSelectedConversationMode.mockReturnValue('windowed')
        const edit = vi.fn(() => null)
        doingChat.set(true)
        try {
            expect(await editSelectedChatList(character.chaId, 'reorder-chats', edit)).toBe(false)
        } finally {
            doingChat.set(false)
        }
        expect(edit).not.toHaveBeenCalled()
        expect(mocks.flushPendingData).not.toHaveBeenCalled()
        expect(mocks.editWindowedChatList).not.toHaveBeenCalled()
        expect(mocks.acquireCompleteConversation).not.toHaveBeenCalled()
        expect(character.chats.map(chat => chat.id)).toEqual(['chat-a', 'chat-b', 'chat-c'])
    })

    it('refuses the complete fallback when generation starts during the windowed flush', async () => {
        const character = buildSelectedCharacter()
        mocks.captureSelectedConversationTarget.mockReturnValue({
            characterId: character.chaId, conversationId: 'chat-b',
        })
        mocks.getSelectedConversationMode.mockReturnValue('windowed')
        mocks.flushPendingData.mockImplementation(async () => { doingChat.set(true) })
        mocks.editWindowedChatList.mockReturnValue({ kind: 'unsupported' })
        const edit = vi.fn(() => null)
        try {
            expect(await editSelectedChatList(character.chaId, 'reorder-chats', edit)).toBe(false)
        } finally {
            doingChat.set(false)
        }
        expect(edit).not.toHaveBeenCalled()
        expect(mocks.acquireCompleteConversation).not.toHaveBeenCalled()
    })

    it('gives every message of an imported SillyTavern chat its own ID', async () => {
        const character = buildSelectedCharacter()
        character.name = 'Synthetic'
        mocks.editWindowedChatList.mockReturnValue({ kind: 'unsupported' })
        const lines = [
            { user_name: 'User', character_name: 'Synthetic' },
            { name: 'Synthetic', is_user: false, mes: 'greeting' },
            { name: 'User', is_user: true, mes: 'reply' },
        ].map((line) => JSON.stringify(line)).join('NEWLINE').split('NEWLINE').join(String.fromCharCode(10))
        mocks.selectSingleFile.mockResolvedValueOnce({
            name: 'synthetic.jsonl',
            data: new TextEncoder().encode(lines),
        })

        await importChat()

        const imported = character.chats[0]
        expect(imported.name).toBe('Imported Chat')
        expect(imported.message.map((message: any) => message.data)).toEqual(['greeting', 'reply'])
        expect(imported.message.map((message: any) => message.chatId)).toEqual([
            expect.stringMatching(/^generated-/),
            expect.stringMatching(/^generated-/),
        ])
        expect(new Set(imported.message.map((message: any) => message.chatId)).size).toBe(2)
    })

    it('imports a risuChat file and the preset binding PocketRisu names without decoding it through Buffer', async () => {
        const character = buildSelectedCharacter()
        mocks.editWindowedChatList.mockReturnValue({ kind: 'unsupported' })
        const message = [
            { role: 'user', data: '"Synthetic line." 한글 🐿️', chatId: 'synthetic-msg-0', time: 1710000000000 },
            { role: 'char', data: '*Synthetic action.* 한글 🐿️', chatId: 'synthetic-msg-1', time: 1710000000001 },
        ]
        mocks.selectSingleFile.mockResolvedValueOnce({
            name: 'synthetic-chat.json',
            data: new TextEncoder().encode(JSON.stringify({
                type: 'risuChat',
                ver: 2,
                data: { id: 'synthetic-source', name: 'Synthetic import', note: '', localLore: [], message, bindedBotPreset: 'synthetic-preset' },
                folders: [],
            })),
        })
        const bufferFrom = vi.spyOn(Buffer, 'from')
        let bufferCalls: number
        try {
            await importChat()
        } finally {
            bufferCalls = bufferFrom.mock.calls.length
            bufferFrom.mockRestore()
        }

        const imported = character.chats[0]
        expect(imported.name).toBe('Synthetic import')
        expect(imported.id).not.toBe('synthetic-source')
        expect(imported.message).toEqual(message)
        // PocketRisu and RisuBard name the chat's bound preset bindedBotPreset.
        expect(imported.promptPresetId).toBe('synthetic-preset')
        expect(imported).not.toHaveProperty('bindedBotPreset')
        expect(bufferCalls).toBe(0)
    })

    it.each([1, 2])('gives the chats of a file without a note an empty one (ver=%s)', async (ver) => {
        const character = buildSelectedCharacter()
        mocks.editWindowedChatList.mockReturnValue({ kind: 'unsupported' })
        mocks.selectSingleFile.mockResolvedValueOnce({
            name: 'synthetic-chats.json',
            data: new TextEncoder().encode(JSON.stringify({ type: 'risuAllChats', ver, data: [{ id: 'synthetic-source', name: 'Synthetic import', localLore: [], message: [] }] })),
        })
        await importChat()
        expect(character.chats[0]).toMatchObject({ name: 'Synthetic import', note: '' })
    })

    it('imports and immediately duplicates large Unicode chats through bounded capture and commit pages', async () => {
        const { SaveCoordinator } = await import('./storage/saveCoordinator')
        const { createPersistenceCanonicalCapture } = await import('./storage/reactivePersistenceCapture.svelte')
        const { createPersistentSaveObserverHarness } = await import('./storage/tests/persistentSaveObserverHarness.svelte')
        const { cloneConversationByMessage } = await import('./storage/conversationInsertPages')
        // Two of the three messages fit in one page, as with the product page and full-size messages.
        const pageBytes = 64 * 1024
        const pageSlack = 8 * 1024
        const { utf8ByteLength } = await import('./storage/nativePersistenceValue')
        const { encodeNativeCommit } = await import('./storage/nativeCommitTransport')
        let largestRequest = 0
        vi.stubGlobal('Worker', class {
            constructor() { throw new Error('The commit encoder must not start a worker') }
        })
        const initial = buildSelectedCharacter()
        const reactive = createPersistentSaveObserverHarness({ ...mocks.database } as any)
        mocks.database.characters = reactive.database.characters
        const current = () => mocks.database.characters[0]
        const stored = new Map(current().chats.map((chat: any) => [chat.id, cloneConversationByMessage(chat)]))
        let revision = 1
        const requests: any[] = []
        const capture = createPersistenceCanonicalCapture({
            // The product writes the sidebar order on the mocked database, as captureRoot below reads it.
            root: () => mocks.database as any, presets: () => [], pluginStorage: () => null,
            character: current, characters: () => mocks.database.characters,
        })
        const store = {
            commit: vi.fn(async (input: any) => {
                expect(input.expectedRevision).toBe(revision)
                const encoded = await encodeNativeCommit({ commit: input, assetAliases: [] })
                expect(JSON.parse(new TextDecoder().decode(encoded)).commit).toEqual(input)
                largestRequest = Math.max(largestRequest, encoded.byteLength)
                requests.push(input)
                for (const mutation of input.conversations ?? []) {
                    if (mutation.type !== 'replace-range') continue
                    const previous: any = stored.get(mutation.conversationId)
                    const chat = previous ?? { ...mutation.conversation, message: [] }
                    chat.message.splice(mutation.start, mutation.deleteCount, ...mutation.messages)
                    stored.set(mutation.conversationId, chat)
                }
                return { revision: ++revision }
            }),
            queryConversations: async () => ({ revision, items: [...stored.keys()].map((id) => ({ id })) }),
            readConversation: vi.fn(async (_characterId: string, id: string) => {
                const chat = stored.get(id)
                return chat ? { revision, value: cloneConversationByMessage(chat as any) } : null
            }),
        }
        const coordinator = new SaveCoordinator({
            store: store as any, canonicalCapture: capture,
            captureRoot: () => ({ characterOrder: (mocks.database as any).characterOrder }) as any, capturePresets: () => [], capturePluginStorage: () => null,
            captureCharacters: () => mocks.database.characters, captureSelectedCharacter: current,
            captureCharacter: (id) => mocks.database.characters.find((value: any) => value.chaId === id) ?? null, replaceDatabase: () => {},
            conversationInsertPageBytes: pageBytes,
        })
        coordinator.initialize(revision)
        mocks.getSelectedConversationMode.mockReturnValue('complete')
        mocks.captureSelectedConversationTarget.mockImplementation(() => ({
            characterId: current().chaId, conversationId: current().chats[current().chatPage].id,
        }))
        mocks.acquireCompleteConversation.mockResolvedValue({ release: () => {} })
        mocks.flushPendingData.mockImplementation((reason) => coordinator.flushPendingData(reason))
        mocks.commitCharacterAddition.mockImplementation((request, reason) => coordinator.commitCharacterAddition(request, reason))
        mocks.readPersistentConversation.mockImplementation((characterId, id, reason) => coordinator.readPersistentConversation(characterId, id, reason))
        mocks.changeChatTo.mockImplementation(async (id) => {
            const result = await selectChat(id)
            await coordinator.flushPendingData('after-duplicate-selection')
            return result
        })
        const data = '한글🐿️é'.repeat(2_000)
        const messages = [0, 1, 2].map((index) => ({ role: 'user', data: `${index}:${data}`, chatId: `import-message-${index}` }))
        mocks.selectSingleFile.mockResolvedValueOnce({ name: 'large-synthetic.json', data: new TextEncoder().encode(JSON.stringify({
            type: 'risuChat', ver: 2, data: { id: 'input', name: 'Large import', note: '', localLore: [], message: messages }, folders: [],
        })) })
        const originalStringify = JSON.stringify
        let largestEncoding = 0
        const stringify = vi.spyOn(JSON, 'stringify').mockImplementation(((value: unknown, ...args: any[]) => {
            const json = (originalStringify as any)(value, ...args)
            if (typeof json === 'string') largestEncoding = Math.max(largestEncoding, utf8ByteLength(json))
            return json
        }) as typeof JSON.stringify)
        try {
            await importChat()
            expect(mocks.alertError).not.toHaveBeenCalled()
            const imported = current().chats[0].id
            expect(await duplicateChat(initial.chaId, imported)).toBe(true)
            const firstDuplicate = current().chats[0].id
            expect(await duplicateChat(initial.chaId, firstDuplicate)).toBe(true)
            const secondDuplicate = current().chats[0].id
            for (const id of [imported, firstDuplicate, secondDuplicate]) {
                expect((stored.get(id) as any).message.map((message: any) => message.data)).toEqual(messages.map((message) => message.data))
            }
            await commitDetachedCharacter({ type: 'character', chaId: 'new-character', name: 'New character',
                chats: [{ id: 'new-character-chat', name: 'New chat', note: '', localLore: [], message: messages }] } as any, 'large-character-import')
            expect((stored.get('new-character-chat') as any).message.map((message: any) => message.data)).toEqual(messages.map((message) => message.data))
            expect(requests.find((request) => request.addCharacter)?.addCharacter.chats).toEqual([])
            expect(largestEncoding).toBeLessThan(pageBytes + pageSlack)
            expect(requests.filter((request) => request.conversations?.some((mutation: any) => mutation.start > 0))).toHaveLength(4)
            expect(largestRequest).toBeLessThan(pageBytes + pageSlack)
            expect(coordinator.hasPendingPersistenceWork).toBe(false)
            // A creation placed in the sidebar order stores the order with the character and pages its chats the same way.
            const placedFrom = requests.length
            largestRequest = 0
            expect(await commitDetachedCharacterAt({ type: 'character', chaId: 'placed-character', name: 'Placed character',
                chats: [{ id: 'placed-character-chat', name: 'New chat', note: '', localLore: [], message: messages }] } as any,
                'large-character-import', { index: 0 })).toEqual({ index: 0 })
            const order = (mocks.database as any).characterOrder
            expect(order[0]).toBe('placed-character')
            expect(requests.slice(placedFrom).find((request) => request.addCharacter)).toMatchObject({
                addCharacter: { chaId: 'placed-character', chats: [] },
                rootMutations: [{ key: 'characterOrder', type: 'set', value: order }],
            })
            expect((stored.get('placed-character-chat') as any).message.map((message: any) => message.data)).toEqual(messages.map((message) => message.data))
            expect(largestRequest).toBeLessThan(pageBytes + pageSlack)
            expect(coordinator.hasPendingPersistenceWork).toBe(false)
        } finally {
            delete (mocks.database as any).characterOrder
            stringify.mockRestore()
            vi.unstubAllGlobals()
            mocks.commitCharacterAddition.mockImplementation(async (request: any) => request.install())
        }
    })

    it('keeps the selected chat when another chat is removed', async () => {
        const character = buildSelectedCharacter()
        const removedChat = { characterId: character.chaId, conversationId: 'chat-a' }
        const keptChat = { characterId: character.chaId, conversationId: 'chat-c' }
        await markForDisplayRecovery(removedChat, keptChat)

        const removed = await removeChat(character, 'chat-a')

        expect(removed).toBe(true)
        expect(character.chats.map((chat: any) => chat.id)).toEqual(['chat-b', 'chat-c'])
        expect(character.chatPage).toBe(0)
        expect(mocks.changeChatTo).not.toHaveBeenCalled()
        expect([isDisplayRecoveryMarked(removedChat), isDisplayRecoveryMarked(keptChat)]).toEqual([false, true])
    })

    it('moves to a surviving chat before removing the selected chat', async () => {
        const character = buildSelectedCharacter()

        await removeChat(character, 'chat-b')

        expect(mocks.changeChatTo.mock.lastCall?.[0]).toBe('chat-a')
        expect(character.chats.map((chat: any) => chat.id)).toEqual(['chat-a', 'chat-c'])
        expect(character.chatPage).toBe(0)
    })

    it('leaves the selected chat open when its removal is refused during a reply of the app core', async () => {
        const character = buildSelectedCharacter()
        const reservation = reserveGeneration()!
        try {
            allowNativeGenerationNavigation(reservation)
            expect(await removeChat(character, 'chat-b')).toBe(false)
        } finally { reservation.release() }

        expect(mocks.changeChatTo).not.toHaveBeenCalled()
        expect(character.chats.map((chat: any) => chat.id)).toEqual(['chat-a', 'chat-b', 'chat-c'])
        expect(character.chatPage).toBe(1)
    })

    it('keeps the selected chat when activation of the survivor fails twice', async () => {
        const character = buildSelectedCharacter()
        character.chatPage = 2
        mocks.changeChatTo.mockResolvedValue(false)

        expect(await removeChat(character, 'chat-c')).toBe(false)

        expect(character.chats.map((chat: any) => chat.id)).toEqual(['chat-a', 'chat-b', 'chat-c'])
        expect(character.chatPage).toBe(2)
        expect(mocks.changeChatTo).toHaveBeenCalledTimes(2)
    })

    it('retries activation once before removing the selected chat', async () => {
        const character = buildSelectedCharacter()
        mocks.changeChatTo.mockResolvedValueOnce(false).mockImplementationOnce(selectChat)

        expect(await removeChat(character, 'chat-b')).toBe(true)

        expect(mocks.changeChatTo).toHaveBeenCalledTimes(2)
        expect(mocks.changeChatTo.mock.lastCall?.[0]).toBe('chat-a')
        expect(character.chats.map((chat: any) => chat.id)).toEqual(['chat-a', 'chat-c'])
    })

    it('holds the selected conversation complete while the chat list changes', async () => {
        const character = buildSelectedCharacter()
        const target = { characterId: character.chaId, conversationId: 'chat-b' }
        const events: string[] = []
        const release = vi.fn(() => events.push('release'))
        mocks.captureSelectedConversationTarget.mockReturnValue(target)
        mocks.acquireCompleteConversation.mockImplementation(async () => {
            events.push('acquire')
            return { release }
        })
        mocks.flushPendingData.mockImplementation(async () => {
            events.push(`flush:${character.chats[character.chatPage].id}`)
        })
        mocks.changeChatTo.mockImplementation(async (id?: string | number) => {
            events.push(`navigate:${id}`)
            return selectChat(id)
        })

        expect(await addNewChat(character)).toBe(true)

        expect(mocks.acquireCompleteConversation).toHaveBeenCalledWith('add-chat', target)
        expect(events).toEqual(['acquire', 'flush:chat-b', `navigate:${character.chats[0].id}`, 'release'])
        expect(character.chatPage).toBe(0)
    })

    it('edits a windowed selection without holding the conversation complete', async () => {
        const character = buildSelectedCharacter()
        const target = { characterId: character.chaId, conversationId: 'chat-b' }
        const events: string[] = []
        mocks.captureSelectedConversationTarget.mockReturnValue(target)
        mocks.getSelectedConversationMode.mockReturnValue('windowed')
        mocks.flushPendingData.mockImplementation(async () => {
            events.push(`flush:${character.chats.length}`)
        })
        mocks.editWindowedChatList.mockImplementation((captured, edit) => {
            events.push('edit')
            expect(captured).toBe(target)
            const nextId = edit(character)
            return { kind: 'applied', nextId }
        })
        mocks.changeChatTo.mockImplementation(async (id?: string | number) => {
            events.push(`navigate:${id}`)
            return selectChat(id)
        })

        expect(await addNewChat(character)).toBe(true)

        expect(mocks.acquireCompleteConversation).not.toHaveBeenCalled()
        expect(events).toEqual(['flush:3', 'edit', 'flush:4', `navigate:${character.chats[0].id}`])
        expect(mocks.flushPendingData).toHaveBeenCalledWith('add-chat')
    })

    it('does not save or navigate when the windowed edit is refused', async () => {
        const character = buildSelectedCharacter()
        mocks.captureSelectedConversationTarget.mockReturnValue({
            characterId: character.chaId,
            conversationId: 'chat-b',
        })
        mocks.getSelectedConversationMode.mockReturnValue('windowed')
        mocks.editWindowedChatList.mockReturnValue({ kind: 'refused' })

        expect(await addNewChat(character)).toBe(false)

        expect(mocks.flushPendingData).toHaveBeenCalledTimes(1)
        expect(mocks.acquireCompleteConversation).not.toHaveBeenCalled()
        expect(mocks.changeChatTo).not.toHaveBeenCalled()
    })

    it('falls back to complete ownership when the windowed edit cannot be described', async () => {
        const character = buildSelectedCharacter()
        const target = { characterId: character.chaId, conversationId: 'chat-b' }
        const release = vi.fn()
        mocks.captureSelectedConversationTarget.mockReturnValue(target)
        mocks.getSelectedConversationMode.mockReturnValue('windowed')
        mocks.editWindowedChatList.mockReturnValue({ kind: 'unsupported' })
        mocks.acquireCompleteConversation.mockResolvedValue({ release })

        expect(await addNewChat(character)).toBe(true)

        expect(mocks.acquireCompleteConversation).toHaveBeenCalledWith('add-chat', target)
        expect(character.chats).toHaveLength(4)
        expect(character.chats[character.chatPage].id).toBe(character.chats[0].id)
        expect(release).toHaveBeenCalledTimes(1)
    })

    it('does not change the chat list when complete ownership is stale', async () => {
        const character = buildSelectedCharacter()
        mocks.captureSelectedConversationTarget.mockReturnValue({
            characterId: character.chaId,
            conversationId: 'chat-b',
        })
        mocks.acquireCompleteConversation.mockRejectedValue(new SelectedConversationPromotionStaleError())

        expect(await addNewChat(character)).toBe(false)

        expect(character.chats).toHaveLength(3)
        expect(character.chatPage).toBe(1)
        expect(mocks.changeChatTo).not.toHaveBeenCalled()
    })

    it('does not change the chat list while another character owns the selected conversation', async () => {
        const character = buildSelectedCharacter()
        mocks.captureSelectedConversationTarget.mockReturnValue({
            characterId: 'previous-character',
            conversationId: 'previous-chat',
        })

        expect(await addNewChat(character)).toBe(false)

        expect(character.chats).toHaveLength(3)
        expect(mocks.acquireCompleteConversation).not.toHaveBeenCalled()
        expect(mocks.changeChatTo).not.toHaveBeenCalled()
    })

    it('keeps the selected page on the same chat when chats are inserted in front', async () => {
        const character = buildSelectedCharacter()

        expect(await editSelectedChatList(character.chaId, 'import-chat', (current) => {
            current.chats.unshift({ message: [], note: '', name: 'Imported', localLore: [], id: 'imported' })
            return null
        })).toBe(true)

        expect(character.chatPage).toBe(2)
        expect(character.chats[character.chatPage].id).toBe('chat-b')
        expect(mocks.changeChatTo).not.toHaveBeenCalled()
    })

    it('does nothing for an unknown chat id', async () => {
        const character = buildCharacter()

        const removed = await removeChat(character, 'missing')

        expect(removed).toBe(false)
        expect(character.chats).toHaveLength(3)
        expect(character.chatPage).toBe(1)
        expect(mocks.changeChatTo).not.toHaveBeenCalled()
    })

    it('adds a new chat in front and activates it', async () => {
        const character = buildSelectedCharacter()

        const added = await addNewChat(character)

        expect(added).toBe(true)
        expect(character.chats).toHaveLength(4)
        expect(character.chats[0].name).toBe('New Chat 4')
        expect(character.chats[0].id).toBeTruthy()
        expect(mocks.changeChatTo.mock.lastCall?.[0]).toBe(character.chats[0].id)
    })

    it('does not apply semantic format migrations to conversation summary stubs', () => {
        const character = buildCharacter()
        character.firstMsgIndex = 2
        character.chats[0] = createConversationSummaryStub({
            id: 'chat-a',
            characterId: character.chaId,
            name: 'Chat A',
            configuredIndex: 0,
            recentAt: 0,
            messageCount: 3,
        })

        characterFormatUpdate(character)

        expect(character.chats[0]).not.toHaveProperty('fmIndex')
    })

    it('normalizes character and chat metadata without reading a metadata-only message array', () => {
        const character = buildCharacter()
        character.type = undefined as any
        character.customscript = undefined as any
        character.globalLore = null as any
        for (const field of ['firstMessage', 'viewScreen', 'emotionImages', 'bias', 'desc'] as const) {
            delete (character as Partial<typeof character>)[field]
        }
        const shell = createMetadataOnlySelectedConversation(character.chats[0])
        delete shell.fmIndex
        delete shell.localLore
        character.chats[0] = shell
        character.chatPage = 0

        const formatted = characterFormatUpdate(character)

        expect(formatted.type).toBe('character')
        expect(formatted.customscript).toEqual([])
        expect(formatted).toMatchObject({
            globalLore: [], firstMessage: '', viewScreen: 'none', emotionImages: [], bias: [], desc: '',
        })
        expect(formatted.chats[0]).toBe(shell)
        expect(formatted.chats[0].fmIndex).toBe(-1)
        expect(formatted.chats[0].localLore).toEqual([])
    })

    it('replaces a script list or lorebook that is not a list with an empty one', () => {
        const character = buildCharacter()
        character.triggerscript = 'not a list' as any
        character.customscript = {} as any
        character.globalLore = 7 as any

        expect(characterFormatUpdate(character)).toMatchObject({ triggerscript: [], customscript: [], globalLore: [] })
    })

    it('reads a chat authoritatively and navigates only to its duplicate', async () => {
        const character = buildCharacter()
        const authoritative = {
            ...character.chats[0],
            message: [{ role: 'user', data: 'authoritative body' }],
        }
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        mocks.readPersistentConversation.mockResolvedValue(authoritative)

        const duplicated = await duplicateChat(character.chaId, 'chat-a')

        expect(duplicated).toBe(true)
        expect(mocks.readPersistentConversation).toHaveBeenCalledWith(
            character.chaId,
            'chat-a',
            'duplicate-chat',
        )
        expect(character.chats[0]).toMatchObject({
            id: expect.stringMatching(/^generated-/),
            name: 'Chat A (Copy)',
            message: [{ role: 'user', data: 'authoritative body' }],
        })
        expect(mocks.changeChatTo).toHaveBeenCalledTimes(1)
        expect(mocks.changeChatTo.mock.lastCall?.[0]).toBe(character.chats[0].id)
    })

    it('does not install a duplicate after the selected character changes', async () => {
        const sourceCharacter = buildCharacter()
        const nextCharacter = createBlankChar()
        const nextChatIds = nextCharacter.chats.map((chat: any) => chat.id)
        const read = deferred<any>()
        mocks.database.characters.push(sourceCharacter, nextCharacter)
        selectedCharID.set(0)
        mocks.readPersistentConversation.mockReturnValue(read.promise)

        const pending = duplicateChat(sourceCharacter.chaId, 'chat-a')
        selectedCharID.set(1)
        read.resolve(structuredClone(sourceCharacter.chats[0]))

        expect(await pending).toBe(false)
        expect(sourceCharacter.chats).toHaveLength(3)
        expect(nextCharacter.chats.map((chat: any) => chat.id)).toEqual(nextChatIds)
        expect(mocks.changeChatTo).not.toHaveBeenCalled()
    })

    it('does not duplicate a missing authoritative chat', async () => {
        const character = buildCharacter()
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        mocks.readPersistentConversation.mockResolvedValue(null)

        expect(await duplicateChat(character.chaId, 'chat-a')).toBe(false)
        expect(character.chats).toHaveLength(3)
        expect(mocks.changeChatTo).not.toHaveBeenCalled()
    })

    it('does not restore a source chat deleted while the read was pending', async () => {
        const character = buildCharacter()
        const read = deferred<any>()
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        mocks.readPersistentConversation.mockReturnValue(read.promise)

        const pending = duplicateChat(character.chaId, 'chat-a')
        character.chats.splice(0, 1)
        read.resolve({ message: [], note: '', name: 'Chat A', localLore: [], id: 'chat-a' })

        expect(await pending).toBe(false)
        expect(character.chats.map((chat: any) => chat.id)).toEqual(['chat-b', 'chat-c'])
        expect(mocks.changeChatTo).not.toHaveBeenCalled()
    })

    function provisionNativeDuplicate() {
        const character = buildSelectedCharacter()
        const generation = 'synthetic-library'
        const ids = ['00000000-0000-4000-8000-000000000001', '00000000-0000-4000-8000-000000000002'] as const
        const random = vi.spyOn(crypto, 'randomUUID').mockReturnValueOnce(ids[0]).mockReturnValueOnce(ids[1])
        let revision = 30
        let fenced = false
        let pendingRefresh = false
        const incoming: { id: string; name: string }[] = []
        const install = (revision: number) => {
            const selectedId = character.chats[character.chatPage]?.id
            for (const copy of incoming.splice(0)) {
                character.chats.unshift({ ...copy, message: [], localLore: [], note: '' })
            }
            character.chatPage = character.chats.findIndex(chat => chat.id === selectedId)
            mocks.navigationGeneration++
            mocks.authorityEpoch++
            pendingRefresh = false
            return { kind: 'committed', revision, projection: 'applied' } as const
        }
        const refresh = vi.fn(async (revision: number, _options?: unknown): Promise<CommittedApplyOutcome> => install(revision))
        const release = vi.fn(async (_options?: unknown) => { fenced = false })
        const readRevision = vi.fn(async () => revision)
        const runtime = {
            store: { readLibraryIdentity: vi.fn(async () => generation), readRevision },
            getNavigationGeneration: () => mocks.navigationGeneration,
            getStorageAuthorityEpoch: () => mocks.authorityEpoch,
            capturePersistentMutationToken: async () => ({ revision }),
            acquireDestructiveReplacementFence: async () => {
                if (fenced || pendingRefresh) throw new PersistentMutationFencedError()
                fenced = true
                return { revision, refreshCommittedWorkingSet: refresh, release }
            },
            markCommittedWorkingSetRefreshRequired: vi.fn(() => { pendingRefresh = true }),
            retryCommittedWorkingSetRefresh: async () => {
                expect(fenced).toBe(false)
                return pendingRefresh ? install(revision) : null
            },
        }
        mocks.desktopExport = true
        mocks.duplicateRuntime = runtime
        mocks.changeChatTo.mockImplementation(async id => {
            expect(fenced).toBe(false)
            return selectChat(id)
        })
        onTestFinished(() => {
            mocks.desktopExport = false
            mocks.duplicateRuntime = null
            mocks.nativeInvoke.mockReset()
            random.mockRestore()
        })
        const receipt = (id: string) => ({ revision, conversationId: id })
        const storeCopy = (id: string, name: string) => {
            incoming.push({ id, name })
            revision++
            return receipt(id)
        }
        return { character, generation, ids, receipt, storeCopy, runtime, refresh, release, readRevision,
            advanceRevision: () => ++revision, requireRefresh: () => {
                pendingRefresh = true
                mocks.authorityEpoch++
            } }
    }

    it.each(['chat-a', 'chat-b'])('opens two native copies of clicked %s without reading either history to duplicate', async clicked => {
        const { character, generation, ids, storeCopy, refresh, release } = provisionNativeDuplicate()
        const base = clicked === 'chat-a' ? 'Chat A' : 'Chat B'
        let started = 0
        mocks.nativeInvoke.mockImplementation(async (command, args) => {
            if (command !== 'pds_duplicate_chat') throw new Error(command)
            const index = started++
            expect(args).toEqual({
                characterId: character.chaId, conversationId: clicked, expectedLibraryIdentity: generation,
                expectedRevision: 30 + index, requestId: ids[index],
            })
            return storeCopy(ids[index], index ? base + ' (Copy 2)' : base + ' (Copy)')
        })

        expect(await duplicateChat(character.chaId, clicked)).toBe(true)
        expect(character.chats[character.chatPage].id).toBe(ids[0])
        expect(await duplicateChat(character.chaId, clicked)).toBe(true)
        expect(character.chats.map(chat => chat.id)).toEqual([ids[1], ids[0], 'chat-a', 'chat-b', 'chat-c'])
        expect(character.chats.slice(0, 2).map(chat => chat.name)).toEqual([base + ' (Copy 2)', base + ' (Copy)'])
        expect(character.chats[character.chatPage].id).toBe(ids[1])
        expect(mocks.readPersistentConversation).not.toHaveBeenCalled()
        expect(mocks.acquireCompleteConversation).not.toHaveBeenCalled()
        expect(mocks.alertError).not.toHaveBeenCalled()
        expect(release).toHaveBeenCalled()
        expect(refresh).toHaveBeenLastCalledWith(32, expect.objectContaining({
            unchangedSelectedConversation: { characterId: character.chaId, conversationId: ids[0] },
        }))
    })

    it.each(['lost reply', 'projection retry', 'revision read retry', 'repeated reply loss', 'busy replay'] as const)(
        'opens exactly one native duplicate after %s', async outcome => {
            const { character, ids, receipt, storeCopy, runtime, refresh, release, readRevision, requireRefresh } = provisionNativeDuplicate()
            const knownReceipt = outcome === 'projection retry' || outcome === 'revision read retry'
            let attempts = 0
            mocks.nativeInvoke.mockImplementation(async (command, args) => {
                if (command !== 'pds_duplicate_chat') throw new Error(command)
                expect(args?.requestId).toBe(ids[0])
                const saved = attempts++ === 0 ? storeCopy(ids[0], 'Chat A (Copy)') : receipt(ids[0])
                if (outcome === 'busy replay' && attempts === 2) throw { code: 'commit-busy' }
                if (!knownReceipt && attempts <= (outcome === 'repeated reply loss' ? 2 : 1)) {
                    throw new Error('Synthetic lost IPC reply')
                }
                return saved
            })
            if (outcome === 'projection retry') {
                refresh.mockImplementationOnce(async revision => {
                    requireRefresh()
                    return { kind: 'committed', revision, projection: 'refresh-required' }
                })
            }
            if (outcome === 'revision read retry') readRevision.mockRejectedValueOnce(new Error('Synthetic revision read failure'))

            const completed = await duplicateChat(character.chaId, 'chat-a')
            if (outcome !== 'lost reply') {
                expect(completed).toBe(false)
                expect(character.chats[character.chatPage].id).toBe('chat-b')
                if (outcome === 'repeated reply loss' || outcome === 'busy replay') expect(release).not.toHaveBeenCalled()
                const { retryCommittedWorkingSetRefreshWithContinuation } = await import('./storage/committedWorkingSetContinuation')
                await retryCommittedWorkingSetRefreshWithContinuation(runtime)
            } else expect(completed).toBe(true)
            const requests = mocks.nativeInvoke.mock.calls.map(([, args]) => args)
            expect(requests.every(args => args === requests[0])).toBe(true)
            expect(attempts).toBe(knownReceipt ? 1 : outcome === 'lost reply' ? 2 : 3)
            expect(character.chats.map(chat => chat.id)).toEqual([ids[0], 'chat-a', 'chat-b', 'chat-c'])
            expect(character.chats[character.chatPage].id).toBe(ids[0])
            expect(mocks.readPersistentConversation).not.toHaveBeenCalled()
            expect(mocks.alertError).not.toHaveBeenCalled()
        },
    )

    it.each(['stale revision', 'deleted source', 'selection changed', 'terminal recovery rejection'] as const)(
        'keeps the current selection when native duplicate encounters %s', async outcome => {
            const { character, ids, storeCopy, runtime, refresh, release, advanceRevision } = provisionNativeDuplicate()
            let attempts = 0
            mocks.nativeInvoke.mockImplementation(async command => {
                if (command !== 'pds_duplicate_chat') throw new Error(command)
                attempts++
                if (outcome === 'stale revision') throw { code: 'revision-conflict', expected: 30, actual: advanceRevision() }
                if (outcome === 'deleted source') throw { code: 'validation', message: 'duplicate-chat-source-missing' }
                if (outcome === 'terminal recovery rejection') {
                    if (attempts < 3) throw new Error('Synthetic lost IPC reply')
                    throw { code: 'validation', message: 'request-id-integrity' }
                }
                character.chatPage = 2
                mocks.navigationGeneration++
                return storeCopy(ids[0], 'Chat A (Copy)')
            })

            expect(await duplicateChat(character.chaId, 'chat-a')).toBe(false)
            if (outcome === 'terminal recovery rejection') {
                expect(release).not.toHaveBeenCalled()
                const { retryCommittedWorkingSetRefreshWithContinuation } = await import('./storage/committedWorkingSetContinuation')
                await retryCommittedWorkingSetRefreshWithContinuation(runtime)
                expect(attempts).toBe(3)
            } else expect(attempts).toBe(1)
            expect(character.chats[character.chatPage].id).toBe(outcome === 'selection changed' ? 'chat-c' : 'chat-b')
            expect(character.chats.map(chat => chat.id)).toEqual(outcome === 'selection changed'
                ? [ids[0], 'chat-a', 'chat-b', 'chat-c'] : ['chat-a', 'chat-b', 'chat-c'])
            if (outcome === 'stale revision') expect(refresh).toHaveBeenCalledWith(31, undefined)
            if (outcome === 'deleted source') expect(refresh).not.toHaveBeenCalled()
            expect(mocks.changeChatTo).not.toHaveBeenCalled()
            expect(release).toHaveBeenCalled()
            expect(mocks.alertError).not.toHaveBeenCalled()
        },
    )

    async function installChatImportStore(destination: ReturnType<typeof buildCharacter>) {
        const { IDBFactory, IDBKeyRange } = await import('fake-indexeddb')
        const { IndexedDbPersistentDataStore } = await import('./storage/indexedDbPersistentDataStore')
        const { capturePersistentRoot } = await import('./storage/persistentDataRuntime')
        const { SaveCoordinator } = await import('./storage/saveCoordinator')
        const { createPersistenceCanonicalCapture } = await import('./storage/reactivePersistenceCapture.svelte')
        const { createPersistentSaveObserverHarness } = await import('./storage/tests/persistentSaveObserverHarness.svelte')
        const initial = structuredClone({
            ...allChatsGolden.database, characters: [destination], botPresets: [],
        }) as unknown as import('./storage/database.svelte').Database
        const indexedDB = new IDBFactory()
        const name = 'single-chat-import'
        const store = new IndexedDbPersistentDataStore(name, indexedDB, IDBKeyRange)
        await store.open()
        const seeded = await store.replaceFromDatabase(initial)
        const reactive = createPersistentSaveObserverHarness(initial)
        const current = () => reactive.database.characters[0]
        mocks.database.characters = reactive.database.characters
        selectedCharID.set(0)
        const capture = createPersistenceCanonicalCapture({
            root: () => reactive.database, presets: () => [], pluginStorage: () => null,
            character: current, characters: () => reactive.database.characters,
        })
        const coordinator = new SaveCoordinator({
            store, canonicalCapture: capture,
            captureRoot: () => capturePersistentRoot(reactive.database), capturePresets: () => [],
            captureCharacters: () => reactive.database.characters, captureSelectedCharacter: current,
            captureCharacter: id => id === current().chaId ? current() : null, replaceDatabase: () => {},
        })
        coordinator.initialize(seeded.revision, initial)
        mocks.getSelectedConversationMode.mockReturnValue('complete')
        mocks.captureSelectedConversationTarget.mockReturnValue({ characterId: current().chaId, conversationId: 'chat-b' })
        mocks.acquireCompleteConversation.mockResolvedValue({ release: () => {} })
        mocks.flushPendingData.mockImplementation(reason => coordinator.flushPendingData(reason))
        return async () => {
            const reopened = new IndexedDbPersistentDataStore(name, indexedDB, IDBKeyRange)
            await reopened.open()
            return (await reopened.materializeDatabase()).characters[0]
        }
    }

    it('exports the nonselected chat and its matching folder, then reimports the complete history', async () => {
        const { characters: [complete], authorNotePresets } = structuredClone(allChatsGolden.database)
        const [storedChat] = complete.chats
        const addedMessages = Array.from({ length: 160 }, (_, index) => ({
            role: 'user',
            data: `synthetic message ${index}`,
            chatId: `single-export-message-${index}`,
            extraMessage: { index },
        }))
        const sourceChat = { ...storedChat, message: [...storedChat.message, ...addedMessages] }
        const resident = { ...complete, chats: complete.chats.map(chat => ({ ...chat, message: [] })) }
        mocks.database.characters.push(resident)
        Object.assign(mocks.database, { authorNotePresets })
        onTestFinished(() => { Reflect.deleteProperty(mocks.database, 'authorNotePresets') })
        selectedCharID.set(0)
        mocks.readPersistentConversation.mockResolvedValue(sourceChat)

        await exportChat(0)

        expect(mocks.readPersistentConversation).toHaveBeenCalledWith(resident.chaId, sourceChat.id, 'export-chat')
        expect(resident.chats[resident.chatPage].id).toBe('chat-a')
        const [fileName, bytes] = mocks.downloadFile.mock.calls[0]
        expect(fileName).toMatch(/^Synthetic; all chats_\d{4}-\d{2}-\d{2}T\d{9}Z_chat\.json$/)
        const webOutput = Buffer.from(bytes)
        const [firstChat] = allChatsGolden.exported.data
        const [firstFolder] = allChatsGolden.exported.folders
        const expectedChat = { ...firstChat, message: [...firstChat.message, ...addedMessages] }
        expect(JSON.parse(webOutput.toString())).toEqual({
            type: 'risuChat', ver: 2, data: expectedChat, folders: [firstFolder],
        })

        const nativeOutputPath = process.env.RISUNEST_SINGLE_CHAT_NATIVE_OUTPUT
        const nativeReopenedPath = process.env.RISUNEST_SINGLE_CHAT_NATIVE_REOPENED
        const nativeReopened = nativeReopenedPath
            ? JSON.parse(readFileSync(nativeReopenedPath, 'utf8')) as { chat: typeof expectedChat; folder: typeof firstFolder }
            : null
        const outputs = [webOutput]
        if (nativeOutputPath) {
            const nativeOutput = readFileSync(nativeOutputPath)
            expect(JSON.parse(nativeOutput.toString())).toEqual(JSON.parse(webOutput.toString()))
            outputs.push(nativeOutput)
        }
        for (const output of outputs) {
            const destination = buildCharacter()
            const existingFolder = { id: firstFolder.id, name: 'Existing folder', folded: false }
            destination.chatFolders.push(existingFolder)
            const readReopened = await installChatImportStore(destination)
            mocks.selectSingleFile.mockResolvedValueOnce({ name: fileName, data: output })
            await importChat()

            expect(mocks.alertError).not.toHaveBeenCalled()
            const persisted = await readReopened()
            const [retainedFolder, importedFolder] = persisted.chatFolders
            expect(retainedFolder).toEqual(existingFolder)
            expect(importedFolder.id).not.toBe(firstFolder.id)
            expect(importedFolder).toEqual({ ...firstFolder, id: importedFolder.id })
            expect(persisted.chats[0].id).not.toBe(sourceChat.id)
            expect(persisted.chats[0]).toEqual({
                ...expectedChat, id: persisted.chats[0].id, folderId: importedFolder.id,
            })
            expect(persisted.chats.slice(1).map(chat => chat.id)).toEqual(['chat-a', 'chat-b', 'chat-c'])
            expect(persisted.chats[persisted.chatPage].id).toBe('chat-b')
            expect(mocks.alertNormal).toHaveBeenLastCalledWith(language.successImport)
            if (nativeReopened) {
                expect(nativeReopened.chat.id).not.toBe(sourceChat.id)
                expect(nativeReopened.folder.id).not.toBe(firstFolder.id)
                expect(nativeReopened.folder).toEqual({ ...importedFolder, id: nativeReopened.folder.id })
                expect(nativeReopened.chat).toEqual({
                    ...persisted.chats[0], id: nativeReopened.chat.id, folderId: nativeReopened.folder.id,
                })
            }
        }
    })

    it.each(['empty', 'multipage'] as const)('exports exact UTF-8 text for a nonselected %s chat', async history => {
        const source = buildSelectedCharacter()
        source.chaId = 'txt-character'
        source.name = '主役 🧭'
        source.firstMessage = 'first\r\nline'
        source.alternateGreetings = ['alternate\r\nline']
        source.chats[0].id = history === 'empty' ? 'txt-empty' : 'txt-clicked'
        source.chats[0].fmIndex = history === 'empty' ? -1 : 0
        source.chats[source.chatPage].id = 'txt-selected'
        source.chats[source.chatPage].bindedPersona = 'active-persona'
        Object.assign(mocks.database, { username: 'Fallback', personas: [{ id: 'active-persona', name: 'Persona Ω' }] })
        onTestFinished(() => {
            Reflect.deleteProperty(mocks.database, 'username')
            Reflect.deleteProperty(mocks.database, 'personas')
        })

        const speaker = buildCharacter()
        speaker.chaId = 'txt-speaker'
        speaker.name = '別の話者'
        mocks.database.characters.push(speaker)

        const tail = Array.from({ length: 160 }, (_, index) => `message ${index}`)
        const message = history === 'empty' ? [] : [
            { role: 'char', data: 'first reply\nraw <tag>' },
            { role: 'user', data: 'user reply\r\nline' },
            { role: 'user', saying: 'txt-speaker', data: 'known speaker' },
            { role: 'char', saying: 'txt-missing-speaker', data: 'missing speaker' },
            ...tail.map(data => ({ role: 'user', data })),
        ]
        mocks.readPersistentConversation.mockResolvedValue({ ...source.chats[0], message })
        mocks.alertSelect.mockResolvedValueOnce('1')

        await exportChat(0)

        expect(mocks.readPersistentConversation).toHaveBeenCalledWith('txt-character', source.chats[0].id, 'export-chat')
        expect(source.chats[source.chatPage].id).toBe('txt-selected')
        const [fileName, bytes] = mocks.downloadFile.mock.calls[0]
        expect(fileName).toMatch(/^主役 🧭_\d{4}-\d{2}-\d{2}T\d{9}Z_chat\.txt$/)
        const greeting = `--主役 🧭\n${history === 'empty' ? 'first' : 'alternate'}\r\nline\n\n`
        const expected = history === 'empty' ? greeting : greeting + [
            '--主役 🧭\nfirst reply\nraw <tag>',
            '--Persona Ω\nuser reply\r\nline',
            '--別の話者\nknown speaker',
            '--Unknown Character\nmissing speaker',
            ...tail.map(data => `--Persona Ω\n${data}`),
        ].join('\n\n')
        const webOutput = Buffer.from(bytes)
        expect(webOutput).toEqual(Buffer.from(new TextEncoder().encode(expected)))

        const nativeOutputPath = history === 'multipage'
            ? process.env.RISUNEST_SINGLE_CHAT_TXT_NATIVE_OUTPUT
            : process.env.RISUNEST_SINGLE_CHAT_TXT_EMPTY_NATIVE_OUTPUT
        if (nativeOutputPath) expect(Buffer.from(readFileSync(nativeOutputPath))).toEqual(webOutput)
    })

    it('round-trips HTML chat entities and empty metadata without changing raw messages', async () => {
        const character = buildSelectedCharacter()
        const source = {
            ...character.chats[0], name: '', note: '', fmIndex: -1,
            message: [{ role: 'user', data: '&lt; &amp; &#34; </div> 🍂', extra: { keep: true } }],
        }
        mocks.readPersistentConversation.mockResolvedValue(source)
        mocks.alertSelect.mockResolvedValueOnce('2').mockResolvedValueOnce('1').mockResolvedValueOnce('0')
        await exportChat(0)

        const [name, data] = mocks.downloadFile.mock.calls[0]
        mocks.editWindowedChatList.mockReturnValue({ kind: 'unsupported' })
        mocks.selectSingleFile.mockResolvedValueOnce({ name, data })
        await importChat()

        expect(mocks.alertError).not.toHaveBeenCalled()
        expect(character.chats[0]).toEqual({ ...source, id: expect.any(String) })
        expect(character.chats[0].id).not.toBe(source.id)
    })

    it('rejects malformed HTML chat metadata', async () => {
        const character = buildSelectedCharacter()
        const malformed = { ...character.chats[0], message: { data: 'not an array' } }
        mocks.editWindowedChatList.mockReturnValue({ kind: 'unsupported' })
        mocks.selectSingleFile.mockResolvedValueOnce({
            name: 'invalid.html', data: new TextEncoder().encode(`<div class="idat">${JSON.stringify(malformed)}</div>`),
        })
        await importChat()

        expect(mocks.alertError).toHaveBeenCalledWith(language.errors.noData)
        expect(character.chats.map(chat => chat.id)).toEqual(['chat-a', 'chat-b', 'chat-c'])
    })

    it('filters markup added by translation from an HTML export and shows names as text', async () => {
        const character = buildCharacter()
        character.name = '<b>A&B</b>'
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        mocks.readPersistentConversation.mockResolvedValue({ ...character.chats[0], fmIndex: -1 })
        // HTML file, then the default '0' answers translate the content and keep names.
        mocks.alertSelect.mockResolvedValueOnce('2')
        vi.mocked(translateHTML).mockResolvedValue('<p>translated <img src="x" onerror="alert(1)"></p>')
        const events: string[] = []
        vi.mocked(beginMobileBackgroundTask).mockImplementationOnce(kind => {
            events.push(`hold ${kind}`)
            return { progress() {}, async dispose() { events.push('release') } }
        })
        mocks.downloadFile.mockImplementationOnce(async () => { events.push('download'); return true })

        await exportChat(0)

        // Translation holds the background task, which ends before the save picker opens.
        expect(events).toEqual(['hold export', 'release', 'download'])
        const exported = Buffer.from(mocks.downloadFile.mock.calls[0][1]).toString()
        expect(exported).toContain('<p>translated <img src="x"></p>')
        expect(exported).not.toContain('onerror')
        expect(exported).toContain('<h2>&lt;b&gt;A&amp;B&lt;/b&gt;</h2>')
        expect(exported).not.toContain('<b>A')
    })

    it.each(['1', '2', '3'].flatMap(mode => [
        { mode, fmIndex: 1, firstMsgIndex: -1, greeting: 'chosen greeting' },
        // Loading a chat fills a missing choice in from its character.
        { mode, fmIndex: undefined, firstMsgIndex: 1, greeting: 'chosen greeting' },
        { mode, fmIndex: undefined, firstMsgIndex: -1, greeting: 'default greeting' },
        { mode, fmIndex: undefined, firstMsgIndex: undefined, greeting: 'default greeting' },
    ]))('exports the greeting the chat uses in mode $mode (chat $fmIndex, character $firstMsgIndex)', async ({ mode, fmIndex, firstMsgIndex, greeting }) => {
        const character = buildCharacter()
        character.firstMessage = 'default greeting'
        character.alternateGreetings = ['other greeting', 'chosen greeting']
        character.firstMsgIndex = firstMsgIndex as number
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        mocks.readPersistentConversation.mockResolvedValue({ ...character.chats[0], fmIndex })
        mocks.alertSelect.mockResolvedValueOnce(mode)
        if (mode !== '1') mocks.alertSelect.mockResolvedValueOnce('1').mockResolvedValueOnce('0')
        mocks.downloadFile.mockResolvedValueOnce(true)

        await exportChat(0)
        if (mode === '3') {
            const offer = mocks.presentAlert.mock.lastCall![0]
            offer.onSelect!(offer.msg.split('||').findIndex(choice => choice.endsWith('(.html)')))
        }

        const exported = await vi.waitFor(() => Buffer.from(mocks.downloadFile.mock.calls[0][1]).toString())
        expect(['default greeting', 'other greeting', 'chosen greeting'].filter(text => exported.includes(text))).toEqual([greeting])
    })

    it.each([true, false])('says an exported chat was saved only when it was (%s)', async (saved) => {
        const character = buildCharacter()
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        mocks.readPersistentConversation.mockResolvedValue({ ...character.chats[0], fmIndex: -1 })
        mocks.readPersistentCompleteCharacter.mockResolvedValue(character)
        for (const mode of ['0', '1', '2']) {
            mocks.alertNormal.mockClear()
            mocks.alertClear.mockClear()
            mocks.alertSelect.mockResolvedValueOnce(mode)
            if (mode === '2') mocks.alertSelect.mockResolvedValueOnce('1').mockResolvedValueOnce('0')
            mocks.downloadFile.mockResolvedValueOnce(saved)
            await exportChat(0)
            expect(mocks.alertNormal.mock.calls, mode).toEqual(saved ? [[language.successExport]] : [])
            // The progress of an HTML export goes away with a cancelled save.
            expect(mocks.alertClear, mode).toHaveBeenCalledTimes(saved ? 0 : 1)
        }
        mocks.alertNormal.mockClear()
        mocks.downloadFile.mockResolvedValueOnce(saved)
        await exportAllChats()
        expect(mocks.alertNormal.mock.calls).toEqual(saved ? [[language.successExport]] : [])
    })

    it('imports the chat of its own HTML export with an empty note and entity text', async () => {
        const character = buildSelectedCharacter()
        const chat = { ...character.chats[0], fmIndex: -1, name: '', note: '', localLore: [],
            message: [{ role: 'user', data: 'Type &quot;&amp;lt;&quot; for <b> & "quotes"', chatId: 'entity' }] }
        mocks.readPersistentConversation.mockResolvedValue(chat)
        mocks.alertSelect.mockResolvedValueOnce('2').mockResolvedValueOnce('1').mockResolvedValueOnce('0')
        mocks.downloadFile.mockResolvedValueOnce(true)
        await exportChat(0)

        mocks.editWindowedChatList.mockReturnValue({ kind: 'unsupported' })
        mocks.selectSingleFile.mockResolvedValueOnce({ name: 'synthetic.html', data: mocks.downloadFile.mock.calls[0][1] })
        await importChat()

        expect(character.chats[0]).toMatchObject({ name: '', note: '', message: chat.message })
        expect(character.chats[0].id).not.toBe(chat.id)
    })

    it.each([
        { mode: '2', name: '"', text: 'bo×××b met ×××BO×××B×××', alt: 'a×××b BO×××B' },
        { mode: '3', name: '"', text: 'bo×××b met ×××BO×××B×××', alt: 'a×××b BO×××B' },
        { mode: '2', name: 'Bo"b', text: '××× met "×××"', alt: 'a"b ×××' },
    ])('hides the name $name in anonymous export mode $mode without changing the markup', async ({ mode, name, text, alt }) => {
        const character = buildCharacter()
        character.name = name
        // The first image is what parseMarkdownSafe makes of `![x onerror=alert(1)//](y)`; the parser stub passes it through.
        character.firstMessage = '<p>bo"b met "BO"B"</p><img src="y" alt="x onerror=alert(1)//"><img src="z" alt="a&quot;b BO&quot;B">'
        mocks.database.characters.push(character)
        selectedCharID.set(0)
        mocks.readPersistentConversation.mockResolvedValue({ ...character.chats[0], fmIndex: -1, message: [] })
        // Export mode, keep the original text, then hide names.
        mocks.alertSelect.mockResolvedValueOnce(mode).mockResolvedValueOnce('1').mockResolvedValueOnce('1')
        mocks.downloadFile.mockResolvedValueOnce(true)

        await exportChat(0)
        if (mode === '3') {
            const offer = mocks.presentAlert.mock.lastCall![0]
            offer.onSelect!(offer.msg.split('||').findIndex(choice => choice.endsWith('(.html)')))
        }

        const exported = await vi.waitFor(() => Buffer.from(mocks.downloadFile.mock.calls[0][1]).toString())
        const exportedDocument = new DOMParser().parseFromString(exported, 'text/html')
        const images = [...exportedDocument.querySelectorAll('img')]
        expect(images.flatMap(image => image.getAttributeNames()).filter(attribute => attribute.startsWith('on'))).toEqual([])
        expect(images.map(image => [image.getAttribute('src'), image.getAttribute('alt')])).toEqual([
            ['y', 'x onerror=alert(1)//'],
            ['z', alt],
        ])
        expect(exportedDocument.querySelector('p')?.textContent).toBe(text)
    })

    it('exports authoritative all-chat v2 data and reimports the ordered histories and folders', async () => {
        const { characters: [complete], authorNotePresets } = structuredClone(allChatsGolden.database)
        const resident = { ...complete, chats: complete.chats.map(chat => ({ ...chat, message: [] })) }
        Object.assign(mocks.database, { authorNotePresets })
        onTestFinished(() => { Reflect.deleteProperty(mocks.database, 'authorNotePresets') })
        mocks.database.characters.push(resident)
        selectedCharID.set(0)
        mocks.readPersistentCompleteCharacter.mockResolvedValue(complete)

        await exportAllChats()

        expect(mocks.readPersistentCompleteCharacter).toHaveBeenCalledWith(
            resident.chaId,
            'export-all-chats',
        )
        const [fileName, bytes] = mocks.downloadFile.mock.calls[0]
        expect(fileName).toMatch(/^Synthetic; all chats_all_chats_.*\.json$/)
        const webOutput = Buffer.from(bytes)
        expect(JSON.parse(webOutput.toString())).toEqual(allChatsGolden.exported)

        const nativeOutputPath = process.env.RISUNEST_ALL_CHATS_NATIVE_OUTPUT
        const outputs = [webOutput]
        if (nativeOutputPath) {
            const nativeOutput = readFileSync(nativeOutputPath)
            expect(JSON.parse(nativeOutput.toString())).toEqual(JSON.parse(webOutput.toString()))
            outputs.push(nativeOutput)
        }
        for (const output of outputs) {
            const destination = buildSelectedCharacter()
            const existingFolder = { id: 'folder-z', name: 'Existing folder', folded: false }
            destination.chatFolders.push(existingFolder)
            mocks.selectSingleFile.mockResolvedValueOnce({ name: fileName, data: output })
            await importChat()

            const { data: exportedChats, folders: exportedFolders } = allChatsGolden.exported
            const [firstFolder, secondFolder] = destination.chatFolders.slice(1)
            expect(destination.chatFolders[0]).toEqual(existingFolder)
            expect(firstFolder.id).not.toBe(existingFolder.id)
            expect(firstFolder).toEqual({ ...exportedFolders[0], id: firstFolder.id })
            expect(secondFolder).toEqual(exportedFolders[1])
            expect(destination.chats.slice(0, 3)).toEqual(exportedChats.map((chat, index) => ({
                ...chat,
                id: destination.chats[index].id,
                ...(index === 0 ? { folderId: firstFolder.id } : {}),
            })))
            expect(destination.chats.slice(0, 3).every((chat, index) => chat.id !== exportedChats[index].id)).toBe(true)
            expect(destination.chats[destination.chatPage].id).toBe('chat-b')
            expect(mocks.alertNormal).toHaveBeenLastCalledWith(language.successImport)
        }
    })

    function provisionNativeChatImport() {
        const character = buildSelectedCharacter()
        const destination = deferred<string | null>()
        const revision = 11
        const generation = 'synthetic-library-generation'
        const jobId = '00000000-0000-4000-8000-000000000001'
        const random = vi.spyOn(crypto, 'randomUUID').mockReturnValue(jobId)
        const refresh = vi.fn(async () => ({ kind: 'committed', revision: revision + 1, projection: 'applied' }))
        const release = vi.fn()
        mocks.desktopExport = true
        mocks.chooseImportSource.mockReturnValueOnce(destination.promise)
        mocks.readLibraryIdentity.mockResolvedValue(generation)
        mocks.capturePersistentMutationToken.mockResolvedValue({ revision })
        mocks.acquireDestructiveReplacementFence.mockResolvedValue({ revision, refreshCommittedWorkingSet: refresh, release })
        onTestFinished(() => {
            mocks.desktopExport = false
            mocks.chooseImportSource.mockReset()
            mocks.readLibraryIdentity.mockReset()
            mocks.capturePersistentMutationToken.mockReset()
            mocks.acquireDestructiveReplacementFence.mockReset()
            mocks.nativeInvoke.mockReset()
            mocks.readNativeFile.mockReset()
            random.mockRestore()
        })
        const start = async (path: string | null, duringPicker?: () => void) => {
            const pending = importChat()
            await vi.waitFor(() => expect(mocks.chooseImportSource).toHaveBeenCalledTimes(1))
            duringPicker?.()
            destination.resolve(path)
            await pending
        }
        return { character, generation, revision, jobId, refresh, release, start }
    }

    it.each(['ordinary result', 'lost start reply', 'lost finalize reply', 'lost committed status reply',
        'JSONL', 'JSONL after navigation', 'JSONL after library replacement'] as const)(
        'adopts a committed native all-chats import once with %s', async outcome => {
            const { character, generation, revision, jobId, refresh, release, start } = provisionNativeChatImport()
            const jsonl = outcome.startsWith('JSONL')
            const path = jsonl ? 'C:\\synthetic\\chat.jsonl' : 'C:\\synthetic\\all-chats.json'
            if (jsonl) {
                Object.assign(mocks.database, { personas: [{ id: 'bound', name: 'Persona Ω' }] })
                onTestFinished(() => { Reflect.deleteProperty(mocks.database, 'personas') })
                mocks.capturePersistentMutationToken.mockImplementationOnce(async () => {
                    character.name = 'Updated character'
                    character.chats[character.chatPage].bindedPersona = 'bound'
                    return { revision }
                })
                refresh.mockImplementationOnce(async () => {
                    mocks.navigationGeneration++
                    mocks.authorityEpoch++
                    character.chats.unshift({ id: jobId, name: 'Imported Chat', note: '', localLore: [], message: [] })
                    character.chatPage++
                    return { kind: 'committed', revision: revision + 1, projection: 'applied' }
                })
                release.mockImplementationOnce(() => {
                    if (outcome === 'JSONL after navigation') mocks.navigationGeneration++
                    if (outcome === 'JSONL after library replacement') mocks.authorityEpoch++
                })
            }
            let finalized = false
            let cancelled = false
            let lostStatus = false
            mocks.nativeInvoke.mockImplementation(async command => {
                if (command === 'native_file_job_start') {
                    if (outcome === 'lost start reply') throw new Error('Synthetic lost start reply')
                    return { jobId }
                }
                if (command === 'native_file_job_status') {
                    if (cancelled) {
                        return { jobId, kind: 'import-all-chats', state: 'cancelled', phase: 'complete',
                            progress: { completedBytes: 1_000_000, completedItems: 1 } }
                    }
                    if (!finalized) {
                        expect(mocks.acquireDestructiveReplacementFence).not.toHaveBeenCalled()
                        return { jobId, kind: 'import-all-chats', state: 'waitingForInput', phase: 'awaiting-activation',
                            progress: { completedBytes: 1_000_000, completedItems: 1 } }
                    }
                    if (!lostStatus && outcome === 'lost committed status reply') {
                        lostStatus = true
                        throw new Error('Synthetic lost status reply')
                    }
                    return { jobId, kind: 'import-all-chats', state: 'succeeded', phase: 'complete',
                        progress: { completedBytes: 1_000_000, completedItems: 1 },
                        result: { revision: revision + 1, sourceBytes: 1_000_000, warningCodes: [] } }
                }
                if (command === 'native_file_job_finalize') {
                    expect(mocks.acquireDestructiveReplacementFence).toHaveBeenCalledWith({ revision })
                    finalized = true
                    if (outcome === 'lost finalize reply') throw new Error('Synthetic lost finalize reply')
                    return 'requested'
                }
                if (command === 'native_file_job_cancel') {
                    if (finalized) return 'tooLate'
                    cancelled = true
                    return 'requested'
                }
                if (command === 'native_file_job_forget') return true
                throw new Error(command)
            })

            await start(path)

            expect(mocks.alertError.mock.calls.map(([error]) => String(error))).toEqual([])
            expect(character.chats[character.chatPage].id).toBe(outcome === 'JSONL' ? jobId : 'chat-b')
            expect(mocks.nativeInvoke).toHaveBeenCalledWith('native_file_job_start', {
                request: { kind: 'import-all-chats', jobId, characterId: character.chaId,
                    ...(jsonl ? { jsonl: { userName: 'Persona Ω', characterName: 'Updated character' } } : {}),
                    expectedRevision: revision, expectedGeneration: generation, source: { type: 'desktopPath', path } },
            })
            expect(mocks.nativeInvoke.mock.calls.filter(([command]) => command === 'native_file_job_start')).toHaveLength(1)
            expect(mocks.nativeInvoke.mock.calls.filter(([command]) => command === 'native_file_job_finalize')).toEqual([
                ['native_file_job_finalize', { jobId, expectedRevision: revision }],
            ])
            if (outcome === 'lost finalize reply' || outcome === 'lost committed status reply') {
                expect(mocks.nativeInvoke).toHaveBeenCalledWith('native_file_job_cancel', { jobId, preventLateStart: true })
            }
            expect(mocks.nativeInvoke).not.toHaveBeenCalledWith('native_file_job_all_chats_source', expect.anything())
            expect(refresh).toHaveBeenCalledWith(revision + 1, { changeSet: {
                root: false, presets: false, pluginStorage: false, characterIds: [character.chaId],
                conversations: jsonl ? [{ characterId: character.chaId, conversationId: jobId }] : [], wholeLibrary: false,
            } })
            expect(release).toHaveBeenCalled()
            expect(mocks.nativeInvoke).toHaveBeenCalledWith('native_file_job_forget', { jobId })
            expect(mocks.selectSingleFile).not.toHaveBeenCalled()
            expect(mocks.readNativeFile).not.toHaveBeenCalled()
            if (jsonl && outcome !== 'JSONL') {
                expect(mocks.alertNormal).not.toHaveBeenCalled()
            } else {
                expect(mocks.alertNormal).toHaveBeenCalledWith(language.successImport)
            }
        },
    )

    it('reports an empty native JSONL import without reading the file into the page', async () => {
        const { character, jobId, start } = provisionNativeChatImport()
        mocks.nativeInvoke.mockImplementation(async command => {
            if (command === 'native_file_job_start') return { jobId }
            if (command === 'native_file_job_forget') return true
            if (command === 'native_file_job_status') {
                return { jobId, kind: 'import-all-chats', state: 'failed', phase: 'complete',
                    progress: { completedBytes: 12, completedItems: 0 },
                    error: { code: 'no-data', message: 'No chat messages' } }
            }
            throw new Error(command)
        })
        await start('C:\\synthetic\\empty.jsonl')

        expect(mocks.alertError).toHaveBeenCalledWith(language.errors.noData)
        expect(mocks.readNativeFile).not.toHaveBeenCalled()
        expect(character.chats[character.chatPage].id).toBe('chat-b')
        expect(mocks.alertNormal).not.toHaveBeenCalled()
    })

    it.each(['local edit', 'selection change', 'JSONL chat switch'] as const)('keeps a %s made during staging without saving the native import', async change => {
        const { character, jobId, refresh, start } = provisionNativeChatImport()
        mocks.database.characters.push(buildCharacter())
        let cancelled = false
        const conflict = new PersistentMutationFencedError()
        mocks.nativeInvoke.mockImplementation(async command => {
            if (command === 'native_file_job_start') return { jobId }
            if (command === 'native_file_job_status') {
                if (cancelled) {
                    return { jobId, kind: 'import-all-chats', state: 'cancelled', phase: 'complete',
                        progress: { completedBytes: 1_000_000, completedItems: 1 } }
                }
                expect(mocks.acquireDestructiveReplacementFence).not.toHaveBeenCalled()
                if (change === 'selection change') {
                    selectedCharID.set(1)
                } else if (change === 'JSONL chat switch') {
                    character.chatPage = 2
                } else {
                    character.chats[1].note = 'Written while staging'
                    mocks.acquireDestructiveReplacementFence.mockRejectedValueOnce(conflict)
                }
                return { jobId, kind: 'import-all-chats', state: 'waitingForInput', phase: 'awaiting-activation',
                    progress: { completedBytes: 1_000_000, completedItems: 1 } }
            }
            if (command === 'native_file_job_cancel') {
                cancelled = true
                return 'requested'
            }
            if (command === 'native_file_job_forget') return true
            throw new Error(command)
        })

        await start(change === 'JSONL chat switch' ? 'C:\\synthetic\\chat.jsonl' : 'C:\\synthetic\\all-chats.json')

        expect(cancelled).toBe(true)
        expect(mocks.nativeInvoke).not.toHaveBeenCalledWith('native_file_job_finalize', expect.anything())
        expect(mocks.nativeInvoke).not.toHaveBeenCalledWith('native_file_job_all_chats_source', expect.anything())
        expect(refresh).not.toHaveBeenCalled()
        expect(character.chats.map(chat => chat.id)).toEqual(['chat-a', 'chat-b', 'chat-c'])
        expect(mocks.alertNormal).not.toHaveBeenCalled()
        if (change === 'local edit') {
            expect(character.chats[1].note).toBe('Written while staging')
            expect(mocks.alertError).toHaveBeenCalledWith(conflict)
        } else {
            if (change === 'JSONL chat switch') expect(character.chats[character.chatPage].id).toBe('chat-c')
            else expect(get(selectedCharID)).toBe(1)
            expect(mocks.alertError).not.toHaveBeenCalled()
        }
    })

    async function importNativeCompatibility(
        compat: Uint8Array<ArrayBuffer>,
        path: string,
    ) {
        const { character, revision, jobId, refresh, start } = provisionNativeChatImport()
        const reads: number[] = []
        let retained = true
        mocks.nativeInvoke.mockImplementation(async (command, args) => {
            if (command === 'native_file_job_start') return { jobId }
            if (command === 'native_file_job_status') {
                return { jobId, kind: 'import-all-chats', state: 'succeeded', phase: 'complete',
                    progress: { completedBytes: compat.length, completedItems: 1 },
                    result: { revision, sourceBytes: compat.length, warningCodes: ['all-chats-compatibility'] } }
            }
            if (command === 'native_file_job_all_chats_source' && retained) {
                const { offset, length } = args as { offset: number; length: number }
                reads.push(length)
                return compat.slice(offset, offset + length).buffer
            }
            if (command === 'native_file_job_forget') {
                retained = false
                return true
            }
            throw new Error(command)
        })

        await start(path)

        expect(character.chats[character.chatPage].id).toBe('chat-b')
        expect(retained).toBe(false)
        expect(mocks.acquireDestructiveReplacementFence).not.toHaveBeenCalled()
        expect(mocks.nativeInvoke).not.toHaveBeenCalledWith('native_file_job_finalize', expect.anything())
        expect(refresh).not.toHaveBeenCalled()
        expect(mocks.selectSingleFile).not.toHaveBeenCalled()
        expect(mocks.readNativeFile).not.toHaveBeenCalled()
        expect(mocks.alertNormal).toHaveBeenCalledWith(language.successImport)
        expect(mocks.alertError).not.toHaveBeenCalled()
        return { character, reads }
    }

    it('handles all-chats v1 with the same picker and ordered compatibility source bytes', async () => {
        const messages = [{ role: 'user', data: '한글 🐿️', chatId: 'legacy-message' }]
        const compat = new TextEncoder().encode(JSON.stringify({ type: 'risuAllChats', ver: 1, data: [
            { id: 'legacy-id', name: 'Version 1', note: '', message: messages },
            { id: 'chat-a', name: 'Duplicate ID', note: '', message: [] },
        ] }) + ' '.repeat(1024 * 1024))
        const { character, reads } = await importNativeCompatibility(compat, 'C:\\synthetic\\all-chats-v1.json')

        expect(reads).toEqual([1024 * 1024, compat.length - 1024 * 1024])
        expect(character.chats.map(chat => chat.name)).toEqual(['Version 1', 'Duplicate ID', 'Chat A', 'Chat B', 'Chat C'])
        expect(character.chats[0]).toMatchObject({ id: 'legacy-id', message: messages, localLore: [], fmIndex: -1 })
        expect(character.chats[1].id).not.toBe('chat-a')
    })

    it.each(['legacy v1', 'v2 array', 'external v2 object'] as const)(
        'imports a single-chat %s from the retained native selection', async format => {
            const chat = { id: 'source-chat', name: 'Synthetic chat', note: '', localLore: [], message: [
                { role: 'user', data: '한글 🐿️', chatId: 'external-message' },
            ] }
            const external = { ...chat, bindedBotPreset: 'external-preset',
                savedToggleValues: { toggle_keep: 'set', toggle_drop: 1, dropped: 'unused' },
                message: [{ ...chat.message[0], role: 'char', swipes: ['other', chat.message[0].data], swipeId: 1 }] }
            const data = format === 'legacy v1' ? chat : format === 'v2 array'
                ? [chat, { ...chat, id: 'second-source', name: 'Second chat' }] : external
            const bytes = new TextEncoder().encode(JSON.stringify({ type: 'risuChat', ver: format === 'legacy v1' ? 1 : 2, data }))
            const { character, reads } = await importNativeCompatibility(bytes, 'C:\\synthetic\\single-chat.json')
            const imported = character.chats[0]
            expect(reads).toEqual([bytes.length])
            expect(imported.id).not.toBe(chat.id)
            if (format === 'external v2 object') {
                expect(imported.promptPresetId).toBe('external-preset')
                expect(imported).not.toHaveProperty('bindedBotPreset')
                expect(imported.savedToggleValues).toEqual({ toggle_keep: 'set' })
                const variants = imported.message[0].responseVariants
                expect(variants?.selectedId).toBe('external-message:1')
                expect(variants?.candidates.map(candidate => candidate.messages[0].data)).toEqual(['other', chat.message[0].data])
            } else {
                expect(imported.message).toEqual(chat.message)
                if (format === 'legacy v1') expect(imported.fmIndex).toBe(-1)
            }
            const unchanged = ['Chat A', 'Chat B', 'Chat C']
            expect(character.chats.map(entry => entry.name)).toEqual(format === 'v2 array'
                ? [chat.name, 'Second chat', ...unchanged] : [chat.name, ...unchanged])
        },
    )

    it('leaves chats and folders untouched after a malformed single-chat JSON tail', async () => {
        const character = buildSelectedCharacter()
        const malformed = '{"type":"risuChat","ver":2,"data":{"name":"Synthetic","message":[]},"folders":[{"id":"synthetic"}]} broken'
        mocks.selectSingleFile.mockResolvedValueOnce({ name: 'malformed.json', data: new TextEncoder().encode(malformed) })
        await importChat()
        expect(mocks.alertError).toHaveBeenCalledWith(expect.any(SyntaxError))
        expect(mocks.alertNormal).not.toHaveBeenCalled()
        expect(character.chatFolders).toEqual([])
        expect(character.chats.map(chat => chat.id)).toEqual(['chat-a', 'chat-b', 'chat-c'])
        expect(character.chats[character.chatPage].id).toBe('chat-b')
    })

    it('imports the selected native HTML file directly through the existing compatibility converter', async () => {
        const { character, start } = provisionNativeChatImport()
        const path = 'C:\\synthetic\\chat.html'
        const data = { name: 'Embedded chat', note: 'note', localLore: [], message: [] }
        mocks.readNativeFile.mockResolvedValueOnce(new TextEncoder().encode('<div class="idat">' + JSON.stringify(data) + '</div>'))

        await start(path)

        expect(character.chats[0]).toMatchObject(data)
        expect(character.chats[character.chatPage].id).toBe('chat-b')
        expect(mocks.readNativeFile).toHaveBeenCalledWith(path)
        expect(mocks.selectSingleFile).not.toHaveBeenCalled()
        expect(mocks.nativeInvoke).not.toHaveBeenCalled()
        expect(mocks.alertNormal).toHaveBeenCalledWith(language.successImport)
    })

    it.each(['cancelled', 'character changed', 'library changed'] as const)(
        'leaves the chat list alone when the native picker is %s', async outcome => {
            const { character, start } = provisionNativeChatImport()
            const other = buildCharacter()
            mocks.database.characters.push(other)
            await start(outcome === 'cancelled' ? null : 'C:\\synthetic\\all-chats.json', () => {
                if (outcome === 'character changed') selectedCharID.set(1)
                if (outcome === 'library changed') mocks.readLibraryIdentity.mockResolvedValue('replacement-generation')
            })
            for (const existing of [character, other]) {
                expect(existing.chats.map(chat => chat.id)).toEqual(['chat-a', 'chat-b', 'chat-c'])
                expect(existing.chats[existing.chatPage].id).toBe('chat-b')
            }
            expect(mocks.nativeInvoke).not.toHaveBeenCalled()
            expect(mocks.selectSingleFile).not.toHaveBeenCalled()
            expect(mocks.readNativeFile).not.toHaveBeenCalled()
            expect(mocks.alertNormal).not.toHaveBeenCalled()
            expect(mocks.alertError).not.toHaveBeenCalled()
        },
    )

    function exportDialog() {
        return buildNativeFileJobDialogModel(get(nativeFileOperation), get(nativeFileOperationOutcome), Date.now())
    }

    it.each(['published', 'translation failed', 'cancelled'] as const)('renders bounded native HTML pages when %s', async outcome => {
        const character = buildSelectedCharacter()
        character.name = 'Before flush'
        mocks.desktopExport = true
        mocks.chooseExportDestination.mockResolvedValueOnce('synthetic.html')
        mocks.alertSelect.mockResolvedValueOnce('2').mockResolvedValueOnce('0').mockResolvedValueOnce('1')
        const failure = new Error('synthetic translation failure')
        const translated: string[] = []
        const renewal = deferred<null>()
        const secondMessage = deferred<void>()
        const exchanges: string[] = []
        const translation = deferred<void>()
        let translationSignal: AbortSignal | undefined
        if (outcome !== 'translation failed') vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] })
        vi.mocked(translateHTML).mockImplementation(async (data, _reverse, _character, _chatId, _regenerate, _context, signal) => {
            translated.push(data)
            if (outcome === 'published' && data === 'one') await vi.advanceTimersToNextTimerAsync()
            if (data === 'two') secondMessage.resolve()
            if (outcome === 'translation failed') throw failure
            if (outcome === 'cancelled') {
                translationSignal = signal
                await translation.promise
            }
            return `<p onclick="bad()">${data} PINNED</p>`
        })
        onTestFinished(() => {
            mocks.desktopExport = false
            mocks.nativeInvoke.mockReset()
            vi.mocked(translateHTML).mockReset()
            if (outcome !== 'translation failed') vi.useRealTimers()
            return dismissNativeFileOperationOutcome()
        })
        const replies: unknown[] = []
        const jobId = 'synthetic-html'
        let cancelled = false
        let complete = false
        mocks.nativeInvoke.mockImplementation(async (command, args) => {
            if (command === 'native_file_job_start') return { jobId }
            if (command === 'native_file_job_cancel') { cancelled = true; return true }
            if (command === 'native_file_job_forget') return true
            if (command === 'native_file_job_status') return {
                jobId, kind: 'export-chat-html', state: cancelled ? 'cancelled' : complete ? 'succeeded' : 'running',
                phase: complete ? 'complete' : 'writing-export',
                progress: { completedBytes: 0, completedItems: 0 },
                result: complete ? { warningCodes: [], sourceBytes: 500 } : undefined,
            }
            if (command === 'text_markdown') return (args!.request as { texts: { text: string }[] }).texts.map(({ text }) => ({ kind: 'html', html: text }))
            if (command !== 'native_file_job_chat_html_page') throw new Error(`Unexpected command: ${command}`)
            if (args?.reply) {
                exchanges.push('reply')
                replies.push(args.reply)
            } else if (translated.length) {
                exchanges.push('renew')
                return renewal.promise
            }
            if (replies.length === 2) { complete = true; return null }
            const first = replies.length === 0
            return {
                characterName: 'Pinned', total: 2, page: first ? 7 : 8, start: first ? 0 : 2,
                messages: first ? ['one', 'two'] : ['greeting'],
            }
        })

        const pending = exportChat(0)
        try {
            if (outcome === 'published') {
                // Finish rendering while the page lease renewal is still in flight.
                await Promise.race([secondMessage.promise, pending])
                expect(exportDialog()).toMatchObject({ indeterminate: false, overallPercent: 50 })
                await vi.advanceTimersByTimeAsync(0)
                exchanges.push('renewed')
            } else if (outcome === 'cancelled') {
                await vi.waitFor(() => expect(translated).toEqual(['one']))
                expect(alertWait).not.toHaveBeenCalled()
                expect(exportDialog()).toMatchObject({
                    open: true, terminal: null, cancelVisible: true, cancelEnabled: true,
                    cancelLabel: language.risuNest.importDialog.cancelExport,
                })
                cancelActiveNativeFileOperation()
                expect(translationSignal?.aborted).toBe(true)
                // Even a translator that ignores abort must not hold the job or renew its lease.
                await vi.waitFor(() => expect(exportDialog().terminal?.state).toBe('cancelled'))
                await vi.runOnlyPendingTimersAsync()
                expect(exchanges).toEqual([])
            }
        } finally {
            translation.resolve()
            renewal.resolve(null)
            await pending
        }

        expect(mocks.nativeInvoke).toHaveBeenCalledWith('native_file_job_start', {
            request: expect.objectContaining({ kind: 'export-chat-html', userName: '×××' }),
        })
        expect(mocks.nativeInvoke).toHaveBeenCalledWith('native_file_job_forget', { jobId })
        expect(mocks.readPersistentConversation).not.toHaveBeenCalled()
        expect(mocks.downloadFile).not.toHaveBeenCalled()
        expect(mocks.alertNormal).not.toHaveBeenCalled()
        expect(mocks.alertError).not.toHaveBeenCalled()
        const { terminal } = exportDialog()
        if (outcome === 'published') {
            expect(exchanges).toEqual(['renew', 'renewed', 'reply', 'reply'])
            expect(translated).toEqual(['one', 'two', 'greeting'])
            expect(replies).toEqual([
                { page: 7, html: ['<p>one ×××</p>', '<p>two ×××</p>'] },
                { page: 8, html: ['<p>greeting ×××</p>'] },
            ])
            expect(terminal).toMatchObject({ state: 'succeeded', summary: language.risuNest.importDialog.resultExportSucceeded })
        } else {
            expect(cancelled).toBe(true)
            expect(replies).toEqual([])
            expect(translated).toEqual(['one'])
            if (outcome === 'translation failed') {
                expect(terminal).toMatchObject({ state: 'failed', details: expect.stringContaining(failure.message) })
            }
        }
    })

    it.each(['failed', 'cancelled'] as const)('warns once about a partial chat file when export is %s', async outcome => {
        buildSelectedCharacter()
        mocks.desktopExport = true
        onTestFinished(() => {
            mocks.desktopExport = false
            return dismissNativeFileOperationOutcome()
        })
        mocks.chooseExportDestination.mockResolvedValueOnce('synthetic.html')
        mocks.alertSelect.mockResolvedValueOnce('2').mockResolvedValueOnce('1').mockResolvedValueOnce('0')
        const failure = outcome === 'cancelled' ? new DOMException('Cancelled', 'AbortError') : new Error('Storage full')
        mocks.flushPendingData.mockRejectedValueOnce(Object.assign(failure, { warningCodes: ['partial-destination-may-remain'] }))

        await exportChat(0)

        const warning = language.screenshotPartialDestinationMayRemain
        const { terminal, warnings } = exportDialog()
        expect(terminal?.state).toBe(outcome)
        if (outcome === 'failed') expect(terminal?.details).toContain(failure.message)
        expect(warnings).toEqual([warning])
        expect(mocks.alertError).not.toHaveBeenCalled()
        expect(mocks.alertNormal).not.toHaveBeenCalled()
    })

    const exportOutcomes = ['published', 'picker cancelled', 'library replaced', 'chat removed', 'job cancelled'] as const
    const exportCases = (['json', 'txt', 'html', 'all'] as const).flatMap(scope => exportOutcomes.map(outcome => ({
        scope, outcome, userName: scope === 'txt' ? 'Active at TXT choice' : scope === 'html' ? 'Active at HTML choice' : undefined,
    })))
    exportCases.push({ scope: 'txt', outcome: 'published', userName: undefined })
    it.each(exportCases)(
        'keeps native $scope chat export pinned to the clicked target when $outcome with name $userName',
        async ({ scope, outcome, userName }) => {
            const clicked = buildSelectedCharacter()
            clicked.name = 'Clicked. character'
            const isSingle = scope !== 'all'
            const format = deferred<string>()
            const other = buildCharacter()
            mocks.database.characters.push(other)
            mocks.desktopExport = true
            mocks.authorityEpoch = 2
            let flushed = false
            let startedAfterFlush = false
            const destination = deferred<string | null>()
            const singleText = scope === 'txt' || scope === 'html'
            const path = singleText ? `C:\\synthetic\\chat.${scope}` : 'C:\\synthetic\\chats.json'
            const removed = 'pinned conversation does not exist'
            const jobId = 'synthetic-all-chats'
            const status: NativeFileJobStatus = {
                jobId,
                kind: 'export-all-chats',
                state: 'succeeded',
                phase: 'complete',
                progress: { completedBytes: 200, completedItems: 1 },
                result: {
                    revision: 12, sourceBytes: 200, sourceFingerprintKind: 'whole-file-sha256',
                    sourceSha256: 'c'.repeat(64), characterCount: 1, presetCount: 0, warningCodes: [],
                },
            }
            mocks.chooseExportDestination.mockReturnValueOnce(destination.promise)
            mocks.flushPendingData.mockImplementationOnce(async () => { flushed = true })
            mocks.nativeInvoke.mockImplementation(async command => {
                if (command === 'native_file_job_start') {
                    startedAfterFlush = flushed
                    return { jobId }
                }
                if (command === 'native_file_job_forget') return true
                if (command !== 'native_file_job_status') throw new Error(`Unexpected native command: ${command}`)
                if (outcome === 'chat removed') {
                    return { ...status, state: 'failed', result: undefined, error: { code: 'invalid-input', message: removed } }
                }
                if (outcome === 'job cancelled') return { ...status, state: 'cancelled', result: undefined }
                return status
            })
            if (singleText) {
                clicked.chats[0].bindedPersona = 'clicked-chat'
                clicked.chats[clicked.chatPage].bindedPersona = 'original-active-chat'
                other.chats[other.chatPage].bindedPersona = 'active-at-save'
                Object.assign(mocks.database, {
                    personas: [
                        { id: 'clicked-chat', name: 'Clicked chat name' },
                        { id: 'original-active-chat', name: 'Original active name' },
                        { id: 'active-at-format', ...(userName === undefined ? {} : { name: userName }) },
                        { id: 'active-at-save', name: 'Active at destination' },
                    ],
                })
            }
            onTestFinished(() => {
                Reflect.deleteProperty(mocks.database, 'personas')
                mocks.desktopExport = false
                mocks.nativeInvoke.mockReset()
                if (scope === 'html') return dismissNativeFileOperationOutcome()
            })

            if (isSingle) mocks.alertSelect.mockReturnValueOnce(format.promise)
            const pending = isSingle ? exportChat(0) : exportAllChats()
            if (isSingle) {
                expect(mocks.alertSelect).toHaveBeenCalledWith([
                    'Export as JSON', 'Export as TXT', 'Export as HTML File', 'Export as HTML Embed',
                ])
                expect(mocks.chooseExportDestination).not.toHaveBeenCalled()
                // Use the chat originally clicked even when its row moves behind the format menu.
                const [first, second, third] = clicked.chats
                clicked.chats = [second, third, first]
                clicked.chatPage = 0
                if (singleText) clicked.chats[clicked.chatPage].bindedPersona = 'active-at-format'
                if (scope === 'html') mocks.alertSelect.mockResolvedValueOnce('1').mockResolvedValueOnce('0')
                format.resolve(scope === 'txt' ? '1' : scope === 'html' ? '2' : '0')
            }
            const suggestedName = {
                json: /^Clicked character_\d{4}-\d{2}-\d{2}T\d{9}Z_chat\.json$/,
                txt: /^Clicked character_\d{4}-\d{2}-\d{2}T\d{9}Z_chat\.txt$/,
                html: /^Clicked character_\d{4}-\d{2}-\d{2}T\d{9}Z_chat\.html$/,
                all: /^Clicked character_all_chats_.*\.json$/,
            }[scope]
            await vi.waitFor(() => expect(mocks.chooseExportDestination).toHaveBeenCalledWith({
                defaultPath: expect.stringMatching(suggestedName),
            }))
            mocks.database.characters.reverse()
            expect(mocks.database.characters[get(selectedCharID)]).toBe(other)
            if (outcome === 'library replaced') mocks.authorityEpoch++
            destination.resolve(outcome === 'picker cancelled' ? null : path)
            await pending

            expect(mocks.readPersistentCompleteCharacter).not.toHaveBeenCalled()
            expect(mocks.readPersistentConversation).not.toHaveBeenCalled()
            expect(mocks.downloadFile).not.toHaveBeenCalled()
            expect(clicked.chats[clicked.chatPage].id).toBe('chat-b')
            expect(other.chats[other.chatPage].id).toBe('chat-b')
            expect(mocks.database.characters[get(selectedCharID)]).toBe(other)
            if (outcome !== 'picker cancelled' && outcome !== 'library replaced') {
                expect(startedAfterFlush).toBe(true)
                // The job pins what is current when it starts, so the request names no revision.
                expect(mocks.nativeInvoke).toHaveBeenCalledWith('native_file_job_start', {
                    request: {
                        kind: { json: 'export-chat', txt: 'export-chat-txt', html: 'export-chat-html', all: 'export-all-chats' }[scope],
                        characterId: clicked.chaId,
                        ...(isSingle ? { conversationId: 'chat-a' } : {}),
                        ...(singleText ? { userName: String(userName) } : {}),
                        destination: path,
                    },
                })
            } else {
                expect(mocks.nativeInvoke).not.toHaveBeenCalled()
            }
            if (scope === 'html') {
                expect(mocks.alertNormal).not.toHaveBeenCalled()
                expect(mocks.alertError).not.toHaveBeenCalled()
                const { open, terminal } = exportDialog()
                expect(open).toBe(outcome !== 'picker cancelled')
                if (outcome === 'published') expect(terminal?.state).toBe('succeeded')
                if (outcome === 'job cancelled') expect(terminal?.state).toBe('cancelled')
                if (outcome === 'library replaced') {
                    expect(terminal).toMatchObject({
                        state: 'failed',
                        reason: language.risuNest.importDialog.reasonExportRevisionConflict,
                        details: expect.stringContaining(language.risuSaveRevisionConflict),
                    })
                }
                if (outcome === 'chat removed') expect(terminal).toMatchObject({ state: 'failed', details: expect.stringContaining(removed) })
            } else if (outcome === 'published') {
                expect(mocks.alertNormal).toHaveBeenCalledWith(language.successExport)
                expect(mocks.alertError).not.toHaveBeenCalled()
            } else {
                expect(mocks.alertNormal).not.toHaveBeenCalled()
                if (outcome === 'picker cancelled' || outcome === 'job cancelled') expect(mocks.alertError).not.toHaveBeenCalled()
                if (outcome === 'library replaced') expect(mocks.alertError).toHaveBeenCalledWith(new Error(language.risuSaveRevisionConflict))
                if (outcome === 'chat removed') expect(mocks.alertError).toHaveBeenCalledWith(expect.objectContaining({ code: 'invalid-input', message: removed }))
            }
        },
    )
})
