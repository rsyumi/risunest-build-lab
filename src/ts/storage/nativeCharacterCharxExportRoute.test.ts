import { describe, expect, it, vi } from 'vitest'

vi.mock('@tauri-apps/plugin-dialog', () => ({ save: vi.fn() }))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule({ runtime: 'tauri', os: 'windows' }))
vi.mock('./persistentDataRuntime.svelte', () => ({
    getPersistentDataRuntime: vi.fn(),
}))

import { save } from '@tauri-apps/plugin-dialog'
import { get } from 'svelte/store'

import { exportNativeCharacterCharxFromPicker } from './nativeCharacterCharxExportRoute'
import { registerLibraryFileOperationGate } from './libraryFileOperation'
import { nativeFileOperation } from './nativeFileJobManager'
import { nativeRevisionPin } from '../../../tests/support/nativeRevisionPin'
import { NativeFileJobError, runNativeCharacterCharxExport, type NativeCharacterCharxExportInput, type NativeFileJobOptions } from './nativeFileJobs'

describe('native character CharX export route', () => {
    it.each([
        ['native', undefined], ['declined', undefined], ['gone', undefined], ['native', 'appended-charx-jpeg'],
    ] as const)('exports the selected character as it is stored when CharX projection is %s (%s)', async (outcome, container) => {
        const chooseDestination = vi.fn(async () => 'C:\\chosen\\Current.charx')
        const projectCharacter = (character: unknown) => ({ card: { data: character }, module: { name: 'Module' } })
        const result = {
            revision: 9,
            sourceBytes: 1024,
            sourceFingerprintKind: 'whole-file-sha256' as const, sourceSha256: 'a'.repeat(64),
            characterCount: 1,
            presetCount: 0,
            warningCodes: [],
        }
        const descriptor = { sourceHash: 'b'.repeat(64), path: '/owned/rendition' }
        const releaseRendition = vi.fn(async () => {})
        const stored = { name: 'Moved on' }
        const pins: ReturnType<typeof nativeRevisionPin>[] = []
        const runExport = vi.fn(async (input: NativeCharacterCharxExportInput) => {
            if (outcome === 'native' || input.card) return result
            throw new NativeFileJobError('native-character-export-declined', 'declined')
        })

        const action = exportNativeCharacterCharxFromPicker({
            characterId: 'current-character', suggestedName: 'Current.charx', container, projectCharacter,
        }, {}, {
            isDesktop: () => true,
            isAndroid: () => false,
            chooseDestination,
            runtime: () => ({ revision: 8, flushPendingData: async () => {} }),
            // A running reply committed after the export was chosen.
            acquireCurrentRevision: async () => {
                const pin = nativeRevisionPin(9, {
                    readCharacter: async () => outcome === 'gone' ? null : { revision: 9, value: stored as never },
                })
                pins.push(pin)
                return pin
            },
            preparePortrait: async (character, reader, format) => {
                expect([character, reader, format]).toEqual([stored, pins[0], 'appended-charx-jpeg'])
                return { descriptor, release: releaseRendition }
            },
            runExport,
        })
        if (outcome === 'gone') await expect(action).rejects.toThrow('current-character is missing')
        else await expect(action).resolves.toBe(result)

        const source = {
            characterId: 'current-character',
            destination: { type: 'desktopPath', path: 'C:\\chosen\\Current.charx' },
        }
        expect(chooseDestination.mock.calls).toEqual([['Current.charx', container]])
        expect(runExport.mock.calls.map(([input]) => input)).toEqual(
            container ? [{ ...source, container, lease: 'snapshot-9', portraitRendition: descriptor }]
                : outcome === 'declined' ? [source, { ...source, lease: 'snapshot-9', ...projectCharacter(stored) }]
                    : [source],
        )
        expect(pins.map(pin => pin.release.mock.calls.length)).toEqual(outcome === 'native' && !container ? [] : [1])
        expect(releaseRendition).toHaveBeenCalledTimes(container ? 1 : 0)
    })

    it('leaves Web and a cancelled picker on the compatibility path', async () => {
        const runExport = async () => {
            throw new Error('native export must not run')
        }
        const input = {
            characterId: 'current-character',
            suggestedName: 'Current.charx',
            projectCharacter: () => ({
                card: { spec: 'chara_card_v3' },
                module: {},
            }),
        }

        await expect(exportNativeCharacterCharxFromPicker(input, {}, {
            isDesktop: () => false,
            isAndroid: () => false,
            chooseDestination: async () => 'unused',
            runtime: () => ({ revision: 1, flushPendingData: async () => undefined }),
            acquireCurrentRevision: async () => { throw new Error('must not pin') },
            runExport,
        })).resolves.toBeUndefined()

        await expect(exportNativeCharacterCharxFromPicker(input, {}, {
            isDesktop: () => true,
            isAndroid: () => false,
            chooseDestination: async () => null,
            runtime: () => ({ revision: 1, flushPendingData: async () => undefined }),
            acquireCurrentRevision: async () => { throw new Error('must not pin') },
            runExport,
        })).resolves.toBeNull()
    })

    it('waits for sync and backups to settle before opening the picker', async () => {
        const calls: string[] = []
        let settle!: () => void
        const unregister = registerLibraryFileOperationGate(() => new Promise<void>(resolve => { settle = resolve }))
        try {
            const exporting = exportNativeCharacterCharxFromPicker({
                characterId: 'current-character',
                suggestedName: 'Current.charx',
                projectCharacter: () => ({ card: {}, module: {} }),
            }, {}, {
                isDesktop: () => true,
                isAndroid: () => false,
                chooseDestination: async () => { calls.push('pick'); return 'C:\\chosen\\Current.charx' },
                runtime: () => ({ revision: 1, flushPendingData: async () => undefined }),
                acquireCurrentRevision: async () => { throw new Error('must not pin') },
                runExport: async () => { calls.push('export'); return null as never },
            })
            await vi.waitFor(() => expect(get(nativeFileOperation)?.waitingForSync).toBe(true))
            expect(calls).toEqual([])
            settle()
            await exporting
        } finally { unregister() }
        expect(calls).toEqual(['pick', 'export'])
    })

    it('starts the Android export and its fallback after the save picker returns, each on what is current then', async () => {
        const calls: unknown[] = []
        const leasedCharacter = { name: 'Android character', desc: 'leased' }
        const handoffPath = '/owned/leased.charx'
        const reservation = {
            requestId: 'synthetic-request',
            bind: async (jobId: string) => { calls.push(['bind', jobId]) },
            release: async () => { calls.push(['release']) },
        }
        const dependencies = {
            isDesktop: () => false,
            isAndroid: () => true,
            chooseDestination: async (): Promise<string | null> => {
                throw new Error('desktop picker must not run')
            },
            reserveAndroidDestination: async (name: string, kind: string) => {
                calls.push(['pick', name, kind])
                return reservation
            },
            runtime: () => ({ revision: 12, flushPendingData: async (reason: string) => { calls.push(['flush', reason]) } }),
            // A streaming response committed while the first job ran.
            acquireCurrentRevision: async () => {
                calls.push(['pin'])
                return nativeRevisionPin(13, { readCharacter: async () => ({ revision: 13, value: leasedCharacter as never }) })
            },
            runExport: (input: NativeCharacterCharxExportInput, options?: NativeFileJobOptions) =>
                runNativeCharacterCharxExport(input, options, {
                    isTauri: () => true,
                    wait: async () => {},
                    invoke: async (command, args) => {
                        calls.push([command, args])
                        if (command === 'native_file_job_start') {
                            const request = args?.request as Record<string, unknown>
                            return { jobId: request.card ? 'compatibility-job' : 'native-projection-job' }
                        }
                        if (command === 'native_file_job_status') {
                            const jobId = args?.jobId
                            const status = {
                                kind: 'export-character-charx', jobId, phase: 'complete',
                                progress: { completedBytes: 0, completedItems: 0 },
                            }
                            if (jobId === 'native-projection-job') return {
                                ...status, state: 'failed', error: { code: 'native-character-export-declined', message: 'declined' },
                            }
                            return {
                                ...status, state: 'succeeded', result: {
                                    revision: 13,
                                    sourceBytes: 10,
                                    sourceFingerprintKind: 'whole-file-sha256', sourceSha256: 'a'.repeat(64),
                                    characterCount: 1, presetCount: 0, warningCodes: [], handoffPath,
                                },
                            }
                        }
                        if (command === 'native_file_job_forget' || command === 'native_character_charx_handoff_cleanup') return undefined
                        throw new Error(`Unexpected command: ${command}`)
                    },
                    copyToAndroidSaf: async request => {
                        calls.push(['publish', request.sourcePath, request.suggestedName])
                        return { bytes: 10, warningCodes: [] }
                    },
                }),
        }
        const input = {
            characterId: 'android-character',
            suggestedName: 'Android character.charx',
            projectCharacter: (character: Record<string, unknown>) => ({
                card: { spec: 'chara_card_v3', data: { ...character } },
                module: {},
            }),
        }

        const result = await exportNativeCharacterCharxFromPicker({ ...input, suggestedName: 'Android/character.charx' }, {}, dependencies)
        expect(result?.revision).toBe(13)
        expect(result).not.toHaveProperty('handoffPath')
        const source = { kind: 'export-character-charx', characterId: 'android-character' }
        expect(calls).toEqual([
            ['pick', 'Android_character.charx', 'risuSave'],
            ['flush', 'native-character-charx-export'],
            ['native_file_job_start', { request: source }],
            ['native_file_job_status', { jobId: 'native-projection-job' }],
            ['native_file_job_forget', { jobId: 'native-projection-job' }],
            ['pin'],
            ['native_file_job_start', { request: {
                ...source, lease: 'snapshot-13', card: { spec: 'chara_card_v3', data: leasedCharacter }, module: {},
            } }],
            ['bind', 'compatibility-job'],
            ['native_file_job_status', { jobId: 'compatibility-job' }],
            ['publish', handoffPath, 'Android_character.charx'],
            ['native_character_charx_handoff_cleanup', { path: handoffPath }],
            ['native_file_job_forget', { jobId: 'compatibility-job' }],
            ['release'],
        ])

        // A failure after the picker still releases the picked destination.
        calls.length = 0
        await expect(exportNativeCharacterCharxFromPicker(input, {}, {
            ...dependencies,
            runtime: () => ({ revision: 12, flushPendingData: async () => { throw new Error('flush failed') } }),
        })).rejects.toThrow('flush failed')
        expect(calls).toEqual([['pick', 'Android character.charx', 'risuSave'], ['release']])

        // Backing out of the save picker ends the export without an error, while a cancelled job still rejects.
        const backedOut = {
            ...dependencies,
            reserveAndroidDestination: async (name: string, kind: string) => {
                calls.push(['pick', name, kind])
                throw new DOMException('Android SAF export was cancelled', 'AbortError')
            },
        }
        calls.length = 0
        await expect(exportNativeCharacterCharxFromPicker(input, {}, backedOut)).resolves.toBeNull()
        expect(calls).toEqual([['pick', 'Android character.charx', 'risuSave']])
        await expect(exportNativeCharacterCharxFromPicker(input, { signal: AbortSignal.abort() }, backedOut))
            .rejects.toMatchObject({ name: 'AbortError' })
    })

    it('matches the desktop dialog filter to the requested container', async () => {
        vi.mocked(save).mockResolvedValue(null)
        const base = {
            characterId: 'current-character',
            projectCharacter: () => ({ card: {}, module: {} }),
        }

        await expect(exportNativeCharacterCharxFromPicker({
            ...base,
            suggestedName: 'Current:card.jpeg',
            container: 'appended-charx-jpeg',
        })).resolves.toBeNull()
        expect(save).toHaveBeenLastCalledWith({
            defaultPath: 'Current_card.jpeg',
            filters: [{ name: 'CharX JPEG', extensions: ['jpeg'] }],
        })

        await expect(exportNativeCharacterCharxFromPicker({
            ...base,
            suggestedName: 'Current.charx',
        })).resolves.toBeNull()
        expect(save).toHaveBeenLastCalledWith({
            defaultPath: 'Current.charx',
            filters: [{ name: 'CharX', extensions: ['charx'] }],
        })
    })

    it('adds only the appended-JPEG discriminator while plain CharX remains omitted', async () => {
        const inputs: unknown[] = []
        const base = {
            characterId: 'current-character',
            suggestedName: 'Current.jpeg',
            projectCharacter: () => ({
                card: { spec: 'chara_card_v3' },
                module: {},
            }),
        }
        const dependencies = {
            isDesktop: () => false,
            isAndroid: () => true,
            reserveAndroidDestination: async () => ({ requestId: 'synthetic-request', bind: async () => undefined, release: async () => undefined }),
            chooseDestination: async () => null,
            runtime: () => ({ revision: 7, flushPendingData: async () => undefined }),
            runExport: async (input: unknown) => {
                inputs.push(input)
                return {
                    revision: 7,
                    sourceBytes: 1,
                    sourceFingerprintKind: 'whole-file-sha256' as const, sourceSha256: 'a'.repeat(64),
                    characterCount: 1,
                    presetCount: 0,
                    warningCodes: [],
                }
            },
        }

        await exportNativeCharacterCharxFromPicker(base, {}, dependencies as never)
        await exportNativeCharacterCharxFromPicker({
            ...base,
            container: 'appended-charx-jpeg',
        }, {}, dependencies as never)

        expect(inputs).toEqual([
            expect.not.objectContaining({ container: expect.anything() }),
            expect.objectContaining({ container: 'appended-charx-jpeg' }),
        ])
        for (const input of inputs) {
            expect(input).not.toHaveProperty('card')
            expect(input).not.toHaveProperty('module')
        }
    })
})
