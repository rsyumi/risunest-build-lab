import { describe, expect, it, vi } from 'vitest'
import { MAX_CONTENT_METADATA_BYTES } from './contentImportLimits'

import {
    prepareNativeContentImport,
    type NativeFileJobDependencies,
    type NativeFileJobStatus,
    type PreparedNativeContent,
} from './nativeFileJobs'
import { runNativePreparedContentRoute } from './nativePreparedContentRoute'

const preparedContent: PreparedNativeContent = {
    casSessionId: 'content-1',
    format: 'json-card',
    metadata: {
        spec: 'chara_card_v3',
        spec_version: '3.0',
        data: { name: 'Native Card' },
    },
    assets: [{
        referenceKey: 'data.assets.0.uri',
        token: 'staged-token-1',
        logicalId: `assets/${'ab'.repeat(32)}.png`,
        objectHash: 'ab'.repeat(32),
        byteSize: 12,
        mime: 'image/png',
        name: 'portrait.png',
        ext: 'png',
    }],
}

const preparedPngContent: PreparedNativeContent = {
    casSessionId: 'content-1', format: 'png-card', metadata: { chara: 'synthetic' },
    portraitLogicalId: `assets/${'ab'.repeat(32)}.png`,
    assets: [{ referenceKey: 'native-png-portrait', token: 'native-png-portrait',
        logicalId: `assets/${'ab'.repeat(32)}.png`, objectHash: 'ab'.repeat(32),
        byteSize: 12, mime: 'image/png', name: `${'ab'.repeat(32)}.png`, ext: 'png' }],
}

const preparedRisumContent = {
    casSessionId: 'content-1',
    format: 'risu-module',
    metadata: {
        id: 'source-id',
        name: 'Native module',
        unknownFutureField: { retained: true },
        assets: [
            ['duplicate', '', '.unsafe/path', { future: true }],
            ['duplicate', '', 'bin'],
        ],
    },
    assets: [
        {
            position: 0,
            logicalId: `assets/${'ab'.repeat(32)}.PNG`,
            objectHash: 'ab'.repeat(32),
            byteSize: 4,
            mime: '',
            name: '',
            ext: '.unsafe/path',
        },
        {
            position: 1,
            logicalId: `assets/${'cd'.repeat(32)}.bin`,
            objectHash: 'cd'.repeat(32),
            byteSize: 0,
            mime: '',
            name: '',
            ext: 'bin',
        },
    ],
    ownerHead: {
        present: true,
        manifestHash: 'ef'.repeat(32),
        entryCount: 2,
    },
} as const

const fixtureContent = new WeakMap<NativeFileJobStatus, PreparedNativeContent | undefined>()

function contentStatus(
    state: NativeFileJobStatus['state'],
    phase: NativeFileJobStatus['phase'],
    content?: PreparedNativeContent,
): NativeFileJobStatus {
    const status: NativeFileJobStatus = {
        jobId: 'content-1',
        kind: 'prepare-content-import',
        state,
        phase,
        progress: { completedBytes: 12, totalBytes: 12, completedItems: 1, totalItems: 1 },
    }
    fixtureContent.set(status, content)
    return status
}

function nativeDependencies(
    invoke: NativeFileJobDependencies['invoke'],
    wait: NativeFileJobDependencies['wait'] = async () => undefined,
): NativeFileJobDependencies {
    let content: PreparedNativeContent | undefined
    return { isTauri: () => true, wait, invoke: async (command, args) => {
        if (command === 'native_file_job_prepared_content') return content
        const result = await invoke(command, args)
        if (command === 'native_file_job_status') content = fixtureContent.get(result as NativeFileJobStatus)
        return result
    } }
}

describe('native prepared content import', () => {
    it('retrieves content explicitly after metadata-only terminal status', async () => {
        const commands: string[] = []
        const receipt = await prepareNativeContentImport({ type: 'androidSpool', token: 'synthetic-token' }, 'card.json', {}, {
            isTauri: () => true, wait: async () => undefined,
            invoke: async command => {
                commands.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') return contentStatus('succeeded', 'complete')
                if (command === 'native_file_job_prepared_content') return preparedContent
                return true
            },
        })
        expect(commands).toEqual(['native_file_job_start', 'native_file_job_status', 'native_file_job_prepared_content'])
        expect(receipt.content).toEqual(preparedContent)
        await receipt.cancel()
        expect(commands.slice(-2)).toEqual(['asset_cas_job_release', 'native_file_job_forget'])
    })

    it.each([
        { kind: 'invalid-location', lowLevelAccess: false },
        { kind: 'module', lowLevelAccess: true },
    ])('cleans a malformed prepared JSON module without entering compatibility: %j', async ({ kind, lowLevelAccess }) => {
        const invoke = vi.fn(async (command: string) => {
            if (command === 'native_file_job_start') return { jobId: 'content-1' }
            if (command === 'native_file_job_status') return contentStatus('succeeded', 'complete')
            if (command === 'native_file_job_prepared_content') return {
                casSessionId: 'content-1', format: 'module-json', assets: [],
                metadata: { location: { kind } },
                nativeMapping: { outcome: 'mapped', module: { id: 'synthetic-id', lowLevelAccess } },
            }
            return true
        })
        await expect(prepareNativeContentImport(
            { type: 'androidSpool', token: 'synthetic-token' }, 'module.json', {},
            { isTauri: () => true, wait: async () => undefined, invoke }, 'moduleJson',
        )).rejects.toMatchObject({ code: 'invalid-prepared-content' })
        expect(invoke.mock.calls.slice(-2).map(([command]) => command)).toEqual(['asset_cas_job_release', 'native_file_job_forget'])
    })

    it.each([
        ['lorebookJson', 'lorebook-json', 'entries', { metadata: { source: 'synthetic JSON' } }],
        ['lorebookJson', 'lorebook-json', 'entries', { nativeMapping: { outcome: 'mapped', entries: {} } }],
        ['lorebookJson', 'lorebook-json', 'entries', { nativeMapping: { outcome: 'mapped', entries: [], source: 'synthetic JSON' } }],
        ['triggerJson', 'trigger-json', 'triggers', { nativeMapping: { outcome: 'mapped', triggers: [{ comment: '', type: '', conditions: [], effect: {} }] } }],
        ['regexJson', 'regex-json', 'scripts', { nativeMapping: { outcome: 'mapped', entries: [] } }],
        ['regexJson', 'regex-json', 'scripts', { nativeMapping: { outcome: 'mapped', scripts: [], source: 'synthetic JSON' } }],
        ['hypaV3PresetJson', 'hypa-v3-preset-json', 'preset', { nativeMapping: { outcome: 'mapped', preset: { name: 'Synthetic', settings: [] } } }],
    ] as const)('rejects and releases a malformed %s receipt: %j', async (destination, format, field, invalid) => {
        const invoke = vi.fn(async (command: string) => {
            if (command === 'native_file_job_start') return { jobId: 'content-1' }
            if (command === 'native_file_job_status') return contentStatus('succeeded', 'complete')
            if (command === 'native_file_job_prepared_content') return {
                casSessionId: 'content-1', format, assets: [], metadata: {},
                nativeMapping: { outcome: 'mapped', [field]: [] },
                ...invalid,
            }
            return true
        })
        await expect(prepareNativeContentImport(
            { type: 'desktopPath', path: '/chosen/editor.json' }, 'editor.json', {},
            { isTauri: () => true, wait: async () => undefined, invoke }, destination,
        )).rejects.toMatchObject({ code: 'invalid-prepared-content' })
        expect(invoke.mock.calls.slice(-2).map(([command]) => command)).toEqual(['asset_cas_job_release', 'native_file_job_forget'])
    })

    it('aborts custody if cancelled while explicit content delivery is pending', async () => {
        const controller = new AbortController()
        const commands: string[] = []
        await expect(prepareNativeContentImport({ type: 'androidSpool', token: 'synthetic-token' }, 'card.json', { signal: controller.signal }, {
            isTauri: () => true, wait: async () => undefined,
            invoke: async command => {
                commands.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') return contentStatus('succeeded', 'complete')
                if (command === 'native_file_job_prepared_content') { controller.abort(); return preparedContent }
                return true
            },
        })).rejects.toMatchObject({ name: 'AbortError' })
        expect(commands.slice(-2)).toEqual(['asset_cas_job_release', 'native_file_job_forget'])
    })
    it('stages inline assets in bounded chunks and blocks writes after finalization', async () => {
        const staged = { referenceKey: 'inline-1', token: 'inline-1', logicalId: `assets/${'cd'.repeat(32)}.png`,
            objectHash: 'cd'.repeat(32), byteSize: 64 * 1024 + 3, mime: '', name: 'inline.png', ext: 'png' }
        const chunks: number[] = []
        const receipt = await prepareNativeContentImport({ type: 'androidSpool', token: 'synthetic-token' }, 'card.png', {},
            nativeDependencies(async (command, args) => {
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') return contentStatus('succeeded', 'complete', structuredClone(preparedPngContent))
                if (command === 'native_file_job_stage_inline_asset') {
                    const size = (args?.data as number[]).length
                    chunks.push(size)
                    const received = Number(args?.offset) + size
                    return { received, asset: received === staged.byteSize ? staged : null }
                }
                if (command === 'asset_cas_job_finalize_content') return {
                    contentHash: 'ef'.repeat(32), byteSize: 1, physicalKey: `assets/objects/ef/${'ef'.repeat(31)}`, deduplicated: false,
                }
                if (command === 'asset_cas_job_release' || command === 'native_file_job_forget') return null
                throw new Error(`Unexpected command: ${command}`)
            }))
        await expect(receipt.stageInlineAsset!(new Uint8Array(staged.byteSize), '')).resolves.toEqual(staged)
        expect(chunks).toEqual([64 * 1024, 3])
        expect(receipt.content.assets.at(-1)).toEqual(staged)
        await receipt.prepareOwnerManifestAndSeal(Uint8Array.of(0))
        await expect(receipt.stageInlineAsset!(Uint8Array.of(1), '')).rejects.toThrow('not awaiting asset mapping')
        await receipt.confirmActivated()
    })

    it('cancels between inline chunks before releasing native ownership', async () => {
        let finishChunk!: (value: unknown) => void
        const calls: string[] = []
        const receipt = await prepareNativeContentImport({ type: 'desktopPath', path: 'synthetic.png' }, 'card.png', {},
            nativeDependencies(async (command) => {
                calls.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') return contentStatus('succeeded', 'complete', structuredClone(preparedPngContent))
                if (command === 'native_file_job_stage_inline_asset') return new Promise((resolve) => { finishChunk = resolve })
                if (command === 'asset_cas_job_release' || command === 'native_file_job_forget') return null
                throw new Error(`Unexpected command: ${command}`)
            }))
        const staging = receipt.stageInlineAsset!(new Uint8Array(128 * 1024), '')
        const cancellation = receipt.cancel()
        expect(calls).not.toContain('asset_cas_job_release')
        finishChunk({ received: 64 * 1024, asset: null })
        await expect(staging).rejects.toMatchObject({ name: 'AbortError' })
        await cancellation
        expect(calls.filter((name) => name === 'native_file_job_stage_inline_asset')).toHaveLength(1)
        expect(calls.slice(-2)).toEqual(['asset_cas_job_release', 'native_file_job_forget'])
        await expect(receipt.stageInlineAsset!(Uint8Array.of(1), '')).rejects.toThrow('not awaiting asset mapping')
    })

    it('accepts an occurrence-based RISUM receipt and seals it using only the job id', async () => {
        const calls: Array<[string, Record<string, unknown> | undefined]> = []
        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\module.risum' },
            'module.risum',
            {},
            nativeDependencies(async (command, args) => {
                calls.push([command, args])
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus(
                        'succeeded',
                        'complete',
                        preparedRisumContent as unknown as PreparedNativeContent,
                    )
                }
                if (
                    command === 'asset_cas_job_seal_prepared_content'
                    || command === 'asset_cas_job_release'
                    || command === 'native_file_job_forget'
                ) return null
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        expect(receipt.content).toEqual(preparedRisumContent)
        await receipt.sealPreparedContent()
        await receipt.confirmActivated()

        expect(calls.slice(2)).toEqual([
            ['asset_cas_job_seal_prepared_content', { sessionId: 'content-1' }],
            ['asset_cas_job_release', { sessionId: 'content-1', outcome: 'committed' }],
            ['native_file_job_forget', { jobId: 'content-1' }],
        ])
        expect(JSON.stringify(calls)).not.toContain('ownerManifest')
        expect(JSON.stringify(calls)).not.toContain('contentAssets')
        expect(JSON.stringify(calls.slice(2))).not.toContain('path')
    })

    it('releases a sealed prepared session when activation proves it was not committed', async () => {
        const calls: Array<[string, Record<string, unknown> | undefined]> = []
        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\module.risum' },
            'module.risum',
            {},
            nativeDependencies(async (command, args) => {
                calls.push([command, args])
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', preparedRisumContent as unknown as PreparedNativeContent)
                }
                if (
                    command === 'asset_cas_job_seal_prepared_content'
                    || command === 'asset_cas_job_release'
                    || command === 'native_file_job_forget'
                ) return null
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        await receipt.sealPreparedContent()
        await receipt.abortPreparedContent!()

        expect(calls.slice(2)).toEqual([
            ['asset_cas_job_seal_prepared_content', { sessionId: 'content-1' }],
            ['asset_cas_job_release', { sessionId: 'content-1', outcome: 'aborted' }],
            ['native_file_job_forget', { jobId: 'content-1' }],
        ])
    })

    it('returns a validated metadata-only receipt and retains the native job', async () => {
        const calls: Array<[string, Record<string, unknown> | undefined]> = []
        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command, args) => {
                calls.push([command, args])
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', preparedContent)
                }
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        expect(receipt).toMatchObject({
            jobId: 'content-1',
            content: preparedContent,
        })
        expect(calls).toEqual([
            ['native_file_job_start', {
                request: {
                    kind: 'prepare-content-import',
                    source: { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
                    displayName: 'card.json',
                },
            }],
            ['native_file_job_status', { jobId: 'content-1' }],
        ])
        expect(calls.map(([command]) => command)).not.toContain('native_file_job_forget')
        expect(JSON.stringify(calls)).not.toContain('Uint8Array')
    })

    it('finalizes one owner manifest without descriptor echo, commits, then forgets', async () => {
        const calls: Array<[string, Record<string, unknown> | undefined]> = []
        const manifestHash = 'cd'.repeat(32)
        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command, args) => {
                calls.push([command, args])
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', preparedContent)
                }
                if (command === 'asset_cas_job_finalize_content') return {
                    contentHash: manifestHash,
                    byteSize: 3,
                    physicalKey: `assets/objects/cd/${manifestHash.slice(2)}`,
                    deduplicated: false,
                }
                if (
                    command === 'asset_cas_job_release'
                    || command === 'native_file_job_forget'
                ) return null
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        await expect(receipt.prepareOwnerManifestAndSeal(Uint8Array.of(1, 2, 3)))
            .resolves.toMatchObject({ contentHash: manifestHash, byteSize: 3 })
        await receipt.confirmActivated()

        expect(calls.slice(2)).toEqual([
            ['asset_cas_job_finalize_content', {
                sessionId: 'content-1',
                ownerManifest: [1, 2, 3],
            }],
            ['asset_cas_job_release', { sessionId: 'content-1', outcome: 'committed' }],
            ['native_file_job_forget', { jobId: 'content-1' }],
        ])
        expect(JSON.stringify(calls)).not.toContain('contentAssets')
    })

    it('rejects a mismatched CAS session and aborts the actual job session before forgetting', async () => {
        const calls: string[] = []

        await expect(prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command) => {
                calls.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', {
                        ...preparedContent,
                        casSessionId: 'different-session',
                    })
                }
                if (command === 'asset_cas_job_release' || command === 'native_file_job_forget') return null
                throw new Error(`Unexpected command: ${command}`)
            }),
        )).rejects.toThrow(/casSessionId must match/i)

        expect(calls).toEqual([
            'native_file_job_start',
            'native_file_job_status',
            'asset_cas_job_release',
            'native_file_job_forget',
        ])
    })

    it('aborts an unsealed session once and makes later confirmation a no-op', async () => {
        const calls: string[] = []
        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command) => {
                calls.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', preparedContent)
                }
                if (command === 'asset_cas_job_release' || command === 'native_file_job_forget') return null
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        await receipt.cancel()
        await receipt.confirmActivated()
        await receipt.cancel()

        expect(calls).toEqual([
            'native_file_job_start',
            'native_file_job_status',
            'asset_cas_job_release',
            'native_file_job_forget',
        ])
    })

    it('aborts and forgets when the finalizer rejects before upsert begins', async () => {
        const calls: string[] = []
        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command) => {
                calls.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', preparedContent)
                }
                if (command === 'asset_cas_job_finalize_content') throw new Error('response lost')
                if (command === 'asset_cas_job_release') return null
                if (command === 'native_file_job_forget') return null
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        await expect(receipt.prepareOwnerManifestAndSeal(Uint8Array.of(1)))
            .rejects.toThrow('response lost')

        expect(calls).toEqual([
            'native_file_job_start',
            'native_file_job_status',
            'asset_cas_job_finalize_content',
            'asset_cas_job_release',
            'native_file_job_forget',
        ])
    })

    it('serializes cancellation behind an in-flight finalizer and prevents activation', async () => {
        const calls: string[] = []
        const manifestHash = 'cd'.repeat(32)
        let resolveFinalize!: (value: unknown) => void
        const pendingFinalize = new Promise((resolve) => {
            resolveFinalize = resolve
        })
        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command) => {
                calls.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', preparedContent)
                }
                if (command === 'asset_cas_job_finalize_content') return pendingFinalize
                if (command === 'asset_cas_job_release' || command === 'native_file_job_forget') return null
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        const activation = receipt.prepareOwnerManifestAndSeal(Uint8Array.of(1))
        const cancellation = receipt.cancel()
        await Promise.resolve()
        expect(calls).toEqual([
            'native_file_job_start',
            'native_file_job_status',
            'asset_cas_job_finalize_content',
        ])

        resolveFinalize({
            contentHash: manifestHash,
            byteSize: 1,
            physicalKey: `assets/objects/cd/${manifestHash.slice(2)}`,
            deduplicated: false,
        })

        await expect(activation).rejects.toMatchObject({ name: 'AbortError' })
        await expect(cancellation).resolves.toBeUndefined()
        await expect(receipt.confirmActivated()).resolves.toBeUndefined()
        expect(calls).toEqual([
            'native_file_job_start',
            'native_file_job_status',
            'asset_cas_job_finalize_content',
            'asset_cas_job_release',
            'native_file_job_forget',
        ])
    })

    it('rejects a concurrent finalizer call before sending a second IPC', async () => {
        const manifestHash = 'cd'.repeat(32)
        let resolveFinalize!: (value: unknown) => void
        const pendingFinalize = new Promise((resolve) => {
            resolveFinalize = resolve
        })
        const finalizeCalls: string[] = []
        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command) => {
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', preparedContent)
                }
                if (command === 'asset_cas_job_finalize_content') {
                    finalizeCalls.push(command)
                    return pendingFinalize
                }
                if (command === 'native_file_job_forget') return null
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        const first = receipt.prepareOwnerManifestAndSeal(Uint8Array.of(1))
        await expect(receipt.prepareOwnerManifestAndSeal(Uint8Array.of(2)))
            .rejects.toThrow(/only be finalized once/i)
        resolveFinalize({
            contentHash: manifestHash,
            byteSize: 1,
            physicalKey: `assets/objects/cd/${manifestHash.slice(2)}`,
            deduplicated: false,
        })
        await first
        await receipt.cancel()

        expect(finalizeCalls).toEqual(['asset_cas_job_finalize_content'])
    })

    it('attempts native job forget when committed release fails', async () => {
        const calls: string[] = []
        const manifestHash = 'cd'.repeat(32)
        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command) => {
                calls.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', preparedContent)
                }
                if (command === 'asset_cas_job_finalize_content') return {
                    contentHash: manifestHash,
                    byteSize: 1,
                    physicalKey: `assets/objects/cd/${manifestHash.slice(2)}`,
                    deduplicated: false,
                }
                if (command === 'asset_cas_job_release') throw new Error('release response lost')
                if (command === 'native_file_job_forget') return null
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        await receipt.prepareOwnerManifestAndSeal(Uint8Array.of(1))
        await expect(receipt.confirmActivated()).rejects.toThrow('release response lost')

        expect(calls.slice(-2)).toEqual(['asset_cas_job_release', 'native_file_job_forget'])
    })

    it('does not release a missing CAS journal after a terminal native failure', async () => {
        const calls: string[] = []

        await expect(prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command) => {
                calls.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    const status = contentStatus('failed', 'complete')
                    status.error = { code: 'bad-card', message: 'bad card' }
                    return status
                }
                if (command === 'native_file_job_forget') return null
                throw new Error(`Unexpected command: ${command}`)
            }),
        )).rejects.toThrow('bad card')

        expect(calls).toEqual([
            'native_file_job_start',
            'native_file_job_status',
            'native_file_job_forget',
        ])
    })

    it('forgets validated staging even when pre-finalize abort release fails', async () => {
        const calls: string[] = []

        await expect(prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command) => {
                calls.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', {
                        ...preparedContent,
                        casSessionId: 'wrong',
                    })
                }
                if (command === 'asset_cas_job_release') throw new Error('release response lost')
                if (command === 'native_file_job_forget') return null
                throw new Error(`Unexpected command: ${command}`)
            }),
        )).rejects.toThrow(/casSessionId must match/i)

        expect(calls.slice(-2)).toEqual(['asset_cas_job_release', 'native_file_job_forget'])
    })

    it('retains the finalized journal but forgets the native job when database activation is ambiguous', async () => {
        const calls: string[] = []
        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command) => {
                calls.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', preparedContent)
                }
                if (command === 'asset_cas_job_finalize_content') return {
                    contentHash: 'cd'.repeat(32),
                    byteSize: 1,
                    physicalKey: `assets/objects/cd/${'cd'.repeat(32).slice(2)}`,
                    deduplicated: false,
                }
                if (command === 'native_file_job_forget') return null
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        await expect(runNativePreparedContentRoute(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {
                prepare: vi.fn(async () => receipt),
                map: vi.fn(async (value) => value),
                activate: vi.fn(async (_content, lifecycle) => {
                    await lifecycle.prepareOwnerManifestAndSeal(Uint8Array.of(1))
                    throw new Error('upsert response lost')
                }),
            },
        )).rejects.toThrow('upsert response lost')

        expect(calls).toEqual([
            'native_file_job_start',
            'native_file_job_status',
            'asset_cas_job_finalize_content',
            'native_file_job_forget',
        ])
    })

    it('aborts a declined mapping and makes confirmation remain a no-op', async () => {
        const receipt = {
            jobId: 'content-1',
            content: preparedContent,
            warningCodes: [],
            prepareOwnerManifestAndSeal: vi.fn(),
            confirmActivated: vi.fn(async () => undefined),
            cancel: vi.fn(async () => undefined),
        }

        await expect(runNativePreparedContentRoute(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {
                prepare: vi.fn(async () => receipt),
                map: vi.fn(async (value) => value),
                activate: vi.fn(async () => null),
            },
        )).resolves.toBeNull()

        expect(receipt.cancel).toHaveBeenCalledOnce()
        expect(receipt.confirmActivated).not.toHaveBeenCalled()
    })

    it('accepts an empty optional asset display name', async () => {
        const unnamedContent = {
            ...preparedContent,
            assets: [{ ...preparedContent.assets[0], name: '' }],
        }
        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command) => {
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', unnamedContent)
                }
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        expect(receipt.content.assets[0].name).toBe('')
    })

    it('accepts CharX descriptors with a member portrait, module arrays, and duplicate logical IDs', async () => {
        const charxContent = {
            ...preparedContent,
            format: 'appended-charx-jpeg',
            portraitLogicalId: `assets/${'ab'.repeat(32)}.cas-portrait`,
            module: { trigger: [], regex: [], lorebook: [] },
            assets: [
                {
                    ...preparedContent.assets[0],
                    logicalId: `assets/${'ab'.repeat(32)}.cas-portrait`,
                },
                {
                    ...preparedContent.assets[0],
                    referenceKey: 'data.assets.1.uri',
                    token: 'staged-token-2',
                    logicalId: `assets/${'ab'.repeat(32)}.cas-portrait`,
                },
            ],
        }

        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.jpg' },
            'card.jpg',
            {},
            nativeDependencies(async (command) => {
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', charxContent as PreparedNativeContent)
                }
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        expect(receipt.content).toEqual(charxContent)
    })

    it.each([
        ['json-card', { outcome: 'mapped', character: { chaId: 'native-1', name: 'Native Card', chats: [] } }],
        ['charx-card', { outcome: 'declined', reason: 'unsupported', name: 'lowLevelAccess' }],
        ['appended-charx-jpeg', { outcome: 'declined', reason: 'cancelled', name: '' }],
    ] as const)('returns the native mapping of a %s receipt', async (format, nativeMapping) => {
        const mappedContent = { ...preparedContent, format, nativeMapping } as PreparedNativeContent

        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.charx' },
            'card.charx',
            {},
            nativeDependencies(async (command) => {
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', mappedContent)
                }
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        expect(receipt.content).toEqual(mappedContent)
    })

    // The activation reads these fields before it stores the character.
    it.each([
        ['no chaId', { name: 'Native Card', chats: [] }],
        ['an empty chaId', { chaId: '', chats: [] }],
        ['a numeric chaId', { chaId: 1, chats: [] }],
        ['no chats', { chaId: 'native-1' }],
        ['chats that are no array', { chaId: 'native-1', chats: {} }],
        ['additional assets that are no array', { chaId: 'native-1', chats: [], additionalAssets: {} }],
        ['an additional asset that is no tuple', { chaId: 'native-1', chats: [], additionalAssets: ['scene'] }],
    ])('returns a mapped character with %s as a failed native mapping, which the TS mapping replaces', async (_case, character) => {
        const mappedContent = { ...preparedContent, format: 'charx-card', nativeMapping: { outcome: 'mapped', character } }

        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.charx' },
            'card.charx',
            {},
            nativeDependencies(async (command) => {
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', mappedContent as PreparedNativeContent)
                }
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        expect(receipt.content).toEqual({ ...mappedContent, nativeMapping: { outcome: 'declined', reason: 'failed', name: 'character' } })
    })

    it.each([
        ['an empty additional asset list', []],
        ['null additional assets', null],
        ['additional asset tuples', [['scene', `assets/${'ab'.repeat(32)}.png`, 'png']]],
    ])('returns a mapped character with %s as mapped', async (_case, additionalAssets) => {
        const nativeMapping = { outcome: 'mapped', character: { chaId: 'native-1', chats: [], additionalAssets } }
        const mappedContent = { ...preparedContent, format: 'charx-card', nativeMapping } as PreparedNativeContent

        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.charx' },
            'card.charx',
            {},
            nativeDependencies(async (command) => {
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', mappedContent)
                }
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        expect(receipt.content).toEqual(mappedContent)
    })

    const prepareRisumReceipt = (content: unknown) => prepareNativeContentImport(
        { type: 'desktopPath', path: 'C:\\chosen\\module.risum' },
        'module.risum',
        {},
        nativeDependencies(async (command) => {
            if (command === 'native_file_job_start') return { jobId: 'content-1' }
            if (command === 'native_file_job_status') {
                return contentStatus('succeeded', 'complete', content as PreparedNativeContent)
            }
            if (command === 'asset_cas_job_release' || command === 'native_file_job_forget') return null
            throw new Error(`Unexpected command: ${command}`)
        }),
    )

    // The module the activation appends names the receipt's frames in order.
    const mappedRisumAssets = [
        ['duplicate', preparedRisumContent.assets[0].logicalId, '.unsafe/path', { future: true }],
        ['duplicate', preparedRisumContent.assets[1].logicalId, 'bin'],
    ]

    it.each([
        ['a mapped module', { outcome: 'mapped', module: { id: 'native-module-1', name: 'Native module', lowLevelAccess: 0, mcp: 'stdio:x', assets: mappedRisumAssets } }],
        ['a mapped module with an MCP URL', { outcome: 'mapped', module: { id: 'native-module-1', mcp: { url: 'https://synthetic.invalid/mcp' }, assets: mappedRisumAssets } }],
        ['a declined mapping', { outcome: 'declined', reason: 'unsupported', name: 'lowLevelAccess' }],
    ])('returns a RISUM receipt with %s', async (_case, nativeMapping) => {
        const mappedContent = { ...preparedRisumContent, nativeMapping }

        const receipt = await prepareRisumReceipt(mappedContent)

        expect(receipt.content).toEqual(mappedContent)
    })

    // The activation appends a mapped module under its id, without the low-level access confirmation or the stdio check.
    it.each([
        ['no id', { name: 'Native module' }],
        ['an empty id', { id: '' }],
        ['a numeric id', { id: 1 }],
        ['low-level access', { id: 'native-module-1', lowLevelAccess: true }],
        ['truthy low-level access', { id: 'native-module-1', lowLevelAccess: 'yes' }],
        ['a stdio MCP URL', { id: 'native-module-1', mcp: { url: 'stdio:{"command":"node"}' }, assets: mappedRisumAssets }],
        ['asset tuples in another order', { id: 'native-module-1', assets: [...mappedRisumAssets].reverse() }],
        ['a tuple naming another logical ID', { id: 'native-module-1', assets: [mappedRisumAssets[0], ['duplicate', `assets/${'ef'.repeat(32)}.bin`, 'bin']] }],
        ['fewer tuples than frames', { id: 'native-module-1', assets: [mappedRisumAssets[0]] }],
        ['no asset tuples where the metadata has them', { id: 'native-module-1' }],
        ['asset tuples that are no array', { id: 'native-module-1', assets: { 0: mappedRisumAssets[0], 1: mappedRisumAssets[1] } }],
    ])('returns a mapped module with %s as a failed native mapping, which the TS steps replace', async (_case, module) => {
        const mappedContent = { ...preparedRisumContent, nativeMapping: { outcome: 'mapped', module } }

        const receipt = await prepareRisumReceipt(mappedContent)

        expect(receipt.content).toEqual({ ...mappedContent, nativeMapping: { outcome: 'declined', reason: 'failed', name: 'module' } })
    })

    it.each([
        ['a mapped character', { outcome: 'mapped', character: { chaId: 'native-1', chats: [] } }, 'native mapping is invalid'],
        ['a mapped module that is an array', { outcome: 'mapped', module: [] }, 'native mapping is invalid'],
        ['a mapped module with an extra field', { outcome: 'mapped', module: { id: 'native-module-1' }, name: '' }, 'native mapping is invalid'],
        ['a decline with an unknown reason', { outcome: 'declined', reason: 'timeout', name: '' }, 'native mapping is invalid'],
        ['a native mapping that is no object', 'mapped', 'native mapping must be an object'],
    ])('rejects a RISUM receipt with %s', async (_case, nativeMapping, expectedMessage) => {
        await expect(prepareRisumReceipt({ ...preparedRisumContent, nativeMapping })).rejects.toThrow(expectedMessage)
    })

    it.each([
        ['without asset tuples', { id: 'native-module-1' }, 'mapped'],
        ['with asset tuples', { id: 'native-module-1', assets: [] }, 'declined'],
    ])('returns a mapped module %s for metadata without them as %s', async (_case, module, outcome) => {
        const { assets: _, ...metadata } = preparedRisumContent.metadata
        const content = {
            ...preparedRisumContent, metadata, assets: [], ownerHead: { present: false, manifestHash: null, entryCount: 0 },
            nativeMapping: { outcome: 'mapped', module },
        }

        const receipt = await prepareRisumReceipt(content)

        expect(receipt.content.nativeMapping).toEqual(outcome === 'mapped'
            ? content.nativeMapping
            : { outcome: 'declined', reason: 'failed', name: 'module' })
    })

    it('rejects a RISUM receipt with a native module mapping', async () => {
        const nativeModuleMapping = { outcome: 'mapped', module: { id: 'native-module-1', assets: mappedRisumAssets } }
        await expect(prepareRisumReceipt({ ...preparedRisumContent, nativeModuleMapping })).rejects.toThrow('cannot contain card fields')
    })

    // A card imported as a module: the request names the destination, and the receipt carries the converted module
    // beside the character it was converted from.
    const cardAssets = [['scene', preparedContent.assets[0].logicalId, 'png']]
    const mappedCharacter = { outcome: 'mapped', character: { chaId: 'native-1', chats: [], additionalAssets: cardAssets } }
    const prepareCardModuleReceipt = (content: unknown, destination: 'character' | 'module' = 'module') => {
        const requests: unknown[] = []
        const receipt = prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.charx' },
            'card.charx',
            {},
            nativeDependencies(async (command, args) => {
                if (command === 'native_file_job_start') {
                    requests.push(args)
                    return { jobId: 'content-1' }
                }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', content as PreparedNativeContent)
                }
                if (command === 'asset_cas_job_release' || command === 'native_file_job_forget') return null
                throw new Error(`Unexpected command: ${command}`)
            }),
            destination,
        )
        return { receipt, requests }
    }

    it.each([
        ['a mapped module', mappedCharacter, { outcome: 'mapped', module: { id: 'native-module-1', name: 'Native Card', assets: cardAssets } }],
        ['a declined module', mappedCharacter, { outcome: 'declined', reason: 'unsupported', name: 'alternateGreetings' }],
        ['a card and module both declined', { outcome: 'declined', reason: 'limit', name: 'cardBytes' }, { outcome: 'declined', reason: 'limit', name: 'cardBytes' }],
    ])('asks for a card imported as a module and returns %s', async (_case, nativeMapping, nativeModuleMapping) => {
        const mappedContent = { ...preparedContent, format: 'charx-card', nativeMapping, nativeModuleMapping }

        const { receipt, requests } = prepareCardModuleReceipt(mappedContent)

        expect((await receipt).content).toEqual(mappedContent)
        expect(requests).toEqual([{
            request: {
                kind: 'prepare-content-import',
                source: { type: 'desktopPath', path: 'C:\\chosen\\card.charx' },
                displayName: 'card.charx',
                importDestination: 'module',
            },
        }])
    })

    // The activation appends a converted module under its id beside the owner head of the character's assets.
    it.each([
        ['no id', mappedCharacter, { name: 'Native Card', assets: cardAssets }],
        ['an empty id', mappedCharacter, { id: '', assets: cardAssets }],
        ['asset tuples other than the character\'s', mappedCharacter, { id: 'native-module-1', assets: [['scene', `assets/${'ef'.repeat(32)}.png`, 'png']] }],
        ['a longer asset tuple than the character\'s', mappedCharacter, { id: 'native-module-1', assets: [[...cardAssets[0], 'extra']] }],
        ['no asset tuples where the character has them', mappedCharacter, { id: 'native-module-1' }],
        ['asset tuples where the character has none', { outcome: 'mapped', character: { chaId: 'native-1', chats: [], additionalAssets: null } }, { id: 'native-module-1', assets: [] }],
        ['a character the native mapping declined', { outcome: 'declined', reason: 'invalid', name: 'missingAsset' }, { id: 'native-module-1', assets: cardAssets }],
        ['a character the shape guard refused', { outcome: 'mapped', character: { chaId: '', chats: [] } }, { id: 'native-module-1' }],
    ])('returns a converted module with %s as a failed native mapping, which TS replaces', async (_case, nativeMapping, module) => {
        const mappedContent = { ...preparedContent, format: 'charx-card', nativeMapping, nativeModuleMapping: { outcome: 'mapped', module } }

        const { receipt } = prepareCardModuleReceipt(mappedContent)

        expect((await receipt).content.nativeModuleMapping).toEqual({ outcome: 'declined', reason: 'failed', name: 'module' })
    })

    it.each([
        ['a character import', { outcome: 'mapped', module: { id: 'native-module-1', assets: cardAssets } }, 'character', 'cannot contain a native module mapping'],
        ['a mapped character in its place', mappedCharacter, 'module', 'native mapping is invalid'],
        ['an extra field', { outcome: 'mapped', module: { id: 'native-module-1', assets: cardAssets }, name: '' }, 'module', 'native mapping is invalid'],
        ['a mapping that is no object', 'mapped', 'module', 'native mapping must be an object'],
    ] as const)('rejects a card receipt whose native module mapping comes with %s', async (_case, nativeModuleMapping, destination, expectedMessage) => {
        const { receipt } = prepareCardModuleReceipt({ ...preparedContent, format: 'charx-card', nativeMapping: mappedCharacter, nativeModuleMapping }, destination)

        await expect(receipt).rejects.toThrow(expectedMessage)
    })

    it.each([
        ['without a native mapping', {}],
        ['with a native mapping', { nativeMapping: { outcome: 'mapped', character: { chaId: 'native-png-1', name: 'new', chats: [] } } }],
    ])('accepts the bounded PNG metadata wrapper, ordinary portrait, and opaque chunk aliases %s', async (_case, mapping) => {
        const portraitHash = '31'.repeat(32)
        const chunkHash = '32'.repeat(32)
        const pngContent = {
            casSessionId: 'content-1',
            format: 'png-card',
            metadata: {
                chara: Buffer.from('{"name":"old"}').toString('base64'),
                ccv3: Buffer.from('{"name":"new"}').toString('base64'),
            },
            portraitLogicalId: `assets/${portraitHash}.png`,
            assets: [
                {
                    referenceKey: 'native-png-portrait',
                    token: 'native-png-portrait',
                    logicalId: `assets/${portraitHash}.png`,
                    objectHash: portraitHash,
                    byteSize: 25,
                    mime: 'image/png',
                    name: `${portraitHash}.png`,
                    ext: 'png',
                },
                {
                    referenceKey: '007',
                    token: '007',
                    logicalId: `assets/${chunkHash}.png`,
                    objectHash: chunkHash,
                    byteSize: 4,
                    mime: '',
                    name: `${chunkHash}.png`,
                    ext: 'png',
                },
            ],
            ...mapping,
        } as PreparedNativeContent

        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.png' },
            'card.png',
            {},
            nativeDependencies(async (command) => {
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', pngContent)
                }
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        expect(receipt.content).toEqual(pngContent)
        expect(receipt.content.assets[1].mime).toBe('')
        expect(JSON.stringify(receipt.content)).not.toMatch(/staged|payload|path/i)
    })

    const invalidPngContentCases: Array<[
        string,
        Record<string, unknown>,
        string,
    ]> = [
        ['missing portrait', { portraitLogicalId: undefined }, 'portraitLogicalId is required'],
        ['portrait after a chunk', { assets: undefined }, 'portrait must be the first asset'],
        ['nonempty chunk MIME', { chunkMime: 'image/png' }, 'mime must be empty'],
        ['renamed chunk token', { chunkToken: 'different' }, 'token must equal referenceKey'],
        ['oversized selected metadata', { ccv3: 'x'.repeat(MAX_CONTENT_METADATA_BYTES + 1) }, 'metadata exceeds'],
    ]

    it.each(invalidPngContentCases)('rejects PNG content with %s', async (_case, change, expectedMessage) => {
        const portraitHash = '41'.repeat(32)
        const chunkHash = '42'.repeat(32)
        const portrait = {
            referenceKey: 'native-png-portrait',
            token: 'native-png-portrait',
            logicalId: `assets/${portraitHash}.png`,
            objectHash: portraitHash,
            byteSize: 25,
            mime: 'image/png',
            name: `${portraitHash}.png`,
            ext: 'png',
        }
        const chunk = {
            referenceKey: '007',
            token: typeof change.chunkToken === 'string' ? change.chunkToken : '007',
            logicalId: `assets/${chunkHash}.png`,
            objectHash: chunkHash,
            byteSize: 4,
            mime: typeof change.chunkMime === 'string' ? change.chunkMime : '',
            name: `${chunkHash}.png`,
            ext: 'png',
        }
        const invalidContent = {
            casSessionId: 'content-1',
            format: 'png-card',
            metadata: {
                ccv3: typeof change.ccv3 === 'string'
                    ? change.ccv3
                    : Buffer.from('{}').toString('base64'),
            },
            ...(change.portraitLogicalId === undefined && Object.hasOwn(change, 'portraitLogicalId')
                ? {}
                : { portraitLogicalId: `assets/${portraitHash}.png` }),
            assets: change.assets === undefined && Object.hasOwn(change, 'assets')
                ? [chunk, portrait]
                : [portrait, chunk],
        }

        await expect(prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.png' },
            'card.png',
            {},
            nativeDependencies(async (command) => {
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', invalidContent as PreparedNativeContent)
                }
                if (command === 'asset_cas_job_release' || command === 'native_file_job_forget') return null
                throw new Error(`Unexpected command: ${command}`)
            }),
        )).rejects.toThrow(expectedMessage)
    })

    it.each([
        ['non-member portrait', { portraitLogicalId: `assets/${'cd'.repeat(32)}.portrait` }, 'portraitLogicalId must reference a prepared asset'],
        ['non-array module field', { module: { trigger: {} } }, 'module trigger must be an array'],
        ['unsafe logical suffix', { assets: [{ ...preparedContent.assets[0], logicalId: `assets/${'ab'.repeat(32)}../png` }] }, 'logicalId suffix is invalid'],
        ['native mapping that is no object', { nativeMapping: [] }, 'native mapping must be an object'],
        ['mapped native character that is an array', { nativeMapping: { outcome: 'mapped', character: [] } }, 'native mapping is invalid'],
        ['mapped native module', { nativeMapping: { outcome: 'mapped', module: { id: 'native-module-1' } } }, 'native mapping is invalid'],
        ['native mapping with an extra field', { nativeMapping: { outcome: 'mapped', character: {}, name: '' } }, 'native mapping is invalid'],
        ['native mapping with an unknown reason', { nativeMapping: { outcome: 'declined', reason: 'timeout', name: '' } }, 'native mapping is invalid'],
        ['declined native mapping without a name', { nativeMapping: { outcome: 'declined', reason: 'limit' } }, 'native mapping is invalid'],
        ['native mapping with an unknown outcome', { nativeMapping: { outcome: 'skipped', reason: 'limit', name: '' } }, 'native mapping is invalid'],
    ])('rejects invalid CharX %s', async (_case, changes, expectedMessage) => {
        const invalidContent = {
            ...preparedContent,
            format: 'charx-card',
            ...changes,
        }

        await expect(prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.charx' },
            'card.charx',
            {},
            nativeDependencies(async (command) => {
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', invalidContent as PreparedNativeContent)
                }
                if (command === 'native_file_job_forget') return true
                throw new Error(`Unexpected command: ${command}`)
            }),
        )).rejects.toThrow(expectedMessage)
    })

    it('forgets retained staging only after activation is confirmed and the job is terminal', async () => {
        const calls: string[] = []
        const receipt = await prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command) => {
                calls.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', preparedContent)
                }
                if (command === 'asset_cas_job_finalize_content') return {
                    contentHash: 'cd'.repeat(32),
                    byteSize: 1,
                    physicalKey: `assets/objects/cd/${'cd'.repeat(32).slice(2)}`,
                    deduplicated: false,
                }
                if (command === 'asset_cas_job_release') return true
                if (command === 'native_file_job_forget') return true
                throw new Error(`Unexpected command: ${command}`)
            }),
        )

        expect(calls).toEqual(['native_file_job_start', 'native_file_job_status'])
        await receipt.prepareOwnerManifestAndSeal(Uint8Array.of(1))
        await receipt.confirmActivated()
        expect(calls).toEqual([
            'native_file_job_start',
            'native_file_job_status',
            'asset_cas_job_finalize_content',
            'asset_cas_job_release',
            'native_file_job_forget',
        ])
    })

    it('forgets a retained success when status reporting throws before returning the receipt', async () => {
        const calls: string[] = []

        await expect(prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {
                onStatus: () => { throw new Error('status callback failed') },
            },
            nativeDependencies(async (command) => {
                calls.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', preparedContent)
                }
                if (command === 'asset_cas_job_release') return true
                if (command === 'native_file_job_forget') return true
                throw new Error(`Unexpected command: ${command}`)
            }),
        )).rejects.toThrow('status callback failed')

        expect(calls).toEqual([
            'native_file_job_start',
            'native_file_job_status',
            'asset_cas_job_release',
            'native_file_job_forget',
        ])
    })

    it('cancels, drains, and forgets when aborted before content is prepared', async () => {
        const controller = new AbortController()
        const calls: string[] = []
        let statusCount = 0

        const result = prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            { signal: controller.signal },
            nativeDependencies(
                async (command) => {
                    calls.push(command)
                    if (command === 'native_file_job_start') return { jobId: 'content-1' }
                    if (command === 'native_file_job_status') {
                        statusCount++
                        return statusCount === 1
                            ? contentStatus('running', 'reading-source')
                            : contentStatus('cancelled', 'complete')
                    }
                    if (command === 'native_file_job_cancel') return 'requested'
                    if (command === 'asset_cas_job_release') return true
                    if (command === 'native_file_job_forget') return true
                    throw new Error(`Unexpected command: ${command}`)
                },
                async () => controller.abort(),
            ),
        )

        await expect(result).rejects.toMatchObject({ name: 'AbortError' })
        expect(calls).toEqual([
            'native_file_job_start',
            'native_file_job_status',
            'native_file_job_cancel',
            'native_file_job_status',
            'native_file_job_forget',
        ])
    })

    it('aborts the unsealed CAS session when a running cancellation drains to success', async () => {
        const controller = new AbortController()
        const calls: string[] = []
        let statusCount = 0

        const result = prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            { signal: controller.signal },
            nativeDependencies(
                async (command) => {
                    calls.push(command)
                    if (command === 'native_file_job_start') return { jobId: 'content-1' }
                    if (command === 'native_file_job_status') {
                        statusCount++
                        return statusCount === 1
                            ? contentStatus('running', 'reading-source')
                            : contentStatus('succeeded', 'complete', preparedContent)
                    }
                    if (command === 'native_file_job_cancel') return 'too-late'
                    if (command === 'asset_cas_job_release') return null
                    if (command === 'native_file_job_forget') return null
                    throw new Error(`Unexpected command: ${command}`)
                },
                async () => controller.abort(),
            ),
        )

        await expect(result).rejects.toMatchObject({ name: 'AbortError' })
        expect(calls).toEqual([
            'native_file_job_start',
            'native_file_job_status',
            'native_file_job_cancel',
            'native_file_job_status',
            'asset_cas_job_release',
            'native_file_job_forget',
        ])
    })

    it('returns AbortError when cancellation races with terminal success', async () => {
        const controller = new AbortController()
        const calls: string[] = []

        await expect(prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            { signal: controller.signal },
            nativeDependencies(async (command) => {
                calls.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    controller.abort()
                    return contentStatus('succeeded', 'complete', preparedContent)
                }
                if (command === 'asset_cas_job_release') return true
                if (command === 'native_file_job_forget') return true
                throw new Error(`Unexpected command: ${command}`)
            }),
        )).rejects.toMatchObject({ name: 'AbortError' })

        expect(calls).toEqual([
            'native_file_job_start',
            'native_file_job_status',
            'asset_cas_job_release',
            'native_file_job_forget',
        ])
    })

    it('rejects malformed logical asset descriptors and cleans native staging', async () => {
        const calls: string[] = []
        const malformed = {
            ...preparedContent,
            assets: [{ ...preparedContent.assets[0], objectHash: 'not-a-sha256' }],
        }

        await expect(prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command) => {
                calls.push(command)
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus(
                        'succeeded',
                        'complete',
                        malformed as PreparedNativeContent,
                    )
                }
                if (command === 'asset_cas_job_release') return true
                if (command === 'native_file_job_forget') return true
                throw new Error(`Unexpected command: ${command}`)
            }),
        )).rejects.toMatchObject({ code: 'invalid-prepared-content' })
        expect(calls.slice(-2)).toEqual(['asset_cas_job_release', 'native_file_job_forget'])
    })

    it.each([
        [
            'unsafe extension',
            [{ ...preparedContent.assets[0], ext: '../png' }],
            'ext is invalid',
        ],
        [
            'uncorrelated logical ID',
            [{ ...preparedContent.assets[0], logicalId: 'assets/wrong.png' }],
            'logicalId does not match',
        ],
        [
            'empty MIME outside PNG',
            [{ ...preparedContent.assets[0], mime: '' }],
            'mime must be a nonempty string',
        ],
        [
            'duplicate token',
            [
                preparedContent.assets[0],
                {
                    ...preparedContent.assets[0],
                    referenceKey: 'data.assets.1.uri',
                    logicalId: `assets/${'cd'.repeat(32)}.png`,
                    objectHash: 'cd'.repeat(32),
                },
            ],
            'token is duplicated',
        ],
    ])('rejects %s in logical descriptors', async (_case, assets, expectedMessage) => {
        const invalidContent = { ...preparedContent, assets }
        await expect(prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command) => {
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') {
                    return contentStatus('succeeded', 'complete', invalidContent)
                }
                if (command === 'native_file_job_forget') return true
                throw new Error(`Unexpected command: ${command}`)
            }),
        )).rejects.toThrow(expectedMessage)
    })

    it.each([
        ['failed status', 'failed' as const, preparedContent, 'content failed'],
        ['cancelled status', 'cancelled' as const, preparedContent, 'Native file job was cancelled'],
        [
            'malformed descriptor',
            'succeeded' as const,
            { ...preparedContent, assets: [{ ...preparedContent.assets[0], objectHash: 'bad' }] },
            'objectHash is invalid',
        ],
    ])('preserves the original %s error when terminal cleanup fails', async (
        _case,
        state,
        content,
        expectedMessage,
    ) => {
        const terminal = contentStatus(state, 'complete', content as PreparedNativeContent)
        if (state === 'failed') terminal.error = { code: 'content-failed', message: 'content failed' }

        await expect(prepareNativeContentImport(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {},
            nativeDependencies(async (command) => {
                if (command === 'native_file_job_start') return { jobId: 'content-1' }
                if (command === 'native_file_job_status') return terminal
                if (command === 'native_file_job_forget') throw new Error('cleanup failed')
                throw new Error(`Unexpected command: ${command}`)
            }),
        )).rejects.toThrow(expectedMessage)
    })

    it('maps and atomically activates through an injected route before acknowledging staging', async () => {
        const events: string[] = []
        const receipt = {
            jobId: 'content-1',
            content: preparedContent,
            warningCodes: [],
            prepareOwnerManifestAndSeal: vi.fn(),
            confirmActivated: vi.fn(async () => { events.push('confirmed') }),
            cancel: vi.fn(async () => { events.push('cancelled') }),
        }

        const result = await runNativePreparedContentRoute(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {
                prepare: vi.fn(async () => receipt),
                map: vi.fn(async (content) => {
                    events.push('mapped')
                    return { character: content.metadata }
                }),
                activate: vi.fn(async () => {
                    events.push('activated')
                    return { characterId: 'character-1' }
                }),
            },
        )

        expect(result).toEqual({ characterId: 'character-1' })
        expect(events).toEqual(['mapped', 'activated', 'confirmed'])
        expect(receipt.cancel).not.toHaveBeenCalled()
    })

    it('keeps committed activation successful when terminal acknowledgement fails', async () => {
        const cleanupWarnings: unknown[] = []
        const receipt = {
            jobId: 'content-1',
            content: preparedContent,
            warningCodes: [],
            prepareOwnerManifestAndSeal: vi.fn(),
            confirmActivated: vi.fn(async () => { throw new Error('forget failed') }),
            cancel: vi.fn(async () => undefined),
        }

        await expect(runNativePreparedContentRoute(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {
                prepare: vi.fn(async () => receipt),
                map: vi.fn(async () => ({ character: preparedContent.metadata })),
                activate: vi.fn(async () => ({ characterId: 'character-1' })),
                onCleanupWarning: (error) => cleanupWarnings.push(error),
            },
        )).resolves.toEqual({ characterId: 'character-1' })

        expect(cleanupWarnings).toEqual([expect.objectContaining({ message: 'forget failed' })])
        expect(receipt.cancel).not.toHaveBeenCalled()
    })

    it('keeps committed activation successful when cleanup warning reporting throws', async () => {
        const receipt = {
            jobId: 'content-1',
            content: preparedContent,
            warningCodes: [],
            prepareOwnerManifestAndSeal: vi.fn(),
            confirmActivated: vi.fn(async () => { throw new Error('forget failed') }),
            cancel: vi.fn(async () => undefined),
        }

        await expect(runNativePreparedContentRoute(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {
                prepare: vi.fn(async () => receipt),
                map: vi.fn(async () => ({ character: preparedContent.metadata })),
                activate: vi.fn(async () => ({ characterId: 'character-1' })),
                onCleanupWarning: () => { throw new Error('warning handler failed') },
            },
        )).resolves.toEqual({ characterId: 'character-1' })

        expect(receipt.cancel).not.toHaveBeenCalled()
    })

    it('cancels retained staging when mapping or activation fails', async () => {
        const receipt = {
            jobId: 'content-1',
            content: preparedContent,
            warningCodes: [],
            prepareOwnerManifestAndSeal: vi.fn(),
            confirmActivated: vi.fn(async () => undefined),
            cancel: vi.fn(async () => undefined),
        }

        await expect(runNativePreparedContentRoute(
            { type: 'desktopPath', path: 'C:\\chosen\\card.json' },
            'card.json',
            {
                prepare: vi.fn(async () => receipt),
                map: vi.fn(async () => ({ character: preparedContent.metadata })),
                activate: vi.fn(async () => { throw new Error('revision conflict') }),
            },
        )).rejects.toThrow('revision conflict')

        expect(receipt.cancel).toHaveBeenCalledOnce()
        expect(receipt.confirmActivated).not.toHaveBeenCalled()
    })
})
