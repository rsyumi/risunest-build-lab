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
import { NativeFileJobError, type NativeCharacterCardExportInput, type NativeFileJobResult } from './nativeFileJobs'
import { nativeRevisionPin } from '../../../tests/support/nativeRevisionPin'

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
                acquireCurrentRevision: async () => { throw new Error('must not pin') },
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

    it.each(['native', 'declined', 'gone', 'failure', 'cancelled'])(
        'exports the selected JSON character as it is stored when native projection is %s', async outcome => {
            const controller = new AbortController()
            const declined = new NativeFileJobError('native-character-export-declined', 'declined')
            const failed = new NativeFileJobError('invalid-input', 'invalid export')
            const projectCharacter = vi.fn((character: { name: string }) => ({ spec: 'chara_card_v3', data: { ...character } }))
            const chooseDestination = vi.fn(async () => 'C:\\chosen\\Leased JSON.json')
            const result = { revision: 42, characterCount: 1 } as NativeFileJobResult
            const pins: ReturnType<typeof nativeRevisionPin>[] = []
            const runExport = vi.fn(async (input: NativeCharacterCardExportInput) => {
                if (outcome === 'native' || input.metadata) return result
                if (outcome === 'cancelled') controller.abort()
                throw outcome === 'failure' ? failed : declined
            })

            const action = exportNativeCharacterCardFromPicker({
                characterId: 'json-character', suggestedName: 'Leased/JSON.json', format: 'json-card',
                projectCharacter: projectCharacter as never,
            }, { signal: controller.signal }, {
                isDesktop: () => true,
                isAndroid: () => false,
                chooseDestination,
                runtime: () => ({ revision: 41, flushPendingData: async () => {} }),
                // A running reply committed after the export was chosen.
                acquireCurrentRevision: async () => {
                    const pin = nativeRevisionPin(42, {
                        readCharacter: async () => outcome === 'gone' ? null : { revision: 42, value: { name: 'Moved on' } as never },
                    })
                    pins.push(pin)
                    return pin
                },
                runExport,
            })
            if (outcome === 'failure') await expect(action).rejects.toBe(failed)
            else if (outcome === 'cancelled') await expect(action).rejects.toMatchObject({ name: 'AbortError' })
            else if (outcome === 'gone') await expect(action).rejects.toThrow('json-character is missing')
            else await expect(action).resolves.toBe(result)

            const source = {
                characterId: 'json-character',
                destination: { type: 'desktopPath', path: 'C:\\chosen\\Leased JSON.json' },
                format: 'json-card',
            }
            expect(chooseDestination.mock.calls).toEqual([['Leased_JSON.json', 'json-card']])
            expect(runExport.mock.calls.map(([input]) => input)).toEqual(outcome === 'declined' ? [source, {
                ...source, lease: 'snapshot-42', metadata: { spec: 'chara_card_v3', data: { name: 'Moved on' } },
            }] : [source])
            expect(pins.map(pin => pin.release.mock.calls.length)).toEqual(outcome === 'declined' || outcome === 'gone' ? [1] : [])
        },
    )

    it.each([
        ['png-card', 'success'], ['png-card', 'declined'], ['png-card', 'export'],
        ['png-card', 'cancel'], ['png-card', 'decode'], ['png-card-v2', 'success'],
        ['png-card-v2', 'declined'],
    ] as const)('%s takes the portrait and the card from one pin and cleans the staged rendition on %s', async (format, outcome) => {
        const staged = new Set<string>()
        const controller = new AbortController()
        let destination = 'previous'
        let picks = 0
        let exports = 0
        // A running reply commits before every pin.
        let revision = 7
        const pins: ReturnType<typeof nativeRevisionPin>[] = []
        const projectCharacter = vi.fn((character: { image: string }) => ({ projected: character.image }))
        const action = exportNativeCharacterCardFromPicker({
            characterId: 'avif', suggestedName: 'card.png', format, projectCharacter: projectCharacter as never,
        }, { signal: controller.signal }, {
            isDesktop: () => true, isAndroid: () => false,
            chooseDestination: async () => { picks++; return '/chosen/card.png' },
            runtime: () => ({ revision, flushPendingData: async () => {} }),
            acquireCurrentRevision: async () => {
                const pinned = ++revision
                const pin = nativeRevisionPin(pinned, {
                    readCharacter: async () => ({ revision: pinned, value: { image: `assets/${pinned}.avif` } as never }),
                })
                pins.push(pin)
                return pin
            },
            preparePortrait: async (character, reader, renditionFormat) => {
                expect(reader).toBe(pins.at(-1))
                expect(renditionFormat).toBe('png-card')
                if (outcome === 'decode') throw new Error('decode failed')
                const path = `/owned/${character.image}`
                staged.add(path)
                if (outcome === 'cancel') controller.abort()
                return { descriptor: { sourceHash: 'a'.repeat(64), path }, release: async () => { staged.delete(path) } }
            },
            runExport: async input => {
                const image = `assets/${7 + ++exports}.avif`
                expect(input).toEqual({
                    characterId: 'avif', format, destination: { type: 'desktopPath', path: '/chosen/card.png' },
                    lease: `snapshot-${7 + exports}`,
                    portraitRendition: { sourceHash: 'a'.repeat(64), path: `/owned/${image}` },
                    ...(exports === 1 ? {} : { metadata: { projected: image } }),
                })
                expect([...staged]).toEqual([`/owned/${image}`])
                if (outcome === 'export') throw new Error('export failed')
                if (outcome === 'cancel') throw new DOMException('Cancelled', 'AbortError')
                if (outcome === 'declined' && exports === 1) {
                    throw new NativeFileJobError('native-character-export-declined', 'declined')
                }
                destination = 'new card'
                return null as never
            },
        })
        const published = outcome === 'success' || outcome === 'declined'
        if (published) await action
        else await expect(action).rejects.toBeDefined()
        expect(picks).toBe(1)
        expect(staged.size).toBe(0)
        expect(destination).toBe(published ? 'new card' : 'previous')
        expect(exports).toBe(outcome === 'declined' ? 2 : outcome === 'decode' ? 0 : 1)
        expect(pins.map(pin => pin.release.mock.calls.length)).toEqual(outcome === 'declined' ? [1, 1] : [1])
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
            acquireCurrentRevision: async () => { throw new Error('must not pin') },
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
