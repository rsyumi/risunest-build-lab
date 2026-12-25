import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { IDBFactory, IDBKeyRange } from 'fake-indexeddb'
import legacyAccountFixture from '../../../../tests/fixtures/rust-core/formats/w8-official-legacy.json'
import { mount, tick, unmount } from 'svelte'
import { get, type Writable } from 'svelte/store'
import type { PlatformShape } from 'src/ts/platform.testSupport'
import type { createNativeJobHost } from 'src/ts/storage/nativeFileJobs.testSupport'

const h = vi.hoisted(() => ({
    platform: { runtime: 'tauri', os: 'windows' } as PlatformShape,
    host: undefined as ReturnType<typeof createNativeJobHost> | undefined,
    runtime: undefined as unknown,
    refreshRevision: undefined as Writable<unknown> | undefined,
    file: undefined as File | undefined,
    checkbox: vi.fn(),
    confirm: vi.fn(),
    error: vi.fn(),
    state: { db: {} as Record<string, unknown> },
}))
vi.mock('@tauri-apps/api/core', async (original) => ({
    ...await original<typeof import('@tauri-apps/api/core')>(),
    invoke: (command: string, args?: Record<string, unknown>) => h.host!.dependencies.invoke(command, args),
}))
vi.mock('@tauri-apps/plugin-dialog', () => ({ open: async () => 'C:\\synthetic\\library.risudat', save: vi.fn() }))
vi.mock('@tauri-apps/plugin-fs', () => ({ stat: async () => ({ size: 128 }) }))
vi.mock('@tauri-apps/plugin-os', () => ({ platform: () => 'windows' }))
vi.mock('src/ts/storage/deviceBackup/selectionDialog', () => ({
    selectPortableBackupRestore: async () => ({library:true, deviceSections:['hypa','local-plugins','local-settings']}),
}))
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule(() => h.platform))
vi.mock('src/ts/alert', () => ({ alertConfirm: h.confirm, alertCheckboxConfirm: h.checkbox, alertActionConfirm: vi.fn(), alertError: h.error, alertNormal: vi.fn(), openRisuAccountLogin: vi.fn() }))
// Keep the file picker and the detached database preparation dependencies local to the fixture.
vi.mock('src/ts/util', () => ({
    checkNullish: (value: unknown) => value === null || value === undefined,
    decryptBuffer: vi.fn(), encryptBuffer: vi.fn(), selectSingleFile: vi.fn(),
    selectFileByDom: async () => h.file ? [h.file] : null,
}))
vi.mock('src/ts/process/memory/hypav3', () => ({
    createHypaV3Preset: (name: string, settings: unknown) => ({ name, settings }),
}))
// The library holds characters, and no sync target is connected.
vi.mock('src/ts/storage/libraryCharacters', () => ({ hasLibraryCharacters: async () => true }))
vi.mock('src/ts/storage/sync/bindingRegistry', () => ({
    bindSyncTarget: vi.fn(),
    prepareBoundLibraryReplacement: async () => ({ bound: false, state: { targetAuthority: '1' }, fence: async () => {}, assertAuthority: async () => {}, resume: async () => {}, release: () => {} }),
}))
vi.mock('src/ts/storage/sync/bindingNative', () => ({ createNativeSyncBindingBridge: () => ({ state: async () => ({ target: { kind: 'none' } }) }) }))
vi.mock('src/ts/storage/persistentDataRuntime.svelte', async () => {
    h.refreshRevision = (await import('svelte/store')).writable<unknown>(null)
    return { getPersistentDataRuntime: () => h.runtime, persistentWorkingSetRefreshRevision: h.refreshRevision }
})
vi.mock('src/ts/plugins/apiV3/v3.svelte', () => ({ fencePluginExecutionForAuthorityReplacement: async () => {}, invalidatePluginCachesAfterAuthorityReplacement: async () => {}, restartPluginsAfterAuthorityReplacement: async () => {} }))
vi.mock('src/ts/plugins/plugins.svelte', () => ({ loadPlugins: async () => {}, loadPluginsAfterAuthoritativeRestore: async () => {} }))
vi.mock('src/ts/storage/deviceStateRestore', () => ({ flushDeviceStateBeforeRestore: async () => {}, refreshDeviceStateAfterRestore: async () => {} }))
vi.mock('src/ts/storage/sync/serverSyncProduction', () => ({
    connectServerSync: vi.fn(), dismissServerSyncConnectionFailure: vi.fn(), holdServerSyncAfterRestore: vi.fn(), resumeServerSyncAfterBackup: vi.fn(),
    getServerSyncController: () => ({ snapshot: () => ({ status: { configured: false }, paused: false }), subscribe: () => () => {}, ensureStatus: vi.fn(), assertFileOperationAvailable() {} }),
}))
vi.mock('src/ts/storage/sync/serverSyncQr', () => ({ canScanServerRegistration: false }))
vi.mock('src/ts/storage/sync/external/bridge', () => ({ getExternalStorageBridge: () => ({}) }))
vi.mock('src/ts/storage/sync/external/production', () => ({ refreshExternalStorageProductionState: vi.fn(), requestExternalStorageRestore: vi.fn() }))
vi.mock('src/ts/storage/officialAccountMessage', () => ({ isExpectedHubMessage: vi.fn(), resolveExpectedOfficialAccountMessageUrl: vi.fn() }))
vi.mock('src/ts/characterCards', () => ({ hubURL: 'https://synthetic.invalid' }))
vi.mock('src/ts/globalApi.svelte', () => ({ getVersionString: () => 'synthetic', downloadFile: vi.fn() }))
vi.mock('src/ts/gui/colorscheme', async original => ({
    ...await original<typeof import('src/ts/gui/colorscheme')>(), updateTextThemeAndCSS: vi.fn(),
}))
vi.mock('src/ts/storage/database.svelte', async original => ({
    ...await original<typeof import('src/ts/storage/database.svelte')>(), setPreset: vi.fn(),
}))
vi.mock('src/ts/stores.svelte', () => ({ DBState: h.state }))
vi.mock('src/lib/Setting/Pages/ServerSyncSettings.svelte', () => ({ default: () => {} }))
vi.mock('src/lib/Setting/ExternalStorage/ConnectionForm.svelte', () => ({ default: () => {} }))
vi.mock('src/lib/Others/Onboarding/onboardingWeave', () => ({ observeOnboardingWeave: () => () => {} }))
import { language } from 'src/lang'
import type { Database } from 'src/ts/storage/database.svelte'
import { dismissNativeFileOperationOutcome, nativeFileOperationOutcome, waitForActiveNativeFileOperation, type NativeFileOperationOutcome } from 'src/ts/storage/nativeFileJobManager'
import { createNativeJobHost as jobHost, restoreRuntime, status } from 'src/ts/storage/nativeFileJobs.testSupport'
import { capturePersistentRoot, createPersistentDataRuntime } from 'src/ts/storage/persistentDataRuntime'
import { encodeRisuSaveLegacy } from 'src/ts/storage/risuSave'
import { prepareDatabaseForPersistence, preparePersistentRootForWorkingSet } from 'src/ts/storage/databasePreparation'
import { IndexedDbPersistentDataStore } from 'src/ts/storage/indexedDbPersistentDataStore'
import { runNativeOfficialAccountSnapshotRestore } from 'src/ts/storage/nativeFileJobs'
import { UNOWNED_PLUGIN_OWNER } from 'src/ts/plugins/pluginOwner'
import { configureNativeOfficialAccountFlow, createNativeOfficialAccountFlow, restoreNativeOfficialAccountCandidate } from 'src/ts/storage/sync/nativeOfficialAccountFlow'
import { OfficialAccountSnapshotAdapter } from 'src/ts/storage/sync/officialAccountSnapshot'
import { createOfficialAssetLedger } from 'src/ts/storage/sync/officialAssetLedger'
import { createPersistentStoreHarness } from '../../../../tests/support/persistentStoreHarness'
import Onboarding from './Onboarding.svelte'
import { onboardingHold } from './onboardingGate'
import { retryCommittedWorkingSetRefreshWithContinuation } from 'src/ts/storage/committedWorkingSetContinuation'

const library = (username: string, characterId: string) => ({
    username,
    botPresets: [],
    characters: [{ type: 'character', chaId: characterId, name: characterId, chats: [] }],
}) as unknown as Database

let component: ReturnType<typeof mount> | undefined
let target: HTMLDivElement
beforeEach(() => {
    vi.clearAllMocks()
    // A question, if one appeared, is declined, so the import ends either way.
    h.checkbox.mockResolvedValue({ confirmed: false, checked: false })
    h.confirm.mockResolvedValue(false)
    h.state.db = { language: 'en', characters: [] }
    target = document.createElement('div')
    document.body.append(target)
})
afterEach(async () => {
    if (component) await unmount(component)
    component = undefined
    configureNativeOfficialAccountFlow(null)
    target.remove()
    // The finished operation stays on screen until it is closed.
    await dismissNativeFileOperationOutcome()
})

async function chooseImport() {
    const choose = (label: string) => {
        const button = [...target.querySelectorAll('button')].find((candidate) =>
            candidate.querySelector('b')?.textContent === label || candidate.textContent?.trim() === label)
        expect(button).toBeDefined()
        button!.click()
    }
    component = mount(Onboarding, { target })
    await tick()
    choose(language.risuNest.onboarding.home.importTitle)
    await tick()
    choose(language.risuNest.onboarding.import.choose)
}

const asked = () => h.checkbox.mock.calls.length + h.confirm.mock.calls.length > 0

it.each([
    ['block-risu-save', 'refresh'], ['block-risu-save', 'lost-ack'], ['block-risu-save', 'unchanged'],
    ['portable', 'refresh'], ['portable', 'lost-ack'], ['portable', 'bodies'], ['portable', 'bodies-stuck'],
] as const)('recovers the original %s onboarding import after %s without activating twice', async (format, failure) => {
    h.platform = {runtime: 'tauri', os: 'windows'}
    let database = library('Existing', 'existing')
    const storage = await createPersistentStoreHarness(database)
    let refreshFails = false
    const runtime = createPersistentDataRuntime({
        store: storage.store,
        state: {
            captureRoot: () => capturePersistentRoot(database), capturePresets: () => database.botPresets,
            captureSelectedCharacter: () => null, captureCharacter: id => database.characters.find(c => c.chaId === id) ?? null,
            getSelectedCharacterId: () => undefined,
            replaceDatabase: value => { database = structuredClone(value) },
            publishCharacter: vi.fn(), publishConversation: vi.fn(),
        },
        prepareDatabase: async value => { if (refreshFails) throw Error('Synthetic refresh failure'); return value },
        prepareRoot: async value => { if (refreshFails) throw Error('Synthetic refresh failure'); return value },
        onWorkingSetRefreshRequired: revision => h.refreshRevision!.set(revision),
    })
    await runtime.initializeActiveWorkingSet(database)
    h.runtime = runtime
    let activated = false
    let resolved = false
    let selected = false, adopted = false, bodiesRetried = false
    let result = {revision: storage.revision + 1, sourceBytes: 128, sourceFingerprintKind: format === 'portable' ? 'portable-catalog-sha256' as const : 'whole-file-sha256' as const,
        sourceSha256: 'c'.repeat(64), characterCount: 1, presetCount: 0, warningCodes: []}
    h.host = jobHost([], {
        native_backup_source_format: format,
        native_file_job_status: () => {
            const kind = format === 'portable' ? 'restore-portable-backup' : 'restore-block-risu-save'
            if (format === 'portable' && !selected) return {...status('waitingForInput'), kind, phase:'awaiting-backup-selection',
                restorePreview:{libraryIncluded:true, repairRequired:false, deviceSections:['hypa','local-plugins','local-settings']}}
            if (!activated) return {...status('waitingForInput'), kind, phase: 'awaiting-activation'}
            if (!resolved && (failure === 'lost-ack' || failure === 'unchanged')) throw {code: 'activation-outcome-unresolved', message: 'Synthetic pending receipt'}
            if (format === 'portable') {
                const pending = (failure === 'bodies' && !bodiesRetried) || failure === 'bodies-stuck'
                return {...status(!adopted ? 'running' : pending ? 'failed' : 'succeeded', adopted && !pending ? result : undefined), kind,
                    phase: adopted ? 'complete' : 'activating-database', activationRevision:result.revision, activationAuthority:'1',
                    deviceSessionId:'synthetic-device', restoreAdoptionConfirmed:adopted,
                    portableBodyRetry:{pending, available:pending, sourceRequired:false, stagingId:'synthetic-stage', catalogSha256:'c'.repeat(64)},
                }
            }
            return failure === 'unchanged' ? status('cancelled') : status('succeeded', result)
        },
        native_portable_select_sections: () => { selected = true },
        native_device_backup_recovery_complete: () => {},
        pds_open: () => ({revision:result.revision}),
        native_portable_confirm_restore_adoption: () => { adopted = true },
        native_portable_retry_restore_bodies: () => {
            if (failure === 'bodies-stuck') throw {code: 'synthetic-body-failure', message: 'Synthetic body failure'}
            bodiesRetried = true
        },
        native_file_job_finalize: async () => {
            activated = true
            if (failure !== 'unchanged') {
                result = {...result, revision: (await storage.store.replaceFromDatabase(library('Restored', 'restored'))).revision}
            }
            refreshFails = failure === 'refresh' || failure.startsWith('bodies')
        },
    })
    await chooseImport()
    await vi.waitFor(() => expect(get(nativeFileOperationOutcome)?.error?.recoveryRequired).toBe(true))
    await tick()
    expect(h.error).not.toHaveBeenCalled()
    expect(get(onboardingHold)).toBe(true)
    const labels = () => [...target.querySelectorAll('button')].map(b => b.textContent?.trim())
    expect(labels()).not.toContain(language.risuNest.importDialog.close)
    // The screen still waits for its refresh, so the reader cannot move on yet.
    expect(labels()).not.toContain(language.risuNest.onboarding.import.next)
    if (failure === 'lost-ack' || failure === 'unchanged') {
        await runtime.retryCommittedWorkingSetRefresh().catch(() => {})
        expect(() => runtime.assertPersistentMutationAllowed()).toThrow()
        expect(get(onboardingHold)).toBe(true)
    }
    resolved = true
    refreshFails = false
    await retryCommittedWorkingSetRefreshWithContinuation(runtime)
    await tick()
    if (failure.startsWith('bodies')) {
        expect(get(onboardingHold)).toBe(true)
        expect(get(nativeFileOperationOutcome)?.status?.portableBodyRetry?.pending).toBe(true)
        expect(target.textContent).toContain(language.risuNest.importDialog.resultAssetsIncomplete)
        expect(labels()).toEqual(expect.arrayContaining([language.retry, language.risuNest.onboarding.import.next]))
        const retry = [...target.querySelectorAll('button')].find(b => b.textContent?.trim() === language.retry)
        retry!.click()
        if (failure === 'bodies-stuck') {
            // The failed retry never read a job status, so it cannot offer another retry.
            await vi.waitFor(() => {
                const outcome = get(nativeFileOperationOutcome)
                expect([outcome?.error?.code, outcome?.status]).toEqual(['portable-bodies-incomplete', undefined])
            })
            await tick()
            expect(get(onboardingHold)).toBe(true)
            expect(target.textContent).toContain(language.risuNest.importDialog.resultAssetsIncomplete)
            expect(labels()).not.toContain(language.retry)
            // The data is restored, so the missing assets do not keep the reader in onboarding.
            const next = [...target.querySelectorAll('button')].find(b => b.textContent?.trim() === language.risuNest.onboarding.import.next)
            next!.click()
        }
        await vi.waitFor(() => expect(get(onboardingHold)).toBe(false))
        await tick()
    }
    if (failure === 'unchanged') {
        expect(get(onboardingHold)).toBe(true)
        expect(get(nativeFileOperationOutcome)?.state).toBe('cancelled')
        expect(get(nativeFileOperationOutcome)?.error?.recoveryRequired).toBe(false)
        expect(database.username).toBe('Existing')
        expect(h.state.db.didFirstSetup).not.toBe(true)
    } else {
        expect(get(onboardingHold)).toBe(false)
        expect(target.textContent).toContain(language.risuNest.onboarding.done.title)
        expect(database.username).toBe('Restored')
        expect(get(nativeFileOperationOutcome)).toBeNull()
        expect(() => runtime.assertPersistentMutationAllowed()).not.toThrow()
    }
    expect(h.host.commands().filter(c => c === 'native_file_job_start')).toHaveLength(1)
    expect(h.host.commands().filter(c => c === 'native_file_job_finalize')).toHaveLength(1)
})

it.each([
    { source: 'self-contained TS control', cold: false, approve: true },
    { source: 'cold compatibility restore', cold: true, approve: true },
    { source: 'declined cold compatibility restore', cold: true, approve: false },
])('runs the $source from the official account restore button', async ({ cold, approve }) => {
    h.platform = { runtime: 'tauri', os: 'windows' }
    const credential = { id: 'synthetic-account', token: 'synthetic-token', data: {} }
    h.state.db.account = credential
    let database = library('Existing', 'existing')
    const idb = new IDBFactory()
    const name = 'synthetic-official-account'
    const store = new IndexedDbPersistentDataStore(name, idb, IDBKeyRange)
    await store.open()
    await store.replaceFromDatabase(database)
    const runtime = createPersistentDataRuntime({
        store,
        state: {
            captureRoot: () => capturePersistentRoot(database), capturePresets: () => database.botPresets,
            captureSelectedCharacter: () => null, captureCharacter: id => database.characters.find(c => c.chaId === id) ?? null,
            getSelectedCharacterId: () => undefined,
            replaceDatabase: value => { database = structuredClone(value) },
            publishCharacter: vi.fn(), publishConversation: vi.fn(),
        },
        prepareDatabase: prepareDatabaseForPersistence,
        prepareRoot: preparePersistentRootForWorkingSet,
    })
    await runtime.initializeActiveWorkingSet(database)
    h.runtime = runtime
    const before = (await store.readRoot()).revision
    const replace = vi.spyOn(store, 'replaceFromDatabase')

    const remote = structuredClone(legacyAccountFixture)
    const coldIndex = 'w8-cold-index'
    const bytes = encodeRisuSaveLegacy(cold ? {
        ...remote, pluginCustomStorage: { ...remote.pluginCustomStorage, _coldpluginIndex: coldIndex },
    } : remote)
    const unreachable = () => { throw new Error('Unexpected write or asset transfer from the compatibility reader') }
    const readItem = vi.fn(async (_key: string) => ({ kind: 'value' as const, bytes }))
    const readRemote = vi.fn(async (_key: string) => ({ kind: 'present' as const, value: {
        type: 'risu-plugin-storage-index', version: 1, trash: [],
        entries: [{ k: 'w8-cold', s: '"resolved synthetic value"' }],
    } }))
    const adapter = new OfficialAccountSnapshotAdapter({
        store, account: { readItem, writeItem: unreachable }, cold: { readRemote },
        resolveBlobs: unreachable, prepareCandidate: prepareDatabaseForPersistence,
        restoreCandidate: (candidate, revision, signal) => restoreNativeOfficialAccountCandidate(
            runtime, candidate, revision, signal, [language.risuNest.backup.officialRestoreInlayWarning],
        ),
        ledger: createOfficialAssetLedger({ getItem: () => null, setItem() {}, removeItem() {} }, credential.id),
        getAccountId: () => credential.id, markPublished: unreachable,
    })
    const restart = vi.fn(async () => {})
    h.host = jobHost([{
        ...status('failed'), kind: 'restore-official-account-snapshot',
        error: { code: 'compatibility-required', message: 'Synthetic cold index' },
    }])
    configureNativeOfficialAccountFlow(createNativeOfficialAccountFlow({
        initialCredential: credential,
        credentialVault: { read: async () => null, write: async () => {}, clear: async () => {} },
        sionywVault: { read: async () => null, write: async () => {}, clear: async () => {} }, endSionywLogin: async () => {},
        adapter, restart,
        flushPendingData: reason => runtime.flushPendingData(reason), getRevision: () => runtime.revision,
        setRouting() {}, clearLegacyFallback() {}, flushMetadata: async () => {}, clearMetadata: async () => {}, resetAccountSession() {},
        // The supported native transfer is observed at the real Rust job boundary. The self-contained case
        // here runs the current TypeScript implementation as a control for the same synthetic input.
        ...(cold ? { nativeRestore: (account, options) => runNativeOfficialAccountSnapshotRestore(runtime, {
            baseUrl: 'http://127.0.0.1', credential: { kind: 'risu-auth', token: account.token },
        }, options, h.host!.dependencies) } : {}),
    }))

    let finishConsent!: (choice: { confirmed: boolean; checked: boolean }) => void
    h.checkbox.mockImplementationOnce(() => new Promise(resolve => { finishConsent = resolve }))
    const click = async (label: string) => {
        const button = [...target.querySelectorAll('button')].find(candidate =>
            candidate.querySelector('b')?.textContent === label || candidate.textContent?.trim() === label)
        expect(button).toBeDefined()
        button!.click()
        await tick()
    }
    component = mount(Onboarding, { target })
    await tick()
    const labels = language.risuNest.onboarding
    await click(labels.home.syncTitle)
    await click(labels.sync.accountTitle)
    await click(labels.account.cont)
    await click(labels.accountFound.restore)
    let confirmed = false
    try {
        await vi.waitFor(() => expect(finishConsent).toBeDefined())
        const awaitingConsent = await store.readRoot()
        expect(awaitingConsent.value.username).toBe('Existing')
        expect(awaitingConsent.revision).toBe(before)
        expect(replace).not.toHaveBeenCalled()
        expect(restart).not.toHaveBeenCalled()
        expect(readItem.mock.calls.map(([key]) => key)).toEqual(['database/database.bin'])
        expect(readRemote.mock.calls.map(([key]) => key)).toEqual(cold ? [coldIndex] : [])
        expect(h.host.commands()).toEqual(cold ? ['native_file_job_start', 'native_file_job_status', 'native_file_job_forget'] : [])
        if (cold) expect(h.host.calls[0][1]).toEqual({ request: {
            kind: 'restore-official-account-snapshot', baseUrl: 'http://127.0.0.1',
            credential: { kind: 'risu-auth', token: credential.token }, expectedRevision: before,
        } })
        confirmed = approve
    } finally {
        finishConsent?.({ confirmed, checked: confirmed })
        await waitForActiveNativeFileOperation()
    }
    expect(h.checkbox).toHaveBeenCalledOnce()
    expect(replace).toHaveBeenCalledTimes(approve ? 1 : 0)
    expect(restart).toHaveBeenCalledTimes(approve ? 1 : 0)
    if (approve) {
        expect(replace.mock.calls[0][1]).toBe(before)
        expect(get(nativeFileOperationOutcome)?.state).toBe('succeeded')
    }
    const reopened = new IndexedDbPersistentDataStore(name, idb, IDBKeyRange)
    await reopened.open()
    const root = await reopened.readRoot()
    expect(root.revision).toBe(before + Number(approve))
    if (!approve) {
        expect(root.value.username).toBe('Existing')
        expect(await reopened.readCharacter('existing')).not.toBeNull()
        expect(await reopened.readCharacter('w8-keep')).toBeNull()
        expect(await reopened.listPluginStorage()).toEqual([])
        expect(get(nativeFileOperationOutcome)?.state).toBe('cancelled')
        return
    }
    const restored = await reopened.materializeDatabase()
    expect(root.value).toMatchObject({
        username: 'W8 profile',
        globalChatVariables: { incoming: 'from the legacy file' },
        explicitGlobalChatVariables: { incoming: 'from the legacy file' },
        protectedPresetValues: { fallbackWhenBlankResponse: true },
        botPresetsId: 'incoming-second',
        selectedPersona: 'w8-persona-b',
        characterOrder: ['w8-keep'],
    })
    expect(root.value.explicitGlobalChatVariables).not.toHaveProperty('stale')
    expect(restored.botPresets[restored.botPresetsId]).toMatchObject({ id: 'incoming-second', fallbackWhenBlankResponse: true })
    expect(restored.personas[restored.selectedPersona]?.id).toBe('w8-persona-b')
    expect(restored.characters.map(character => character.chaId)).toEqual(['w8-keep'])
    expect(restored.characters[0]).toMatchObject({ image: 'assets/w8-avatar.png', chats: [{
        id: 'w8-thread', message: [{ chatId: 'w8-message', role: 'char', data: 'Restored W8' }],
    }] })
    const expectedPlugins = {
        ...legacyAccountFixture.pluginCustomStorage, ...(cold ? { 'w8-cold': 'resolved synthetic value' } : {}),
    }
    const storedPlugins = await reopened.listPluginStorage()
    expect(storedPlugins.map(entry => [entry.owner, entry.key])).toEqual(
        Object.keys(expectedPlugins).sort().map(key => [UNOWNED_PLUGIN_OWNER, key]),
    )
    for (const [key, value] of Object.entries(expectedPlugins)) {
        expect((await reopened.readPluginStorage(UNOWNED_PLUGIN_OWNER, key))?.value).toEqual(value)
    }
})

it.each([false, true])('continues after an account restore cancellation only when assets were stopped (%s)', async assetsStopped => {
    h.platform = { runtime: 'tauri', os: 'windows' }
    const database = { ...library('Restored', 'restored'), language: 'en', didFirstSetup: true }
    h.state.db = database
    const outcome = {
        kind: 'import', format: 'library-backup', state: 'cancelled', startedAt: 0, finishedAt: 1000,
        observedStages: assetsStopped ? ['downloading-account-assets', 'finishing-account-restore'] : ['downloading-account-backup'],
        warningCodes: [], partialWritesPossible: assetsStopped,
        status: {
            ...status('cancelled'), kind: 'restore-official-account-snapshot',
            ...(assetsStopped ? {
                activationRevision: 18,
                officialAssets: {
                    operationId: 'synthetic-account-restore', phase: 'finishing', state: 'cancelled',
                    counts: { required: 10, alreadyPresent: 2, installed: 3, missing: 0, failed: 0, notAttempted: 5 },
                },
            } : {}),
        },
    } satisfies NativeFileOperationOutcome
    nativeFileOperationOutcome.set(outcome)
    h.refreshRevision!.set(assetsStopped ? 18 : null)
    component = mount(Onboarding, { target })
    await tick()
    const buttons = () => [...target.querySelectorAll('button')]
    const labels = () => buttons().map(button => button.textContent?.trim())
    expect(get(onboardingHold)).toBe(true)
    expect(labels()).not.toContain(language.risuNest.onboarding.import.next)
    if (!assetsStopped) {
        expect(labels()).toContain(language.risuNest.importDialog.close)
        return
    }
    expect(target.textContent).toContain(language.risuNest.importDialog.resultAccountAssetsStopped)
    expect(labels()).toContain(language.retry)
    h.refreshRevision!.set(null)
    await tick()
    expect(labels()).toEqual(expect.arrayContaining([language.retry, language.risuNest.onboarding.import.next]))
    expect(labels()).not.toContain(language.risuNest.importDialog.close)
    buttons().find(button => button.textContent?.trim() === language.risuNest.onboarding.import.next)!.click()
    await tick()
    expect(get(onboardingHold)).toBe(false)
    expect(get(nativeFileOperationOutcome)).toBeNull()
    expect(target.textContent).toContain(language.risuNest.onboarding.done.title)
    expect(h.state.db).toBe(database)
    expect(h.error).not.toHaveBeenCalled()
})

it('restores a backup picked during onboarding over a library with characters without asking', async () => {
    h.platform = { runtime: 'tauri', os: 'windows' }
    const result = { revision: 18, sourceBytes: 128, sourceFingerprintKind: 'whole-file-sha256' as const, sourceSha256: 'a'.repeat(64), characterCount: 1, presetCount: 0, warningCodes: [] }
    h.host = jobHost([{ ...status('waitingForInput'), phase: 'awaiting-activation' }, status('succeeded', result)], {
        native_backup_source_format: 'block-risu-save',
    })
    const acquire = vi.fn()
    h.runtime = restoreRuntime(17, { acquire })
    await chooseImport()

    await vi.waitFor(() => expect(asked() || h.host!.commands().includes('native_file_job_forget')).toBe(true), { timeout: 3000 })
    expect(h.checkbox).not.toHaveBeenCalled()
    expect(h.confirm).not.toHaveBeenCalled()
    expect(h.error).not.toHaveBeenCalled()
    expect(acquire).toHaveBeenCalledOnce()
    expect(h.host.commands()).toContain('native_file_job_finalize')
    expect(h.host.commands()).not.toContain('native_file_job_cancel')
})

it('imports a RisuSave picked during onboarding on the web over a library with characters without asking', async () => {
    h.platform = { runtime: 'web', os: 'windows' }
    h.file = new File([encodeRisuSaveLegacy(library('Imported user', 'imported'))], 'library.risudat')
    let database = library('Existing user', 'existing')
    const storage = await createPersistentStoreHarness(structuredClone(database))
    const runtime = createPersistentDataRuntime({
        store: storage.store,
        state: {
            captureRoot: () => capturePersistentRoot(database),
            capturePresets: () => database.botPresets,
            captureSelectedCharacter: () => null,
            captureCharacter: (id) => database.characters.find((character) => character.chaId === id) ?? null,
            getSelectedCharacterId: () => undefined,
            replaceDatabase: (replacement) => { database = structuredClone(replacement) },
            publishCharacter: vi.fn(),
            publishConversation: vi.fn(),
        },
        prepareDatabase: async (value) => value,
    })
    await runtime.initializeActiveWorkingSet(database)
    h.runtime = runtime
    await chooseImport()

    const imported = async () => (await storage.store.readRoot()).value.username === 'Imported user'
    await vi.waitFor(async () => expect(asked() || h.error.mock.calls.length > 0 || await imported()).toBe(true), { timeout: 3000 })
    expect(h.checkbox).not.toHaveBeenCalled()
    expect(h.confirm).not.toHaveBeenCalled()
    expect(h.error).not.toHaveBeenCalled()
    const stored = await storage.store.materializeDatabase((await storage.store.readRoot()).revision)
    expect(stored.username).toBe('Imported user')
    expect(stored.characters.map((character) => character.chaId)).toEqual(['imported'])
})
