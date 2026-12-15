import { describe, expect, it, vi } from 'vitest'

vi.mock('@tauri-apps/plugin-dialog', () => ({ save: vi.fn() }))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule({ runtime: 'web', os: 'windows' }))
vi.mock('./persistentDataRuntime.svelte', () => ({
    getPersistentDataRuntime: vi.fn(),
}))

import { get } from 'svelte/store'
import { exportNativeCharacterCardFromPicker } from './nativeCharacterCardExportRoute'
import { isLibraryFileOperationReserved, registerLibraryFileOperationGate } from './libraryFileOperation'
import { nativeFileOperation, nativeFileOperationOutcome } from './nativeFileJobManager'
import { NativeFileJobError, type NativeFileJobResult } from './nativeFileJobs'

describe('native character card export route', () => {
    it('waits for sync and backups to settle before opening the picker', async () => {
        const calls: string[] = []
        let settle!: () => void
        const unregister = registerLibraryFileOperationGate(() => new Promise<void>(resolve => { settle = resolve }))
        try {
            const exporting = exportNativeCharacterCardFromPicker({
                characterId: 'json-character', suggestedName: 'JSON.json', format: 'json-card', projectCharacter: () => ({}),
            }, {}, {
                isDesktop: () => true,
                isAndroid: () => false,
                chooseDestination: async () => { calls.push('pick'); return '/chosen/JSON.json' },
                runtime: () => ({ revision: 5, flushPendingData: async () => { calls.push('flush') } }),
                readCharacter: async () => { calls.push('read'); return {} as never },
                runExport: async () => { calls.push('export'); return { revision: 5 } as NativeFileJobResult },
            })
            await vi.waitFor(() => expect(get(nativeFileOperation)?.waitingForSync).toBe(true))
            expect(isLibraryFileOperationReserved()).toBe(true)
            expect(calls).toEqual([])
            settle()
            await expect(exporting).resolves.toEqual({ revision: 5 })
        } finally { unregister() }
        expect(calls).toEqual(['pick', 'flush', 'export'])
        expect(get(nativeFileOperationOutcome)).toMatchObject({ kind: 'export', state: 'succeeded' })
        expect(isLibraryFileOperationReserved()).toBe(false)
    })

    it.each(['native', 'declined', 'failure', 'cancelled', 'stale'])(
        'keeps the selected JSON destination and pinned revision when native projection is %s', async outcome => {
            const controller = new AbortController()
            const declined = new NativeFileJobError('native-character-export-declined', 'declined')
            const failed = new NativeFileJobError('invalid-input', 'invalid export')
            const before = { name: 'Before picker' }
            const leasedCharacter = { name: 'Leased JSON' }
            let revision = 41
            let currentCharacter = before
            const metadata = { spec: 'chara_card_v3', spec_version: '3.0', data: leasedCharacter }
            const projectCharacter = vi.fn(() => metadata)
            const chooseDestination = vi.fn(async () => {
                revision = 42
                currentCharacter = leasedCharacter
                return 'C:\\chosen\\Leased JSON.json'
            })
            const readCharacter = vi.fn(async () => currentCharacter as never)
            const result = { revision: 42, characterCount: 1 } as NativeFileJobResult
            const runExport = vi.fn()
            if (outcome === 'native') runExport.mockResolvedValueOnce(result)
            if (outcome === 'declined') runExport.mockRejectedValueOnce(declined).mockResolvedValueOnce(result)
            if (outcome === 'failure') runExport.mockRejectedValueOnce(failed)
            if (outcome === 'cancelled') runExport.mockImplementationOnce(async () => {
                controller.abort()
                throw declined
            })
            if (outcome === 'stale') runExport.mockImplementationOnce(async () => {
                revision = 43
                throw declined
            })

            const action = exportNativeCharacterCardFromPicker({
                characterId: 'json-character', suggestedName: 'Leased JSON.json', format: 'json-card', projectCharacter,
            }, { signal: controller.signal }, {
                isDesktop: () => true,
                isAndroid: () => false,
                chooseDestination,
                runtime: () => ({ get revision() { return revision }, flushPendingData: async () => {} }),
                readCharacter,
                runExport,
            })
            if (outcome === 'failure') await expect(action).rejects.toBe(failed)
            else if (outcome === 'cancelled') await expect(action).rejects.toMatchObject({ name: 'AbortError' })
            else if (outcome === 'stale') await expect(action).rejects.toThrow('Character revision changed')
            else await expect(action).resolves.toBe(result)

            const source = {
                characterId: 'json-character',
                destination: { type: 'desktopPath', path: 'C:\\chosen\\Leased JSON.json' },
                expectedRevision: 42,
                format: 'json-card',
            }
            expect(chooseDestination.mock.calls).toEqual([['Leased JSON.json', 'json-card']])
            expect(runExport.mock.calls.map(([input]) => input)).toEqual(
                outcome === 'declined' ? [source, { ...source, metadata }] : [source],
            )
            expect(readCharacter.mock.calls).toEqual(outcome === 'declined' ? [['json-character', 42]] : [])
            expect(projectCharacter.mock.calls).toEqual(outcome === 'declined' ? [[leasedCharacter]] : [])
        },
    )

    it.each([
        ['png-card', 'success'], ['png-card', 'declined'], ['png-card', 'export'],
        ['png-card', 'cancel'], ['png-card', 'decode'], ['png-card-v2', 'success'],
        ['png-card-v2', 'declined'], ['png-card-v2', 'stale'],
    ] as const)('%s cleans the staged rendition on %s without reopening the picker', async (format, outcome) => {
        const owned = new Map([['/owned/rendition', 'png']])
        const controller = new AbortController()
        let destination = 'previous'
        let picks = 0
        let exports = 0
        let revision = 7
        const character = { image: 'assets/old.png' }
        const readCharacter = vi.fn(async () => character as never)
        const metadata = { spec: format === 'png-card-v2' ? 'chara_card_v2' : 'chara_card_v3' }
        const projectCharacter = vi.fn(() => metadata)
        const action = exportNativeCharacterCardFromPicker({
            characterId: 'avif', suggestedName: 'card.png', format, projectCharacter,
        }, { signal: controller.signal }, {
            isDesktop: () => true, isAndroid: () => false,
            chooseDestination: async () => { picks++; return '/chosen/card.png' },
            runtime: () => ({ get revision() { return revision }, flushPendingData: async () => {} }),
            readCharacter,
            preparePortrait: async (_character, pinnedRevision, renditionFormat) => {
                expect(pinnedRevision).toBe(7)
                expect(renditionFormat).toBe('png-card')
                if (outcome === 'decode') { owned.clear(); throw new Error('decode failed') }
                if (outcome === 'cancel') controller.abort()
                return { descriptor: { sourceHash: 'a'.repeat(64), path: '/owned/rendition' }, release: async () => { owned.clear() } }
            },
            runExport: async input => {
                exports++
                expect(input).toMatchObject({
                    characterId: 'avif', expectedRevision: 7, format,
                    destination: { type: 'desktopPath', path: '/chosen/card.png' },
                })
                if (exports === 1) expect(input).not.toHaveProperty('metadata')
                else expect(input.metadata).toBe(metadata)
                expect(input.portraitRendition?.sourceHash).toBe('a'.repeat(64))
                expect(owned.get(input.portraitRendition!.path)).toBe('png')
                if (outcome === 'export') throw new Error('export failed')
                if (outcome === 'stale') {
                    revision = 8
                    throw new NativeFileJobError('native-character-export-declined', 'declined')
                }
                if (outcome === 'declined' && exports === 1) {
                    throw new NativeFileJobError('native-character-export-declined', 'declined')
                }
                destination = 'new card'
                return null
            },
        })
        const published = outcome === 'success' || outcome === 'declined'
        if (published) await action
        else if (outcome === 'stale') await expect(action).rejects.toThrow('Character revision changed')
        else await expect(action).rejects.toBeDefined()
        expect(picks).toBe(1)
        expect(owned.size).toBe(0)
        expect(destination).toBe(published ? 'new card' : 'previous')
        expect(readCharacter.mock.calls).toEqual([['avif', 7]])
        expect(projectCharacter.mock.calls).toEqual(outcome === 'declined' ? [[character]] : [])
    })

    it.each(['json-card', 'png-card-v2'] as const)('%s leaves Web and a cancelled picker on the compatibility path', async format => {
        const input = {
            characterId: 'selected-character',
            suggestedName: format === 'json-card' ? 'JSON.json' : 'Card.png',
            format,
            projectCharacter: () => { throw new Error('must not project') },
        }
        const base = {
            isAndroid: () => false,
            runtime: () => ({ revision: 1, flushPendingData: async () => undefined }),
            readCharacter: async () => { throw new Error('must not read') },
            runExport: async () => { throw new Error('must not export') },
        }
        await expect(exportNativeCharacterCardFromPicker(input, {}, {
            ...base,
            isDesktop: () => false,
            chooseDestination: async () => 'unused',
        })).resolves.toBeUndefined()
        await expect(exportNativeCharacterCardFromPicker(input, {}, {
            ...base,
            isDesktop: () => true,
            chooseDestination: async () => null,
        })).resolves.toBeNull()
    })
})
