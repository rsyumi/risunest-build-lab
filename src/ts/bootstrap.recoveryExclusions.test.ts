import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { BootstrapTestState } from './bootstrap.testSupport'

const startupMocks = vi.hoisted(() => ({
    checkNativeStartupStatus: vi.fn(), storeUpgradeText: vi.fn(), upgradeStoreAtStart: vi.fn(async () => false),
}))
const defaultPlugins = vi.hoisted(() => ({ startDefaultPluginBootstrap: vi.fn() }))
vi.mock('./plugins/defaultPluginBootstrap.svelte', () => defaultPlugins)
const startup = vi.hoisted((): BootstrapTestState => ({
    native: true, exclusions: [], database: {} as any, reachUi: false,
    takeRendererRecovery: vi.fn(async () => false),
    credential: { id: 'synthetic-account', token: 'synthetic-token' },
    readVault: vi.fn(), reconcile: vi.fn(), external: vi.fn(), transports: vi.fn(), stages: vi.fn(),
    serverPaused: true, lwwRunning: false, exitDrain: vi.fn(), serverDrain: vi.fn(),
    stop: new Error('synthetic bootstrap test reached UI'),
    markers: { getItem: vi.fn(() => null), setItem: vi.fn(), removeItem: vi.fn(), flush: vi.fn(async () => {}) },
}))

vi.mock('svelte/store', async (importOriginal) => ({
    ...await importOriginal<typeof import('svelte/store')>(),
    get: vi.fn(() => false),
}))
vi.mock('@tauri-apps/plugin-fs', async () => (await import('./bootstrap.testSupport')).tauriFsModule())
vi.mock('@tauri-apps/api/webviewWindow', async () => (await import('./bootstrap.testSupport')).webviewWindowModule())
vi.mock('@tauri-apps/api/core', async () => (await import('./bootstrap.testSupport')).tauriCoreModule())
vi.mock('@tauri-apps/api/path', async () => (await import('./bootstrap.testSupport')).tauriPathModule())
vi.mock('./util', async () => (await import('./bootstrap.testSupport')).utilModule())
vi.mock('./gui/animation', async () => (await import('./bootstrap.testSupport')).animationModule())
vi.mock('./gui/colorscheme', async () => (await import('./bootstrap.testSupport')).colorschemeModule(startup))
vi.mock('./observer.svelte', async () => (await import('./bootstrap.testSupport')).observerModule())
vi.mock('./gui/guisize', async () => (await import('./bootstrap.testSupport')).guisizeModule())
vi.mock('./hotkey', async () => (await import('./bootstrap.testSupport')).hotkeyModule())
vi.mock('./process/modules', async () => (await import('./bootstrap.testSupport')).modulesModule())
vi.mock('./drive/accounter', async () => (await import('./bootstrap.testSupport')).accounterModule())
vi.mock('./storage/remoteSaveCleanup', async () => (await import('./bootstrap.testSupport')).remoteSaveCleanupModule())
vi.mock('./model/modellist', async () => (await import('./bootstrap.testSupport')).modellistModule())
vi.mock('./nativeScreenshotArchiveWriter', async () => (await import('./bootstrap.testSupport')).nativeScreenshotArchiveWriterModule())
vi.mock('./storage/nativePersistentMaintenance', async () => (await import('./bootstrap.testSupport')).nativePersistentMaintenanceModule())
vi.mock('./storage/nativeFileJobs', async () => (await import('./bootstrap.testSupport')).nativeFileJobsModule())
vi.mock('./storage/androidRisuSaveRouteProduction.svelte', async () => (await import('./bootstrap.testSupport')).androidRisuSaveRouteModule())
vi.mock('./storage/iosFiles', async () => (await import('./bootstrap.testSupport')).iosFilesModule())
vi.mock('./platform', async () => (await import('./platform.testSupport')).platformModule(() => (
    // bootstrap.ts reads only isTauri, isTauriAndroid and isTauriDesktop; iOS is the native shape that leaves the
    // desktop window and Android lifecycle paths out of these tests.
    startup.native ? { runtime: 'tauri', os: 'ios' } : { runtime: 'web', os: 'windows' })))
vi.mock('./storage/deviceSettings', async () => (await import('./bootstrap.testSupport')).deviceSettingsModule(startup))
vi.mock('./storage/persistentStorageRuntime', async () => (await import('./bootstrap.testSupport')).persistentStorageRuntimeModule())
vi.mock('./storage/storeCompaction', async () => (await import('./bootstrap.testSupport')).storeCompactionModule())
vi.mock('./storage/nativeFileJobRecovery', async original => ({
    ...(await import('./bootstrap.testSupport')).nativeFileJobRecoveryModule(),
    acknowledgeRecoveredNativeRestores: (await original<typeof import('./storage/nativeFileJobRecovery')>()).acknowledgeRecoveredNativeRestores,
}))
vi.mock('./storage/persistentBootstrap', async () => (await import('./bootstrap.testSupport')).persistentBootstrapModule(startup))
vi.mock('./storage/database.svelte', async () => (await import('./bootstrap.testSupport')).databaseModule(startup))
vi.mock('./storage/databasePreparation', async () => (await import('./bootstrap.testSupport')).databasePreparationModule())
vi.mock('./storage/workingSetCatalog', async () => (await import('./bootstrap.testSupport')).workingSetCatalogModule())
vi.mock('./storage/workingSetResidency', async () => (await import('./bootstrap.testSupport')).workingSetResidencyModule())
vi.mock('./storage/persistentDataRuntime.svelte', async () => (await import('./bootstrap.testSupport')).persistentDataRuntimeModule())
vi.mock('./plugins/plugins.svelte', async () => (await import('./bootstrap.testSupport')).pluginsModule())
vi.mock('./storage/accountStorage', async () => (await import('./bootstrap.testSupport')).accountStorageModule())
vi.mock('./sionyw', async () => (await import('./sionyw.testSupport')).sionywModule())
vi.mock('./storage/nativeAccountCredential', async () => (await import('./bootstrap.testSupport')).nativeAccountCredentialModule(startup))
vi.mock('./storage/nativeDeviceSettings', async () => (await import('./bootstrap.testSupport')).nativeDeviceSettingsModule())
vi.mock('./storage/sync/officialAccountSnapshot', async () => (await import('./bootstrap.testSupport')).officialAccountSnapshotModule())
vi.mock('./storage/sync/officialAccountBootstrap', async () => (await import('./bootstrap.testSupport')).officialAccountBootstrapModule())
vi.mock('./storage/sync/officialAssetLedger', async () => (await import('./bootstrap.testSupport')).officialAssetLedgerModule())
vi.mock('./storage/accountAssetAccess', async () => (await import('./bootstrap.testSupport')).accountAssetAccessModule())
vi.mock('./storage/sync/nativeOfficialAccountFlow', async () => (await import('./bootstrap.testSupport')).nativeOfficialAccountFlowModule())
vi.mock('./storage/sync/nativeOfficialPublicationJob', async () => (await import('./bootstrap.testSupport')).nativeOfficialPublicationJobModule())
vi.mock('./storage/sync/nativeOfficialPublicationRecovery', async () => (await import('./bootstrap.testSupport')).nativeOfficialPublicationRecoveryModule(startup))
vi.mock('./storage/platformBlobStore', async () => (await import('./bootstrap.testSupport')).platformBlobStoreModule())
vi.mock('./storage/sync/syncConflictBackup', async () => (await import('./bootstrap.testSupport')).syncConflictBackupModule())
vi.mock('./storage/sync/syncConflictSummary', async () => (await import('./bootstrap.testSupport')).syncConflictSummaryModule())
vi.mock('./storage/persistentRecordIterator', async () => (await import('./bootstrap.testSupport')).persistentRecordIteratorModule())
vi.mock('./process/coldstorage.svelte', async () => (await import('./bootstrap.testSupport')).coldStorageModule())
vi.mock('./globalApi.svelte', () => ({
    forageStorage: { Init: vi.fn(async () => {}), isAccount: false, setAccountModeForSession: vi.fn() }, saveDb: vi.fn(),
    getUncleanables: vi.fn(), getBasename: vi.fn(), invalidateAssetSourceCache: vi.fn(), setUsingSw: vi.fn(),
}))
vi.mock('./stores.svelte', async () => (await import('./bootstrap.testSupport')).storesModule())
vi.mock('./alert', async () => (await import('./bootstrap.testSupport')).alertModule())
vi.mock('./characterCards', async () => (await import('./bootstrap.testSupport')).characterCardsModule())
vi.mock('./storage/androidSafBridge', async () => (await import('./bootstrap.testSupport')).androidSafBridgeModule())
vi.mock('./storage/lifecycleCommit', async () => (await import('./bootstrap.testSupport')).lifecycleCommitModule())
vi.mock('./nativeStartup', () => startupMocks)


vi.mock('./storage/deviceMarkers', async () => (await import('./bootstrap.testSupport')).deviceMarkersModule(startup))
vi.mock('./storage/recoveryMode.svelte', async (importOriginal) => ({
    ...await importOriginal<typeof import('./storage/recoveryMode.svelte')>(),
    finishBoot: vi.fn(async () => {}),
    takeRendererRecovery: startup.takeRendererRecovery,
}))
vi.mock('./storage/bootAttempt', async () => (await import('./bootstrap.testSupport')).bootAttemptModule(startup))
vi.mock('./ui/yieldToUi', async () => (await import('./bootstrap.testSupport')).yieldToUiModule())
vi.mock('./nativeLocalUrls', async () => (await import('./bootstrap.testSupport')).nativeLocalUrlsModule())
vi.mock('./iosNative', async () => (await import('./bootstrap.testSupport')).iosNativeModule())
vi.mock('./storage/sync/external/production', async () => (await import('./bootstrap.testSupport')).externalStorageProductionModule(startup))
vi.mock('./storage/sync/external/lwwProduction', async () => (await import('./bootstrap.testSupport')).externalLwwProductionModule(startup))
vi.mock('./storage/syncExitCoordinator', async () => (await import('./bootstrap.testSupport')).syncExitCoordinatorModule())
vi.mock('./storage/syncExitProduction', async () => (await import('./bootstrap.testSupport')).syncExitProductionModule())
vi.mock('./storage/sync/serverSyncProduction', async () => (await import('./bootstrap.testSupport')).serverSyncProductionModule(startup))
vi.mock('./storage/sync/external/bridge', async () => (await import('./bootstrap.testSupport')).externalStorageBridgeModule())
vi.mock('./process/transformers', async () => (await import('./bootstrap.testSupport')).transformersModule())
vi.mock('./process/files/inlayProviderImage', async () => (await import('./bootstrap.testSupport')).inlayProviderImageModule())

import { getPersistentDataRuntime, configurePersistentDataRuntime, initializeActiveWorkingSet } from './storage/persistentDataRuntime.svelte'
import { checkpointNativePersistentStore } from './storage/nativePersistentMaintenance'
import { NativeGenerationGuard } from './storage/nativeGenerationGuard'
import type { WorkingSetCommit } from './storage/persistentDataStore'
import { PersistentMutationFencedError } from './storage/saveCoordinator'
import { SaveCoordinator, makeStore, committedChanges, captureRoot, makeDatabase } from './storage/saveCoordinator.testSupport'
import { loadData } from './bootstrap'
import { changeLanguage, language } from 'src/lang'
import { languageEnglish } from 'src/lang/en'
import { languageKorean } from 'src/lang/ko'
import { bootstrapPersistentDatabase } from './storage/persistentBootstrap'
import { safeStructuredClone } from './safeStructuredClone'
import { afterPluginsStarted, keepPluginsOffForThisStart, loadPlugins } from './plugins/plugins.svelte'
import { pluginStartupGate, configurePluginStartup, setPluginStartupSyncExcluded, retryPluginStartup } from './plugins/pluginStartupGate'
import { shouldReconcileNativeFileJobs, reconcileNativeFileJobsBeforeBootstrap } from './storage/nativeFileJobRecovery'
import { alertConfirm, alertError, alertNormal, alertRisuServiceTOS, alertToast, alertTOS, waitAlert } from './alert'
import { invoke } from '@tauri-apps/api/core'
import { initializePersistentStorage } from './storage/persistentStorageRuntime'
import { compactRequestedStoreAtStart, showStoreCompactionNotice } from './storage/storeCompaction'
import { upgradeStoreAtStart } from './nativeStartup'
import { bootFailure, loadedStore, LoadingStatusState } from './stores.svelte'
import { loadRisuAccountData } from './drive/accounter'
import { isSionywActive, loginToSionyw } from './sionyw'
import { allowSionywRelogin, requestSionywRelogin, SionywLoginRequiredError } from './storage/accountRequest'
import { initializeOfficialAccountBootstrap } from './storage/sync/officialAccountBootstrap'
import { initializeNativeSyncBindings, installServerSyncProduction } from './storage/sync/serverSyncProduction'
import { createSyncExitCoordinator } from './storage/syncExitCoordinator'
import { trackCharacterRemoval } from './characterRemovals.svelte'
import { getExternalStorageBridge } from './storage/sync/external/bridge'
import { beginDisplayWork, installDisplayRecovery, isDisplayRecoveryMarked } from './displayRecovery.svelte'
import { characterURLImport, registerOpenedFileImports } from './characterCards'
import { allowNativeGenerationNavigation, isGenerationReserved, noteNativeSend, reserveGeneration, setGenerationBackground } from './process/generationState'

beforeEach(() => {
    vi.clearAllMocks()
    vi.mocked(shouldReconcileNativeFileJobs).mockReturnValue(false)
    vi.mocked(reconcileNativeFileJobsBeforeBootstrap).mockResolvedValue({
        pendingRestoreAcknowledgements: [], pendingOfficialPublications: [], interruptedRestores: [],
        libraryRestoreCommitted: false, pendingSnapshotBodies: [],
    })
    startup.reachUi = false
    vi.stubGlobal('localStorage', { getItem: () => null, setItem: vi.fn(), removeItem: vi.fn() })
    vi.stubGlobal('navigator', {})
    startup.database = { characters: [], botPresets: [], account: { id: 'web-account', token: 'synthetic-web-token' } }
    startup.readVault.mockResolvedValue(startup.credential)
    vi.spyOn(console, 'error').mockImplementation(() => undefined)
})

afterEach(() => {
    setPluginStartupSyncExcluded(false)
    configurePluginStartup(() => false, async () => {})
    startup.markers.getItem.mockImplementation(() => null)
    vi.restoreAllMocks()
    vi.unstubAllGlobals()
})

describe('bootstrap recovery exclusions', () => {
    it.each([false, true])('bypasses excluded sync before plugin startup, preserving plugin exclusion and restore acknowledgement (plugins excluded=%s)', async pluginsExcluded => {
        startup.native = true
        startup.exclusions = pluginsExcluded ? ['sync', 'plugins'] : ['sync']
        vi.mocked(shouldReconcileNativeFileJobs).mockReturnValue(true)
        vi.mocked(reconcileNativeFileJobsBeforeBootstrap).mockResolvedValue({
            pendingRestoreAcknowledgements: ['synthetic-restored-job'], pendingOfficialPublications: [], interruptedRestores: [],
            libraryRestoreCommitted: true, pendingSnapshotBodies: [],
        })
        const listeners = new Set<() => void | Promise<void>>()
        vi.mocked(afterPluginsStarted).mockImplementation(listener => { listeners.add(listener); return () => {listeners.delete(listener)} })
        let started = 0
        const load = async () => {
            const before = vi.mocked(invoke).mock.calls.length
            const ready = await pluginStartupGate.ensure()
            expect(vi.mocked(invoke).mock.calls.slice(before).map(([command]) => command)).not.toContain('pds_lww_binding_state')
            if (!ready) return
            started++
            for (const listener of listeners) await listener()
        }
        configurePluginStartup(() => true, load)
        vi.mocked(loadPlugins).mockImplementationOnce(load)
        await loadData()
        expect(started).toBe(pluginsExcluded ? 0 : 1)
        expect(invoke).toHaveBeenCalledWith('native_file_job_forget', {jobId:'synthetic-restored-job'})
        if (!pluginsExcluded) {
            const beforeRetry = vi.mocked(invoke).mock.calls.length
            await retryPluginStartup()
            expect(started).toBe(2)
            expect(vi.mocked(invoke).mock.calls.slice(beforeRetry).map(([command]) => command)).not.toContain('pds_lww_binding_state')
            expect(installServerSyncProduction).toHaveBeenCalledExactlyOnceWith({resumeBound:false})
        }
    })
    it.each([true, false])('acknowledges recovered restores after the plugin decision (excluded=%s)', async excluded => {
        startup.native = true
        startup.exclusions = excluded ? ['plugins'] : []
        vi.mocked(shouldReconcileNativeFileJobs).mockReturnValue(true)
        const recovered = { pendingRestoreAcknowledgements: ['synthetic-restored-job'], pendingOfficialPublications: [], interruptedRestores: [],
            libraryRestoreCommitted: true, pendingSnapshotBodies: [] }
        vi.mocked(reconcileNativeFileJobsBeforeBootstrap).mockResolvedValue(recovered)
        const listeners = new Set<() => void | Promise<void>>()
        vi.mocked(afterPluginsStarted).mockImplementation(listener => {
            listeners.add(listener)
            return () => { listeners.delete(listener) }
        })
        await loadData()
        if (!excluded) {
            expect(invoke).not.toHaveBeenCalledWith('native_file_job_forget', expect.anything())
            // Closing while receive is pending leaves the job for the next launch.
            listeners.clear()
            await loadData()
            expect(invoke).not.toHaveBeenCalledWith('native_file_job_forget', expect.anything())
            expect(listeners.size).toBe(1)
            for (const started of listeners) await started()
        }
        expect(invoke).toHaveBeenCalledWith('native_file_job_forget', { jobId: 'synthetic-restored-job' })
        expect(listeners.size).toBe(0)
        if (excluded) expect(loadPlugins).not.toHaveBeenCalled()
    })
    it.each([true, false])('skips account and sync startup work while reaching UI (native=%s)', async (native) => {
        startup.native = native
        startup.exclusions = ['account', 'sync']
        startup.markers.getItem.mockImplementation(key => key === 'risuNestLuaSettings' ? JSON.stringify({ memoryLimitMiB: 1536 }) : null)
        await loadData()
        expect(bootFailure.set).toHaveBeenLastCalledWith(expect.objectContaining({
            stage: 'ui-state', message: startup.stop.message,
        }))
        expect(initializeOfficialAccountBootstrap).not.toHaveBeenCalled()
        expect(initializeActiveWorkingSet).toHaveBeenCalledOnce()
        expect(loadRisuAccountData).not.toHaveBeenCalled()
        expect(startup.reconcile).not.toHaveBeenCalled()
        expect(startup.external).not.toHaveBeenCalled()
        expect(startup.stages.mock.calls.flat()).not.toContain('account-bootstrap')
        expect(startup.stages.mock.calls.flat()).not.toContain('service-worker')
        if (native) {
            expect(initializeNativeSyncBindings).toHaveBeenCalledOnce()
            // The sync switches in settings need the transports even while sync stays stopped.
            expect(installServerSyncProduction).toHaveBeenCalledExactlyOnceWith({ resumeBound: false })
            expect(startup.transports).toHaveBeenCalledOnce()
            expect(startup.stages.mock.calls.flat()).toContain('drive-sync')
            expect(startup.readVault).toHaveBeenCalledOnce()
            expect(startup.database.account).toBe(startup.credential)
            expect(invoke).toHaveBeenCalledWith('native_log_set_file_enabled', { enabled: false })
            expect(invoke).toHaveBeenCalledWith('native_lua_memory', { limitMiB: 1536 })
        } else {
            expect(invoke).not.toHaveBeenCalledWith('native_log_set_file_enabled', expect.anything())
            expect(invoke).not.toHaveBeenCalledWith('native_lua_memory', expect.anything())
            expect(initializeNativeSyncBindings).not.toHaveBeenCalled()
            expect(installServerSyncProduction).not.toHaveBeenCalled()
            expect(startup.transports).not.toHaveBeenCalled()
            expect(startup.stages.mock.calls.flat()).not.toContain('drive-sync')
        }
    })

    it.each([true, false])('keeps plugins off for the whole run when they are excluded (native=%s)', async (native) => {
        startup.native = native
        startup.exclusions = ['plugins']
        await loadData()
        expect(bootFailure.set).toHaveBeenLastCalledWith(expect.objectContaining({ stage: 'ui-state' }))
        expect(keepPluginsOffForThisStart).toHaveBeenCalledOnce()
        expect(loadPlugins).not.toHaveBeenCalled()
    })

    it('leaves plugins on when they are not excluded', async () => {
        startup.native = true
        startup.exclusions = []
        await loadData()
        expect(keepPluginsOffForThisStart).not.toHaveBeenCalled()
        expect(loadPlugins).toHaveBeenCalledOnce()
    })

    it('takes files opened during onboarding at every start, without the realm and hub import of a finished setup', async () => {
        startup.native = true
        startup.exclusions = []
        await loadData()
        expect(registerOpenedFileImports).toHaveBeenCalledOnce()
        expect(characterURLImport).not.toHaveBeenCalled()
    })

    it('reaches UI when registering the sync transports fails while sync is left off', async () => {
        startup.native = true
        startup.exclusions = ['sync']
        vi.mocked(installServerSyncProduction).mockRejectedValueOnce(new Error('synthetic transport failure'))
        await loadData()
        expect(bootFailure.set).toHaveBeenLastCalledWith(expect.objectContaining({
            stage: 'ui-state', message: startup.stop.message,
        }))
        expect(startup.external).not.toHaveBeenCalled()
        expect(startup.transports).toHaveBeenCalledOnce()
    })

    it.each([true, false])('runs account and sync startup work when enabled (native=%s)', async (native) => {
        startup.native = native
        startup.exclusions = []
        await loadData()
        expect(bootFailure.set).toHaveBeenLastCalledWith(expect.objectContaining({
            stage: 'ui-state', message: startup.stop.message,
        }))
        expect(initializeOfficialAccountBootstrap).toHaveBeenCalledOnce()
        expect(startup.stages.mock.calls.flat()).toContain('account-bootstrap')
        if (native) {
            expect(initializeNativeSyncBindings).toHaveBeenCalledOnce()
            expect(installServerSyncProduction).toHaveBeenCalledOnce()
            expect(startup.reconcile).toHaveBeenCalledOnce()
            expect(startup.external).toHaveBeenCalledOnce()
            expect(startup.transports).not.toHaveBeenCalled()
            expect(startup.stages.mock.calls.flat()).toContain('drive-sync')
        } else {
            expect(initializeNativeSyncBindings).not.toHaveBeenCalled()
            expect(installServerSyncProduction).not.toHaveBeenCalled()
            expect(loadRisuAccountData).toHaveBeenCalledOnce()
            expect(startup.stages.mock.calls.flat()).toContain('service-worker')
        }
    })

    it('loads the account of a Sionyw login whose library has no account record yet', async () => {
        startup.native = false
        startup.exclusions = []
        delete startup.database.account
        await loadData()
        expect(loadRisuAccountData).not.toHaveBeenCalled()

        vi.mocked(isSionywActive).mockReturnValue(true)
        await loadData()
        vi.mocked(isSionywActive).mockReturnValue(false)
        expect(loadRisuAccountData).toHaveBeenCalledOnce()
    })

    it('attributes a fatal server sync startup failure to the sync stage', async () => {
        startup.native = true
        startup.exclusions = []
        const failure = new Error('synthetic sync startup failure')
        vi.mocked(installServerSyncProduction).mockRejectedValueOnce(failure)
        await loadData()
        expect(bootFailure.set).toHaveBeenLastCalledWith(expect.objectContaining({
            stage: 'drive-sync', message: failure.message,
        }))
        expect(startup.external).not.toHaveBeenCalled()
    })
})

describe('exit sync target', () => {
    type ExitDependencies = Parameters<typeof createSyncExitCoordinator>[0]
    const selection = (kind: 'server' | 'external', connectionId: string) => ({ kind, connectionId, selectionEpoch: '2', paused: false })
    async function exitTarget(current: ReturnType<typeof selection>, clearedDuringSession = false, syncOffAtStart = true) {
        startup.native = true
        startup.exclusions = syncOffAtStart ? ['sync'] : []
        startup.exitDrain.mockImplementation(() => ({ id: `external:${current.connectionId}:2` }))
        startup.serverDrain.mockImplementation((id: string) => ({ id }))
        vi.mocked(getExternalStorageBridge).mockReturnValue({
            captureExitTarget: async () => ({ revision: '5', libraryEpoch: '1', selection: current }),
        } as never)
        await loadData()
        const dependencies = vi.mocked(createSyncExitCoordinator).mock.calls.at(-1)![0] as ExitDependencies
        if (clearedDuringSession) startup.exclusions = []
        await dependencies.acquireEditFence()
        const target = await dependencies.captureTarget()
        return { target, drain: await dependencies.selectedDrain() }
    }
    beforeEach(() => {
        startup.serverPaused = true
        startup.lwwRunning = false
    })

    it('drains an external target the user started during the session without starting automatic backups', async () => {
        startup.lwwRunning = true
        const { target, drain } = await exitTarget(selection('external', 'connection-1'))
        expect(target.selectionId).toBe('external:connection-1:2')
        expect(drain?.id).toBe('external:connection-1:2')
        expect(startup.external).not.toHaveBeenCalled()
        expect(startup.transports).toHaveBeenCalled()
    })

    it('waits for a confirmed character removal before the last save', async () => {
        await loadData()
        const dependencies = vi.mocked(createSyncExitCoordinator).mock.calls.at(-1)![0] as ExitDependencies
        const order: string[] = []
        vi.mocked(getPersistentDataRuntime().flushPendingDataLocally).mockImplementationOnce(async () => { order.push('saved') })
        let commit!: () => void
        const removal = trackCharacterRemoval(['synthetic'], () => new Promise<void>((resolve) => { commit = resolve }))
            .then(() => { order.push('removed') })

        const flushed = dependencies.flushLocal()
        await new Promise((resolve) => setTimeout(resolve))
        expect(order).toEqual([])
        commit()
        await Promise.all([removal, flushed])
        expect(order).toEqual(['removed', 'saved'])
    })

    it('leaves an external target alone when it was never started', async () => {
        const { target, drain } = await exitTarget(selection('external', 'connection-1'))
        expect(target.selectionId).toBe('none:2')
        expect(drain).toBeNull()
        expect(startup.exitDrain).not.toHaveBeenCalled()
    })

    it('drains a server target the user started during the session', async () => {
        startup.serverPaused = false
        const { target, drain } = await exitTarget(selection('server', 'server-1'))
        expect(target.selectionId).toBe('server:server-1:2')
        expect(drain?.id).toBe('server:server-1:2')
    })

    it('leaves a server target alone when it was never started', async () => {
        const { target, drain } = await exitTarget(selection('server', 'server-1'))
        expect(target.selectionId).toBe('none:2')
        expect(drain).toBeNull()
    })

    it('leaves a paused server target alone after a start with sync on', async () => {
        const { target, drain } = await exitTarget(selection('server', 'server-1'), false, false)
        expect(target.selectionId).toBe('none:2')
        expect(drain).toBeNull()
    })

    it.each(['server', 'external'] as const)('leaves a %s target the user paused alone at exit, also while its work still stops', async kind => {
        startup.serverPaused = false
        startup.lwwRunning = true
        const { target, drain } = await exitTarget({ ...selection(kind, 'target-1'), paused: true }, false, false)
        expect(target.selectionId).toBe('none:2')
        expect(drain).toBeNull()
    })

    it('does not start sync at exit when the exclusion was cleared during the session', async () => {
        const { target, drain } = await exitTarget(selection('external', 'connection-1'), true)
        expect(target.selectionId).toBe('none:2')
        expect(drain).toBeNull()
        expect(startup.external).not.toHaveBeenCalled()
    })
})

describe('renderer recovery notice', () => {
    beforeEach(() => {
        startup.native = true
        startup.exclusions = []
        startup.reachUi = true
        startup.reconcile.mockResolvedValue(undefined)
    })

    it('shows a toast after the terms answer and queued dialogs so neither can replace it', async () => {
        let answerTerms!: (accepted: boolean) => void
        vi.mocked(alertTOS).mockReturnValueOnce(new Promise((resolve) => { answerTerms = resolve }))
        startup.takeRendererRecovery.mockResolvedValueOnce(true)
        await loadData()
        expect(bootFailure.set).toHaveBeenLastCalledWith(null)
        expect(startup.takeRendererRecovery).not.toHaveBeenCalled()
        expect(defaultPlugins.startDefaultPluginBootstrap).not.toHaveBeenCalled()
        answerTerms(true)
        await vi.waitFor(() => expect(alertToast).toHaveBeenCalledExactlyOnceWith(language.risuNest.startup.rendererRecovered))
        await vi.waitFor(() => expect(defaultPlugins.startDefaultPluginBootstrap).toHaveBeenCalledOnce())
        expect(alertNormal).not.toHaveBeenCalled()
        expect(vi.mocked(waitAlert).mock.invocationCallOrder.at(-1))
            .toBeLessThan(vi.mocked(alertToast).mock.invocationCallOrder[0])
    })

    it('leaves the answer untaken when the terms are declined', async () => {
        const reload = vi.fn()
        vi.stubGlobal('location', { reload })
        vi.mocked(alertTOS).mockResolvedValueOnce(false)
        await loadData()
        await vi.waitFor(() => expect(reload).toHaveBeenCalledOnce())
        expect(startup.takeRendererRecovery).not.toHaveBeenCalled()
        expect(alertToast).not.toHaveBeenCalled()
        expect(defaultPlugins.startDefaultPluginBootstrap).not.toHaveBeenCalled()
    })

    it('does not arm automatic plugin installation when startup excludes plugins', async () => {
        startup.exclusions = ['plugins']
        let answerTerms!: (accepted: boolean) => void
        vi.mocked(alertTOS).mockReturnValueOnce(new Promise(resolve => { answerTerms = resolve }))
        await loadData()
        startup.exclusions = []
        answerTerms(true)
        await vi.waitFor(() => expect(startup.takeRendererRecovery).toHaveBeenCalled())
        expect(defaultPlugins.startDefaultPluginBootstrap).not.toHaveBeenCalled()
    })
})

describe('a moved account on the web', () => {
    const { sionywMoved, sionywReload, sionywRequired } = language.risuNest.account
    let answer!: (accepted: boolean) => void
    let reload: ReturnType<typeof vi.fn>

    beforeEach(() => {
        startup.native = false
        startup.exclusions = []
        startup.reachUi = true
        reload = vi.fn()
        vi.stubGlobal('location', { reload })
        allowSionywRelogin()
        vi.mocked(alertTOS).mockReturnValueOnce(new Promise(() => {}))
        vi.mocked(alertConfirm).mockReset().mockImplementation(() => new Promise((resolve) => { answer = resolve }))
        vi.mocked(loadRisuAccountData).mockResolvedValue(undefined)
        vi.mocked(getPersistentDataRuntime().flushPendingDataLocally).mockReset()
        vi.mocked(alertRisuServiceTOS).mockResolvedValue(true)
    })

    /** A request the account server refuses during the start. */
    async function refused(): Promise<void> {
        if (await requestSionywRelogin('moved', { automatic: true }) === 'declined') throw new SionywLoginRequiredError()
    }

    /** Account sync cannot be set up during the start, because the server refuses it. */
    function accountSyncWaits(): void {
        vi.mocked(initializeOfficialAccountBootstrap).mockImplementationOnce(async ({ onRemoteError }) => {
            await refused().catch(onRemoteError)
            return { officialEnabled: false } as Awaited<ReturnType<typeof initializeOfficialAccountBootstrap>>
        })
        vi.mocked(loadRisuAccountData).mockImplementationOnce(() => refused().catch(() => {}))
    }

    it('starts without an answer, asks once the app is ready and then loads the account', async () => {
        vi.mocked(loadRisuAccountData).mockImplementationOnce(async () => {
            await refused().catch(() => {})
            expect(alertConfirm).not.toHaveBeenCalled()
        })

        await loadData()

        expect(loadedStore.set).toHaveBeenLastCalledWith(true)
        expect(alertConfirm).toHaveBeenCalledExactlyOnceWith(sionywMoved)
        expect(loadRisuAccountData).toHaveBeenCalledOnce()
        answer(true)
        await vi.waitFor(() => expect(loadRisuAccountData).toHaveBeenCalledTimes(2))
        expect(loginToSionyw).toHaveBeenCalledOnce()
        expect(reload).not.toHaveBeenCalled()
        expect(alertError).not.toHaveBeenCalled()
    })

    it.each([
        ['reloads', true, true], ['stays open', true, false], ['asks for the login', false, false],
    ])('starts while account sync waits for the login, then %s (login accepted: %s, reload accepted: %s)', async (_, accepted, reloads) => {
        accountSyncWaits()
        const order: string[] = []
        vi.mocked(getPersistentDataRuntime().flushPendingDataLocally).mockImplementationOnce(async () => { order.push('saved') })
        reload.mockImplementation(() => { order.push('reloaded') })

        await loadData()

        expect(loadedStore.set).toHaveBeenLastCalledWith(true)
        expect(alertError).not.toHaveBeenCalled()
        expect(alertConfirm).toHaveBeenCalledExactlyOnceWith(sionywMoved)
        answer(accepted)
        if (accepted) {
            await vi.waitFor(() => expect(alertConfirm).toHaveBeenLastCalledWith(sionywReload))
            expect(order).toEqual([])
            answer(reloads)
        }
        if (reloads) await vi.waitFor(() => expect(reload).toHaveBeenCalled())
        else if (!accepted) await vi.waitFor(() => expect(alertError).toHaveBeenCalledExactlyOnceWith(sionywRequired))
        else await new Promise((resolve) => setTimeout(resolve))
        expect(order).toEqual(reloads ? ['saved', 'reloaded'] : [])
    })

    it('shows a save that failed before the reload and does not reload', async () => {
        accountSyncWaits()
        vi.mocked(alertConfirm).mockReset().mockResolvedValue(true)
        vi.mocked(getPersistentDataRuntime().flushPendingDataLocally).mockRejectedValueOnce(new Error('synthetic full disk'))

        await loadData()

        await vi.waitFor(() => expect(alertError).toHaveBeenCalledExactlyOnceWith(new Error('synthetic full disk')))
        expect(reload).not.toHaveBeenCalled()
    })

    it('only logs an account that cannot be reached', async () => {
        vi.mocked(loadRisuAccountData).mockRejectedValueOnce(new Error('synthetic outage'))

        await loadData()

        expect(loadedStore.set).toHaveBeenLastCalledWith(true)
        expect([alertError, alertConfirm, alertNormal].flatMap((dialog) => vi.mocked(dialog).mock.calls)).toEqual([])
    })
})

describe('store compaction at start', () => {
    beforeEach(() => {
        startup.native = true
        startup.exclusions = []
        startup.reachUi = true
        startup.reconcile.mockResolvedValue(undefined)
    })

    it('compacts before the store opens and reports the result after the terms', async () => {
        const result = { kind: 'compacted', reclaimedBytes: 4096 } as const
        vi.mocked(compactRequestedStoreAtStart).mockImplementationOnce(async (show) => {
            show('synthetic compaction progress')
            expect(LoadingStatusState.text).toBe('synthetic compaction progress')
            return result
        })
        vi.mocked(initializePersistentStorage).mockImplementationOnce(async () => {
            expect(LoadingStatusState.text).toBe(language.risuNest.startup.storage)
        })
        let answerTerms!: (accepted: boolean) => void
        vi.mocked(alertTOS).mockReturnValueOnce(new Promise((resolve) => { answerTerms = resolve }))
        await loadData()
        expect(vi.mocked(upgradeStoreAtStart).mock.invocationCallOrder[0])
            .toBeLessThan(vi.mocked(compactRequestedStoreAtStart).mock.invocationCallOrder[0])
        expect(vi.mocked(compactRequestedStoreAtStart).mock.invocationCallOrder[0])
            .toBeLessThan(vi.mocked(initializePersistentStorage).mock.invocationCallOrder[0])
        expect(showStoreCompactionNotice).not.toHaveBeenCalled()
        answerTerms(true)
        await vi.waitFor(() => expect(showStoreCompactionNotice).toHaveBeenCalledExactlyOnceWith(result))
    })

    // A refusal before the first progress report leaves the stage at opening storage.
    it.each([
        ['lacked space', true, { code: 'upgrade-no-space', shortfallBytes: 4096 },
            { kind: 'upgrade-no-space', stage: 'store-upgrade', shortfallBytes: 4096 }],
        ['another window kept out', false, { code: 'upgrade-busy' }, { kind: 'store-open', stage: 'persistent-storage' }],
        ['failed', false, { code: 'upgrade-failed' }, { kind: 'upgrade-failed', stage: 'persistent-storage' }],
    ] as const)('opens nothing after an upgrade that %s and ends the start', async (_case, reported, code, expected) => {
        const { finishBoot } = await import('./storage/recoveryMode.svelte')
        vi.mocked(finishBoot).mockClear()
        vi.mocked(upgradeStoreAtStart).mockImplementationOnce(async (show) => {
            if (reported) show({ phase: 'preflight', done: 0, total: 0 })
            throw Object.assign(new Error('refused'), code)
        })
        await loadData()
        expect(compactRequestedStoreAtStart).not.toHaveBeenCalled()
        expect(initializePersistentStorage).not.toHaveBeenCalled()
        expect(bootFailure.set).toHaveBeenLastCalledWith({ message: 'refused', ...expected })
        expect(finishBoot).toHaveBeenCalledOnce()
        expect(startup.stages.mock.calls.flat().at(-1)).toBe(expected.stage)
        expect(alertError).not.toHaveBeenCalled()
    })

    it('names opening storage again once the format switch is done', async () => {
        vi.mocked(upgradeStoreAtStart).mockImplementationOnce(async (show) => {
            show({ phase: 'converting', done: 1, total: 2 })
            show({ phase: 'committed', done: 0, total: 0 })
            return true
        })
        vi.mocked(initializePersistentStorage).mockRejectedValueOnce(new Error('synthetic open'))
        const { finishBoot } = await import('./storage/recoveryMode.svelte')
        vi.mocked(finishBoot).mockClear()
        await loadData()
        expect(startup.stages.mock.calls.flat()).toEqual(['app-data-directories', 'persistent-storage', 'store-upgrade', 'persistent-storage'])
        expect(bootFailure.set).toHaveBeenLastCalledWith({ kind: 'store-open', message: 'synthetic open', stage: 'persistent-storage' })
        // A store that would not open still counts as a start that stopped.
        expect(finishBoot).not.toHaveBeenCalled()
    })
})

describe('display recovery record', () => {
    beforeEach(() => {
        startup.native = true
        startup.exclusions = []
        startup.reachUi = true
        startup.reconcile.mockResolvedValue(undefined)
    })

    it('marks the chats the last run left in the display record and drops marks of characters gone after trash expiry', async () => {
        const kept = { characterId: 'kept-character', conversationId: 'kept-chat' }
        const gone = { characterId: 'gone-character', conversationId: 'gone-chat' }
        startup.markers.getItem.mockImplementation((key) => key === 'risuNestDisplayRecovery'
            ? JSON.stringify({ working: [kept, gone], marked: [] })
            : null)
        startup.database.characters = [{ chaId: kept.characterId }]
        vi.mocked(alertTOS).mockReturnValueOnce(new Promise(() => {}))
        try {
            await loadData()
            expect(startup.markers.setItem).toHaveBeenCalledWith('risuNestDisplayRecovery', JSON.stringify({ working: [], marked: [kept, gone] }))
            expect(isDisplayRecoveryMarked(kept)).toBe(true)
            await vi.waitFor(() => expect(isDisplayRecoveryMarked(gone)).toBe(false))
            expect(isDisplayRecoveryMarked(kept)).toBe(true)
        } finally {
            startup.markers.getItem.mockImplementation(() => null)
            await installDisplayRecovery(null)
        }
    })

    it('removes the record of display work still running when the app exits normally', async () => {
        type ExitDependencies = Parameters<typeof createSyncExitCoordinator>[0]
        vi.mocked(alertTOS).mockReturnValueOnce(new Promise(() => {}))
        try {
            await loadData()
            const target = { characterId: 'streaming-character', conversationId: 'streaming-chat' }
            await beginDisplayWork(target).ready
            expect(startup.markers.setItem).toHaveBeenLastCalledWith('risuNestDisplayRecovery', JSON.stringify({ working: [target], marked: [] }))
            const dependencies = vi.mocked(createSyncExitCoordinator).mock.calls.at(-1)![0] as ExitDependencies
            await dependencies.prepareExit!()
            expect(startup.markers.removeItem).toHaveBeenLastCalledWith('risuNestDisplayRecovery')
        } finally {
            await installDisplayRecovery(null)
        }
    })
})


describe('native generation startup recovery', () => {
    it.each([false, true])('installs recovery before working-set initialization independently of opt-in (native=%s)', async native => {
        startup.native = native
        startup.exclusions = ['sync']
        startup.markers.getItem.mockReturnValue(null)
        vi.resetModules()
        const { configurePersistentDataRuntime, initializeActiveWorkingSet } = await import('./storage/persistentDataRuntime.svelte')
        const { initializeOfficialAccountBootstrap } = await import('./storage/sync/officialAccountBootstrap')
        const { invoke } = await import('@tauri-apps/api/core')
        const { loadData } = await import('./bootstrap')
        let initialized = false
        vi.mocked(initializeActiveWorkingSet).mockImplementationOnce(async () => {
            const configured = vi.mocked(configurePersistentDataRuntime).mock.calls
                .find(([configuration]) => 'nativeGeneration' in configuration)![0].nativeGeneration
            if (native) {
                vi.mocked(invoke).mockResolvedValueOnce([])
                await expect(configured!.active()).resolves.toEqual([])
                expect(invoke).toHaveBeenCalledWith('native_generation_active')
            } else expect(configured).toBeNull()
            initialized = true
        })
        vi.mocked(initializeOfficialAccountBootstrap).mockImplementationOnce(async options => {
            await options.initializeWorkingSet(startup.database)
            return { database: startup.database, revision: 1, officialEnabled: false }
        })
        await loadData()
        expect(initialized).toBe(true)
        expect(vi.mocked(invoke).mock.calls.some(([command]) => command === 'native_generation_host_init')).toBe(false)
        if (!native) expect(vi.mocked(invoke).mock.calls.some(([command]) => String(command).startsWith('native_generation_'))).toBe(false)
    })
})

describe('native generation normal exit', () => {
    async function exitHarness() {
        startup.native = true
        startup.exclusions = ['sync', 'account']
        startup.reachUi = false
        const root = captureRoot(makeDatabase())
        let username = 'Stored input'
        let storedUsername = username
        const cancellations: string[] = []
        let expireClose: (() => void) | undefined
        let closeBound: number | undefined
        const guard: NativeGenerationGuard = new NativeGenerationGuard({
            cancel: (value) => { cancellations.push(value.sequence) },
            adopt: async () => {},
            fence: () => save.markCommittedWorkingSetRefreshRequired(save.revision, new Error('Native close timed out')),
            clock: {
                setTimeout: (callback, delay) => { expireClose = callback; closeBound = delay; return callback },
                clearTimeout: () => { expireClose = undefined },
            },
        })
        const save = new SaveCoordinator({
            store: makeStore(vi.fn(async (commit: WorkingSetCommit) => {
                const changes = committedChanges(commit)
                if (typeof changes.rootChanges.username === 'string') storedUsername = changes.rootChanges.username
                return { revision: commit.expectedRevision + 1 }
            })),
            captureRoot: () => ({ ...root, username }), captureSelectedCharacter: () => null,
            replaceDatabase: () => {}, nativeGenerationGuard: guard, isConversationOperationActive: isGenerationReserved,
        })
        save.initialize(1)
        const runtime = getPersistentDataRuntime()
        Object.assign(runtime, {
            closeNativeGenerations: vi.fn((bound: number) => guard.close(bound)),
            flushPendingDataLocally: (reason: string) => save.flushPendingDataLocally(reason),
            capturePersistentMutationToken: save.capturePersistentMutationToken.bind(save),
            acquireDestructiveReplacementFence: async (token: Parameters<typeof save.acquireDestructiveReplacementFence>[0]) => {
                const owner = await save.acquireDestructiveReplacementFence(token)
                return { revision: save.revision, release: () => save.releaseDestructiveReplacementFence(owner) }
            },
        })
        vi.mocked(getPersistentDataRuntime).mockReturnValueOnce(runtime)
        vi.mocked(getExternalStorageBridge).mockReturnValue({
            captureExitTarget: async () => ({ revision: String(save.revision), libraryEpoch: '1',
                selection: { kind: 'none', selectionEpoch: '1', connectionId: null, paused: false } }),
        } as never)
        await loadData()
        setGenerationBackground(undefined)
        const dependencies = vi.mocked(createSyncExitCoordinator).mock.calls.at(-1)![0]
        const real = await vi.importActual<typeof import('./storage/syncExitCoordinator')>('./storage/syncExitCoordinator')
        const exit = real.createSyncExitCoordinator(dependencies)
        const ticket = { epoch: '1', sequence: '1' }
        return {
            exit, save, guard, cancellations, runtime,
            get storedUsername() { return storedUsername },
            get closeBound() { return closeBound },
            holdEdit() {
                guard.install(ticket, { characterId: 'synthetic-character', conversationId: 'synthetic-chat' }, ['["root","username"]'])
                username = 'Held input'
            },
            settle: () => guard.settle({ ticket, phase: 'cancelled', pendingCommit: false, output: 'none' }),
            expire: () => { expect(expireClose).toBeTypeOf('function'); expireClose!() },
            elapse: (millis: number) => { if (closeBound !== undefined && millis >= closeBound) expireClose?.() },
        }
    }

    it.each(['local flush', 'mutation token'] as const)('settles native generation before the exit %s can park a held write', async (boundary) => {
        const h = await exitHarness()
        if (boundary === 'local flush') h.holdEdit()
        else vi.mocked(checkpointNativePersistentStore).mockImplementationOnce(async () => { h.holdEdit() })
        const exiting = h.exit.requestExit()
        try {
            await vi.waitFor(() => expect(h.cancellations).toEqual(['1']))
            expect(h.storedUsername).toBe('Stored input')
            await h.settle()
            await expect(exiting).resolves.toBe('exit')
            expect(h.storedUsername).toBe('Held input')
            expect(h.guard.snapshot()).toEqual([])
            expect(h.save.pendingWorkingSetRefreshRevision).toBeNull()
        } finally {
            await h.settle()
        }
    })

    it.each(['this page', 'an earlier page'] as const)('exits without a question once a closed send of %s has ended', async (origin) => {
        const h = await exitHarness()
        const reservation = reserveGeneration()!
        if (origin === 'this page') noteNativeSend({ characterId: 'synthetic-character', conversationId: 'synthetic-chat' })
        else allowNativeGenerationNavigation(reservation)
        const phases: string[] = []
        h.exit.subscribe((state) => { phases.push(state.phase) })
        h.holdEdit()
        const exiting = h.exit.requestExit()
        try {
            await vi.waitFor(() => expect(h.cancellations).toEqual(['1']))
            await h.settle()
            // The save closes once, and the fence closes again right before it asks for the library.
            await vi.waitFor(() => expect(h.runtime.closeNativeGenerations).toHaveBeenCalledTimes(2))
            setTimeout(() => reservation.release())
            await vi.waitFor(() => expect(['complete', 'edit-blocked']).toContain(phases.at(-1)))
            expect(phases).not.toContain('edit-blocked')
            await expect(exiting).resolves.toBe('exit')
        } finally {
            reservation.release()
            h.exit.decide('cancel-exit')
        }
    })

    it('asks when a closed send does not end, and exits after the wait is chosen', async () => {
        const h = await exitHarness()
        const reservation = reserveGeneration()!
        noteNativeSend({ characterId: 'synthetic-character', conversationId: 'synthetic-chat' })
        const exiting = h.exit.requestExit()
        try {
            await vi.waitFor(() => expect(h.runtime.closeNativeGenerations).toHaveBeenCalledTimes(2))
            expect(h.exit.snapshot().phase).toBe('saving')
            const late = Date.now() + 60_000
            vi.spyOn(Date, 'now').mockReturnValue(late)
            await vi.waitFor(() => expect(h.exit.snapshot().phase).toBe('edit-blocked'))
            reservation.release()
            expect(h.exit.decide('wait')).toBe(true)
            await expect(exiting).resolves.toBe('exit')
        } finally {
            reservation.release()
            h.exit.decide('cancel-exit')
        }
    })

    it('waits for a cancelled send that stores its end slowly', async () => {
        const h = await exitHarness()
        h.holdEdit()
        const exiting = h.exit.requestExit()
        try {
            await vi.waitFor(() => expect(h.cancellations).toEqual(['1']))
            h.elapse(5_000)
            await h.settle()
            await vi.waitFor(() => expect(['complete', 'edit-blocked']).toContain(h.exit.snapshot().phase))
            expect(h.exit.snapshot().phase).toBe('complete')
            await expect(exiting).resolves.toBe('exit')
            expect(h.storedUsername).toBe('Held input')
        } finally {
            h.exit.decide('cancel-exit')
        }
    })

    it('keeps a timed-out native close fenced through exit retry and cancellation', async () => {
        const h = await exitHarness()
        h.holdEdit()
        let blocked = 0
        h.exit.subscribe((state) => { if (state.phase === 'edit-blocked') blocked++ })
        const exiting = h.exit.requestExit()
        await vi.waitFor(() => expect(h.closeBound).toBeGreaterThan(0))
        expect(h.closeBound).toBeLessThanOrEqual(10_000)
        h.expire()
        await vi.waitFor(() => expect(h.exit.snapshot().phase).toBe('edit-blocked'))
        expect(h.storedUsername).toBe('Stored input')
        expect(h.guard.snapshot()).toMatchObject([{ state: 'fenced', cancelled: true }])
        expect(h.exit.decide('wait')).toBe(true)
        await vi.waitFor(() => expect(blocked).toBe(2))
        expect(h.exit.decide('cancel-exit')).toBe(true)
        await expect(exiting).resolves.toBe('cancelled')
        expect(h.cancellations).toEqual(['1'])
        expect(h.save.pendingWorkingSetRefreshRevision).toBe(1)
        await expect(h.save.flushPendingDataLocally('after-cancel-exit')).rejects.toBeInstanceOf(PersistentMutationFencedError)
        expect(h.storedUsername).toBe('Stored input')
    })
})

describe('native setup failure', () => {
    it('stops bootstrap before diagnostics and exposes the existing failure panel state', async () => {
        startup.native = true
        startup.exclusions = []
        const failure = new Error('synthetic native setup failure')
        startupMocks.checkNativeStartupStatus.mockRejectedValueOnce(failure)

        await loadData()

        expect(invoke).not.toHaveBeenCalled()
        expect(initializePersistentStorage).not.toHaveBeenCalled()
        expect(loadPlugins).not.toHaveBeenCalled()
        expect(initializeNativeSyncBindings).not.toHaveBeenCalled()
        expect(installServerSyncProduction).not.toHaveBeenCalled()
        expect(bootFailure.set).toHaveBeenLastCalledWith({
            kind: 'unknown',
            message: failure.message,
            stage: 'native-setup',
        })
        expect(alertError).not.toHaveBeenCalled()
    })
})

describe('startup language', () => {
    // The suite unstubs every global after each test, the setup's clone that changeLanguage uses included.
    beforeEach(() => vi.stubGlobal('safeStructuredClone', safeStructuredClone))
    afterEach(() => changeLanguage('en'))

    // The entry applies the device language before the app mounts; Korean stands in for it here.
    it.each([
        ['en', languageEnglish.risuNest.startup.data],
        [undefined, languageKorean.risuNest.startup.data],
    ])('keeps the start language until the library language (%s) is read', async (libraryLanguage, dataText) => {
        startup.native = true
        startup.exclusions = []
        const shown: string[] = []
        vi.mocked(initializePersistentStorage).mockImplementationOnce(async () => { shown.push(LoadingStatusState.text) })
        vi.mocked(bootstrapPersistentDatabase).mockImplementationOnce(async ({ onPhase }) => {
            await onPhase?.('storage')
            shown.push(LoadingStatusState.text)
            await onPhase?.('data', libraryLanguage)
            shown.push(LoadingStatusState.text)
            return { database: startup.database, revision: 1 }
        })
        await changeLanguage('ko')

        await loadData()

        const opening = languageKorean.risuNest.startup.storage
        expect(shown).toEqual([opening, opening, dataText])
    })
})
