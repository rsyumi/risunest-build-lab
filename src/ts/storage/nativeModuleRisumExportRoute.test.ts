import { describe, expect, it, vi } from 'vitest'

vi.mock('@tauri-apps/plugin-dialog', () => ({ save: vi.fn() }))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule({ runtime: 'web', os: 'windows' }))
// The picker does not mount the app's global reactive roots.
vi.mock('svelte/internal/client', async original => ({
    ...await original<typeof import('svelte/internal/client')>(),
    effect_root: () => () => {},
}))

import { get } from 'svelte/store'
import { exportNativeModuleCharxFromPicker, exportNativeModuleRisumFromPicker } from './nativeModuleExportRoute'
import { registerLibraryFileOperationGate } from './libraryFileOperation'
import { nativeFileOperation } from './nativeFileJobManager'
import { NativeFileJobError, type NativeModuleCharxExportInput } from './nativeFileJobs'
import type { RisuModule } from '../process/modules'
import { nativeRevisionPin } from '../../../tests/support/nativeRevisionPin'

const acquireCurrentRevision = async () => { throw new Error('must not pin') }

describe.each([
    { name: 'RISUM', exportModule: exportNativeModuleRisumFromPicker, suffix: 'risum', flush: 'native-risum-export' },
    { name: 'CharX', exportModule: exportNativeModuleCharxFromPicker, suffix: 'module.charx', flush: 'native-module-charx-export' },
])('native $name module export route', ({ exportModule, suffix, flush }) => {
    it('flushes metadata-only module changes before exporting the exact identity index', async () => {
        const selected = { id: 'duplicate', name: 'Selected/Module' }
        const modules = [{ id: 'duplicate', name: 'Other' }, selected]
        const calls: unknown[] = []
        let revision = 12
        let flushCount = 0
        const runtime = {
            get revision() { return revision },
            flushPendingData: async (reason: string) => {
                calls.push(['flush', reason])
                flushCount += 1
                if (flushCount === 2) {
                    selected.name = 'Selected after flush'
                    revision = 13
                }
            },
        }
        await exportModule(selected as never, {}, {
            isDesktop: () => true,
            isAndroid: () => false,
            chooseDestination: async name => {
                expect(name).toBe(`Selected_Module.${suffix}`)
                return `C:\\chosen\\Selected.${suffix}`
            },
            runtime: () => runtime,
            modules: () => modules as never,
            acquireCurrentRevision,
            runExport: async (input) => {
                calls.push(['export', input])
                return {
                    revision: 13,
                    sourceBytes: 7,
                    sourceFingerprintKind: 'whole-file-sha256' as const, sourceSha256: 'a'.repeat(64),
                    characterCount: 0,
                    presetCount: 0,
                    warningCodes: [],
                }
            },
        })
        expect(calls).toEqual([
            ['flush', flush],
            ['flush', flush],
            ['export', {
                moduleIndex: 1,
                moduleId: 'duplicate',
                destination: { type: 'desktopPath', path: `C:\\chosen\\Selected.${suffix}` },
            }],
        ])
    })

    it('rejects when the selected module moves while pinning its identity index', async () => {
        const selected = { id: 'selected', name: 'Selected' }
        const other = { id: 'other', name: 'Other' }
        const modules = [other, selected]
        let flushCount = 0
        const runExport = vi.fn()
        await expect(exportModule(selected as never, {}, {
            isDesktop: () => true,
            isAndroid: () => false,
            chooseDestination: async () => `C:\\chosen\\Selected.${suffix}`,
            runtime: () => ({
                revision: 12 + flushCount,
                flushPendingData: async () => {
                    flushCount += 1
                    if (flushCount === 2) modules.splice(0, 2, selected, other)
                },
            }),
            modules: () => modules as never,
            acquireCurrentRevision,
            runExport,
        })).rejects.toThrow('identity changed while pinning')
        expect(runExport).not.toHaveBeenCalled()
    })

    it('waits for sync and backups to settle before opening the picker', async () => {
        const module = { id: 'selected', name: 'Selected' }
        const calls: string[] = []
        let settle!: () => void
        const unregister = registerLibraryFileOperationGate(() => new Promise<void>(resolve => { settle = resolve }))
        try {
            const exporting = exportModule(module as never, {}, {
                isDesktop: () => true,
                isAndroid: () => false,
                chooseDestination: async () => { calls.push('pick'); return `C:\\chosen\\Selected.${suffix}` },
                runtime: () => ({ revision: 1, flushPendingData: async () => undefined }),
                modules: () => [module] as never,
                acquireCurrentRevision,
                runExport: async () => { calls.push('export'); return null as never },
            })
            await vi.waitFor(() => expect(get(nativeFileOperation)?.waitingForSync).toBe(true))
            expect(calls).toEqual([])
            settle()
            await exporting
        } finally { unregister() }
        expect(calls).toEqual(['pick', 'export'])
    })

    it('keeps Web on the legacy path and rejects a detached equal-ID object', async () => {
        const module = { id: 'duplicate', name: 'Selected' }
        const base = {
            isAndroid: () => false,
            chooseDestination: async () => 'unused',
            runtime: () => ({ revision: 1, flushPendingData: async () => undefined }),
            modules: () => [module] as never,
            acquireCurrentRevision,
            runExport: async () => { throw new Error('must not export') },
        }
        await expect(exportModule(module as never, {}, {
            ...base,
            isDesktop: () => false,
        })).resolves.toBeUndefined()
        await expect(exportModule({ ...module } as never, {}, {
            ...base,
            isDesktop: () => true,
        })).rejects.toThrow('exact root module')
    })
})

describe('native module CharX picker', () => {
    const module = { id: 'second', name: 'Selected', description: '' }

    it('retries a declined export with the selected module as it is stored and the same destination', async () => {
        const selected: RisuModule = { ...module, description: 'When the export was chosen' }
        // A running reply committed after the first job started. The stored lorebook still has its first form.
        const pin = nativeRevisionPin(20, {
            readRootSelection: async () => ({ revision: 20, fields: { modules: [module, {
                ...selected,
                description: 'Synthetic notes',
                assets: [['same', 'assets/one.png', 'png'], ['same', 'assets/two.png', 'png']],
                lorebook: [{
                    key: 'key', secondkey: '', insertorder: 100, comment: 'Entry', content: 'Ask <user>',
                    mode: 'normal', alwaysActive: false, selective: false,
                }],
            }] } } as never),
        })
        const chooseDestination = vi.fn(async () => 'selected.charx')
        const requests: NativeModuleCharxExportInput[] = []
        const result = {
            revision: 19, sourceBytes: 12, sourceFingerprintKind: 'whole-file-sha256' as const,
            sourceSha256: 'a'.repeat(64), characterCount: 0, presetCount: 0, warningCodes: [],
        }
        await expect(exportNativeModuleCharxFromPicker(selected, {}, {
            isDesktop: () => true,
            isAndroid: () => false,
            chooseDestination,
            modules: () => [module, selected],
            acquireCurrentRevision: async () => pin,
            runtime: () => ({ revision: 19, flushPendingData: async () => {} }),
            authorityEpoch: () => 5,
            runExport: async request => {
                requests.push(request)
                if (!request.card) throw new NativeFileJobError('native-module-export-declined', 'declined')
                return result
            },
        })).resolves.toBe(result)
        expect(chooseDestination).toHaveBeenCalledExactlyOnceWith('Selected.module.charx')
        const request = { moduleIndex: 1, moduleId: 'second', destination: { type: 'desktopPath', path: 'selected.charx' } }
        expect(requests).toEqual([
            request,
            {
                ...request,
                lease: 'snapshot-20',
                card: expect.objectContaining({
                    spec: 'chara_card_v3',
                    data: expect.objectContaining({
                        creator_notes: 'Synthetic notes',
                        assets: [
                            { type: 'x-risu-asset', name: 'same', uri: 'assets/one.png', ext: 'png' },
                            { type: 'x-risu-asset', name: 'same', uri: 'assets/two.png', ext: 'png' },
                            { type: 'icon', name: 'main', uri: 'ccdefault:', ext: 'png' },
                        ],
                        extensions: expect.objectContaining({ moduleNoneImage: true }),
                    }),
                }),
                module: {
                    name: 'Selected Module', description: 'Module for Selected', id: expect.any(String),
                    regex: [], trigger: [], assets: [],
                    lorebook: [expect.objectContaining({ content: 'Ask {{user}}', bookVersion: 2 })],
                },
            },
        ])
        expect(selected).not.toHaveProperty('icon')
        expect(pin.release).toHaveBeenCalledOnce()
    })

    it.each(['identity', 'stored identity', 'scope', 'native failure'] as const)('does not retry with a changed %s', async change => {
        const modules = [{ ...module, name: 'Other' }, module]
        const failure = new NativeFileJobError(
            change === 'native failure' ? 'invalid-input' : 'native-module-export-declined',
            'Native export refused',
        )
        let epoch = 5
        const stored = change === 'stored identity' ? [module, { ...module, id: 'replacement' }] : [...modules]
        const pin = nativeRevisionPin(20, {
            readRootSelection: async () => ({ revision: 20, fields: { modules: stored } } as never),
        })
        const runExport = vi.fn(async () => {
            if (change === 'identity') modules.reverse()
            if (change === 'scope') epoch++
            throw failure
        })
        await expect(exportNativeModuleCharxFromPicker(module, {}, {
            isDesktop: () => true,
            isAndroid: () => false,
            chooseDestination: async () => 'selected.charx',
            modules: () => modules,
            authorityEpoch: () => epoch,
            acquireCurrentRevision: async () => pin,
            runtime: () => ({ revision: 19, flushPendingData: async () => {} }),
            runExport,
        })).rejects.toThrow(change === 'native failure' ? failure.message : /changed/)
        expect(runExport).toHaveBeenCalledTimes(1)
    })

    it('publishes the selected module to iOS Files with the existing suggested name', async () => {
        const chooseDestination = vi.fn()
        const runExport = vi.fn(async () => ({
            revision: 19, sourceBytes: 12, sourceFingerprintKind: 'whole-file-sha256' as const,
            sourceSha256: 'a'.repeat(64), characterCount: 0, presetCount: 0, warningCodes: [],
        }))
        let revision = 18
        await exportNativeModuleCharxFromPicker(module, {}, {
            isDesktop: () => false,
            isAndroid: () => false,
            isIOS: () => true,
            chooseDestination,
            modules: () => [{ id: 'first', name: 'Other', description: '' }, module],
            acquireCurrentRevision,
            runtime: () => ({ get revision() { return revision }, flushPendingData: async () => { revision = 19 } }),
            runExport,
        })
        expect(chooseDestination).not.toHaveBeenCalled()
        expect(runExport).toHaveBeenCalledExactlyOnceWith({
            moduleIndex: 1, moduleId: 'second',
            destination: { type: 'iosFiles', suggestedName: 'Selected.module.charx' },
        }, expect.objectContaining({ signal: expect.any(AbortSignal) }))
    })

    it.each(['desktop', 'android'] as const)('keeps a cancelled %s picker from flushing or starting a job', async platform => {
        const flushPendingData = vi.fn()
        const runExport = vi.fn()
        const reserveAndroidDestination = vi.fn(async () => { throw new DOMException('Picker dismissed', 'AbortError') })
        await expect(exportNativeModuleCharxFromPicker(module, {}, {
            isDesktop: () => platform === 'desktop',
            isAndroid: () => platform === 'android',
            chooseDestination: async () => null,
            reserveAndroidDestination,
            modules: () => [module],
            acquireCurrentRevision,
            runtime: () => ({ revision: 8, flushPendingData }),
            runExport,
        })).resolves.toBeNull()
        if (platform === 'android') expect(reserveAndroidDestination).toHaveBeenCalledExactlyOnceWith(
            'Selected.module.charx', 'risuSave', expect.any(AbortSignal),
        )
        expect(flushPendingData).not.toHaveBeenCalled()
        expect(runExport).not.toHaveBeenCalled()
    })
})
