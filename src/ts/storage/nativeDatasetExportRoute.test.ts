import { afterEach, describe, expect, it, vi } from 'vitest'

const nativePlatform = vi.hoisted(() => ({ os: undefined as 'android' | 'windows' | undefined }))
const native = vi.hoisted(() => ({ invoke: vi.fn() }))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), invoke: native.invoke,
} satisfies typeof import('@tauri-apps/api/core')))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() =>
    nativePlatform.os ? { runtime: 'tauri', os: nativePlatform.os } : { runtime: 'web', os: 'windows' }))
vi.mock('./persistentDataRuntime.svelte', () => ({
    getPersistentDataRuntime: vi.fn(),
}))

import { exportNativeDataset } from './nativeDatasetExportRoute'
import { getPersistentDataRuntime } from './persistentDataRuntime.svelte'
import type { NativeFileJobResult } from './nativeFileJobs'
import { get } from 'svelte/store'
import { doingChat, reserveGeneration } from '../process/generationState'
import { isLibraryFileOperationReserved } from './libraryFileOperation'
import { dismissNativeFileOperationOutcome, nativeFileOperationOutcome, runSharedNativeFileOperation } from './nativeFileJobManager'

function dependencies(platform: 'android' | 'ios' | 'web', calls: unknown[]) {
    let revision = 3
    return {
        isDesktop: () => false,
        isAndroid: () => platform === 'android',
        isIOS: () => platform === 'ios',
        runtime: () => ({
            get revision() { return revision },
            flushPendingData: async (reason: string) => {
                calls.push(['flush', reason])
                revision = 4
            },
        }),
        reserveAndroidDestination: async (suggestedName: string) => {
            calls.push(['reserve', suggestedName])
            return { requestId: 'synthetic-request', bind: async () => undefined, release: async () => { calls.push(['release']) } }
        },
        desktopDestination: async () => null,
        runExport: async (input: unknown) => {
            calls.push(['runExport', input])
            return { revision: 4 } as NativeFileJobResult
        },
    }
}

/** Runs the background holds as the Android app does, recording when native begins and ends each one. */
function holdOnAndroid(calls: unknown[]) {
    nativePlatform.os = 'android'
    window.RisuBackgroundTasks = {
        begin: async (_id, kind, deferred, userInitiated) => {
            calls.push(['hold', kind, deferred, userInitiated])
            return 'active'
        },
        progress: async () => undefined,
        end: async () => { calls.push(['end hold']) },
    }
}
afterEach(() => {
    nativePlatform.os = undefined
    delete window.RisuBackgroundTasks
})

describe('native dataset export route', () => {
    it('admits before flush and joins rapid clicks through destination publication', async () => {
        const calls: unknown[] = []
        const deps = dependencies('android', calls)
        let finish!: () => void
        const publication = new Promise<void>(resolve => { finish = resolve })
        let entered!: () => void
        const preparing = new Promise<void>(resolve => { entered = resolve })
        const runExport = vi.fn(async () => {
            expect(isLibraryFileOperationReserved()).toBe(true)
            expect(reserveGeneration()).toBeNull()
            entered()
            await publication
            return { revision: 4 } as NativeFileJobResult
        })
        dismissNativeFileOperationOutcome()
        const first = exportNativeDataset({}, { ...deps, runExport })
        const second = exportNativeDataset({}, { ...deps, runExport })
        await preparing
        expect(runExport).toHaveBeenCalledOnce()
        expect(calls).toEqual([['reserve', 'dataset.json'], ['flush', 'native-dataset-export']])
        expect(get(nativeFileOperationOutcome)).toBeNull()
        await expect(runSharedNativeFileOperation('import', 'other', async () => undefined)).rejects.toMatchObject({ name: 'NativeFileOperationBusyError' })
        finish()
        expect(await first).toEqual(await second)
        expect(get(nativeFileOperationOutcome)).toMatchObject({ state: 'succeeded', format: 'dataset' })
        expect(isLibraryFileOperationReserved()).toBe(false)
    })

    it('rejects active generation before capturing or starting', async () => {
        const calls: unknown[] = []
        doingChat.set(true)
        try {
            await expect(exportNativeDataset({}, dependencies('android', calls))).rejects.toMatchObject({ code: 'generation-active' })
            expect(calls).toEqual([])
        } finally { doingChat.set(false) }
    })

    it('shows native publication failure once and never selects renderer fallback', async () => {
        const calls: unknown[] = []
        const deps = { ...dependencies('android', calls), runExport: async () => { throw new Error('synthetic destination failure') } }
        await expect(exportNativeDataset({}, deps)).resolves.toBeNull()
        expect(get(nativeFileOperationOutcome)).toMatchObject({ state: 'failed', format: 'dataset' })
        expect(isLibraryFileOperationReserved()).toBe(false)
    })
    it('ends without an outcome when the Android save picker is backed out of', async () => {
        const calls: unknown[] = []
        holdOnAndroid(calls)
        const deps = { ...dependencies('android', calls), reserveAndroidDestination: async () => {
            calls.push(['reserve'])
            throw new DOMException('Android SAF export was cancelled', 'AbortError')
        } }
        dismissNativeFileOperationOutcome()
        await expect(exportNativeDataset({}, deps)).resolves.toBeNull()
        expect(calls).toEqual([['reserve']])
        expect(get(nativeFileOperationOutcome)).toBeNull()
        expect(isLibraryFileOperationReserved()).toBe(false)
    })
    it.each(['C:/synthetic/Exports/Renamed.json', null])('asks where to save the desktop dataset (%s)', async chosen => {
        const calls: unknown[] = []
        nativePlatform.os = 'windows'
        vi.mocked(getPersistentDataRuntime).mockReturnValue(dependencies('web', calls).runtime() as never)
        native.invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
            if (command === 'plugin:dialog|save') { calls.push(['dialog', args?.options]); return chosen }
            if (command === 'native_file_job_start') { calls.push(['start', args?.request]); return { jobId: 'desktop-dataset' } }
            if (command === 'native_file_job_status') return {
                jobId: 'desktop-dataset', kind: 'export-dataset', state: 'succeeded', phase: 'complete',
                progress: { completedBytes: 2, completedItems: 1 }, result: { revision: 4 },
            }
            if (command === 'native_file_job_forget') return true
            throw new Error(command)
        })
        vi.stubGlobal('window', Object.assign(new EventTarget(), { __TAURI_INTERNALS__: { invoke: native.invoke } }))
        dismissNativeFileOperationOutcome()
        try {
            const exported = await exportNativeDataset()
            const dialog = ['dialog', { defaultPath: 'dataset.json', filters: [{ name: 'JSON dataset', extensions: ['json'] }] }]
            if (chosen === null) {
                expect(exported).toBeNull()
                expect(calls).toEqual([dialog])
                expect(get(nativeFileOperationOutcome)).toBeNull()
            } else {
                expect(exported).toMatchObject({ revision: 4 })
                expect(calls).toEqual([dialog, ['flush', 'native-dataset-export'], ['start', expect.objectContaining({ destination: chosen })]])
            }
        } finally { vi.unstubAllGlobals() }
    })

    it.each([
        ['android', 'androidSaf'],
        ['ios', 'iosFiles'],
    ] as const)('hands the %s dataset to the platform export picker', async (platform, type) => {
        const calls: unknown[] = []
        const reserved = platform === 'android'
        if (reserved) holdOnAndroid(calls)

        await exportNativeDataset({}, dependencies(platform, calls))

        // Android picks the destination before the flush, holds the background task only once the picker
        // has returned, and releases the destination once the export ends.
        expect(calls).toEqual([
            ...(reserved ? [['reserve', 'dataset.json']] : []),
            ['flush', 'native-dataset-export'],
            ...(reserved ? [['hold', 'export', false, true]] : []),
            ['runExport', {
                destination: { type, suggestedName: 'dataset.json', ...(reserved ? { reservation: expect.anything() } : {}) },
                expectedRevision: 4,
            }],
            ...(reserved ? [['release'], ['end hold']] : []),
        ])
    })

    it('leaves the web build to the renderer export', async () => {
        const calls: unknown[] = []

        await expect(exportNativeDataset({}, dependencies('web', calls))).resolves.toBeUndefined()

        expect(calls).toEqual([])
    })
})
