import { afterEach, expect, it, vi } from 'vitest'

const effects = vi.hoisted(() => ({ hub: vi.fn() }))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule({ runtime: 'tauri', os: 'windows' }))
vi.mock('../characterCards', () => ({ applyHubSelection: effects.hub }))
vi.mock('@tauri-apps/api/core', async importOriginal => ({
    ...await importOriginal<typeof import('@tauri-apps/api/core')>(), invoke: vi.fn(async () => undefined),
}))
vi.mock('./sync/bindingRegistry',()=>({prepareBoundLibraryReplacement:async()=>({bound:false,state:{targetAuthority:'0'},fence:async()=>{},assertAuthority:async()=>{},resume:async()=>{},release:()=>{}})}))
vi.mock('./upstreamReplacement',()=>({confirmUpstreamLibraryReplacement:async()=>true,acquireUpstreamImportPause:async(runtime:{acquireDestructiveReplacementFence():Promise<{release():void}>})=>{
    const fence=await runtime.acquireDestructiveReplacementFence()
    let finished=false
    return {token:{},fence,complete(){},async finish(){if(!finished){finished=true;fence.release()}},async abortUnchanged(){}}
}}))
vi.mock('../plugins/apiV3/v3.svelte',()=>({fencePluginExecutionForAuthorityReplacement:async()=>{},invalidatePluginCachesAfterAuthorityReplacement:async()=>{},restartPluginsAfterAuthorityReplacement:async()=>{}}))

import { invoke } from '@tauri-apps/api/core'
import { runNativeArchiveRestore, NativeFileJobActivationCommittedError, type NativeFileJobStatus } from './nativeFileJobs'
import { createStoreStub } from './persistentDataStore.testSupport'
import { initializeDeviceMarkers, installDeviceMarkers, getDeviceMarkers } from './deviceMarkers'
import { reloadDeviceSettings, getDeviceSettings, updateDeviceSettings } from './deviceSettings'
import { commitLuaSettings, getLuaSettings } from './luaSettings'
import { getAppUpdateSettings, reloadAppUpdateSettings, updateAppUpdateSettings,
    subscribeAppUpdateSettings } from '../update/settings'

afterEach(() => { installDeviceMarkers(null); vi.clearAllMocks() })

it.each([false,true])('adopts empty device settings but keeps the Lua settings of this device, with a body failure: %s', async (bodyFailure) => {
    const durable = new Map<string, unknown>()
    const markers = await initializeDeviceMarkers({
        get: async key => durable.get(key) ?? null,
        readMany: async keys => keys.map(key => durable.get(key) ?? null),
        set: async (key, value) => { if (value === null) durable.delete(key); else durable.set(key, value) },
        patch: async () => { throw new Error('Unexpected settings patch') },
    })
    reloadAppUpdateSettings()
    reloadDeviceSettings()
    updateAppUpdateSettings({ autoUpdateCheck: false, skippedVersion: '2.3.4' })
    updateDeviceSettings({ nativeFileLogEnabled: false, performanceProfile: 'low-spec' })
    await commitLuaSettings({ memoryLimitMiB: 2048 })
    expect(getAppUpdateSettings().autoUpdateCheck).toBe(false)
    const updates = vi.fn()
    const unsubscribe = subscribeAppUpdateSettings(updates)
    const events: string[] = []
    let fenced = false
    const assertRestored = () => {
        expect(getDeviceMarkers()).toBe(markers)
        expect(markers.getItem('risuNestUpdateSettings')).toBeNull()
        expect(markers.getItem('risuNestDeviceSettings')).toBeNull()
        expect(getAppUpdateSettings()).toMatchObject({ autoUpdateCheck: true, skippedVersion: '' })
        expect(getDeviceSettings()).toMatchObject({ nativeFileLogEnabled: true, performanceProfile: 'normal' })
        expect(getLuaSettings().memoryLimitMiB).toBe(2048)
    }
    const result = { revision: 4, sourceBytes: 128, sourceFingerprintKind: 'portable-catalog-sha256' as const, sourceSha256: 'a'.repeat(64),
        characterCount: 0, presetCount: 0, warningCodes: [] }
    const base = { jobId: 'settings-restore', kind: 'restore-portable-backup' as const,
        progress: { completedBytes: 128, totalBytes: 128, completedItems: 0 } }
    const statuses: NativeFileJobStatus[] = [
        { ...base, state: 'waitingForInput', phase: 'awaiting-backup-selection',
            restorePreview: { libraryIncluded: true, repairRequired: false, deviceSections: ['hypa','local-plugins','local-settings'] } },
        { ...base, state: 'waitingForInput', phase: 'awaiting-activation' },
        { ...base,state:'running',phase:'activating-database',activationRevision:4,activationAuthority:'1',deviceSessionId:'empty-settings' },
        bodyFailure ? {...base,state:'failed',phase:'activating-database',activationRevision:4,activationAuthority:'1',deviceSessionId:'empty-settings',error:{code:'missing-body',message:'Synthetic missing body'}} : { ...base, state: 'succeeded', phase: 'complete', result, activationRevision:4,activationAuthority:'1', deviceSessionId: 'empty-settings' },
    ]
    const runtime: Parameters<typeof runNativeArchiveRestore>[0] = {
        store: createStoreStub({readRoot:async()=>({revision:7,value:{} as import('./persistentDataStore').PersistentRoot})}),
        setActivatedLibraryRecoveryLifecycle: vi.fn(),
        getStorageAuthorityEpoch: () => 1,
        withPausedPersistentWrites: async () => { throw new Error('Unexpected upstream pause') },
        beginActivatedLibraryGuard: () => { throw new Error('Unexpected upstream guard') },
        refreshActivatedLibraryUnderPause: async () => { throw new Error('Unexpected upstream refresh') },
        capturePersistentMutationToken: async () => ({ revision: 3, mutationGeneration: 1 }),
        acquireDestructiveReplacementFence: async () => {
            fenced = true
            return { revision: 3,
                refreshCommittedWorkingSet: async revision => {
                    expect(fenced).toBe(true)
                    assertRestored()
                    events.push('projection')
                    return { kind: 'committed', revision, projection: 'applied' }
                },
                release: () => { assertRestored(); fenced = false; events.push('release') },
            }
        },
        markCommittedWorkingSetRefreshRequired: () => { throw new Error('Unexpected committed refresh failure') },
    }
    try {
        const running=runNativeArchiveRestore(runtime, { type: 'desktopPath', path: '/synthetic/empty-settings.risunest' }, {
            choosePortableSections: async () => ({ library: true, deviceSections: ['hypa','local-plugins','local-settings'] }),
        }, {
            isTauri: () => true,
            invoke: async command => {
                if (command === 'native_file_job_start') return { jobId: base.jobId }
                if (command === 'native_file_job_status') return statuses.shift()
                if (command === 'native_portable_select_sections') return undefined
                if (command === 'native_file_job_finalize') {
                    expect(fenced).toBe(true)
                    expect(durable.has('risuNestUpdateSettings')).toBe(true)
                    expect(durable.has('risuNestDeviceSettings')).toBe(true)
                    durable.delete('risuNestUpdateSettings')
                    durable.delete('risuNestDeviceSettings')
                    // The native section is empty, while both renderer caches still hold prior values.
                    expect(markers.getItem('risuNestUpdateSettings')).not.toBeNull()
                    expect(getAppUpdateSettings().skippedVersion).toBe('2.3.4')
                    events.push('activate')
                    return undefined
                }
                if (command === 'native_device_backup_recovery_complete') { events.push('ack'); return undefined }
                if (command === 'pds_open') return { revision: 4 }
                if (command === 'native_portable_confirm_restore_adoption') return undefined
                if (command === 'native_file_job_forget') { events.push('forget'); return true }
                throw new Error(`Unexpected native command: ${command}`)
            },
            wait: async () => {},
        })
        if (bodyFailure) await expect(running).rejects.toBeInstanceOf(NativeFileJobActivationCommittedError)
        else await expect(running).resolves.toEqual(result)
        expect(events).toEqual(bodyFailure ? ['activate','ack','projection','release'] : ['activate', 'ack', 'projection', 'release', 'forget'])
        expect(updates).toHaveBeenLastCalledWith(expect.objectContaining({ autoUpdateCheck: true, skippedVersion: '' }))
        expect(invoke).toHaveBeenCalledWith('native_log_set_file_enabled', { enabled: true })
        expect(invoke).toHaveBeenCalledWith('native_lua_memory', { limitMiB: 2048 })
        expect(effects.hub).toHaveBeenCalledExactlyOnceWith(markers)
    } finally { unsubscribe() }
})
