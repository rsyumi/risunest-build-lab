import { beforeEach, describe, expect, it, vi } from 'vitest'

const mocks = vi.hoisted(() => ({
    invoke: vi.fn(),
    isTauri: true,
}))

vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() => ({ runtime: mocks.isTauri ? 'tauri' : 'web', os: 'windows' })))

import {
    createNativeGenerationPort,
    nativeGenerationActive,
    nativeGenerationCancel,
    nativeGenerationExecute,
    nativeGenerationFailureMessage,
    nativeGenerationFinishReroll,
    nativeGenerationHostInit,
    nativeGenerationProof,
    nativeGenerationRequestPatch,
    NativeGenerationPatchAmbiguousError,
    nativeGenerationReserveOllama,
    nativeGenerationStatus,
    nativeGenerationStream,
    type NativeGenerationStatus,
    type NativeGenerationStreamUpdate,
    type NativeGenerationReserveRequest,
} from './nativeGeneration'

import { rendererDocument } from './rendererDocument'
import { RevisionConflictError } from './persistentDataStore'
import { NativeGenerationUnknownTicketError } from './nativeGenerationPort'
import { changeLanguage, language } from '../../lang'

const ticket = { epoch: '18446744073709551615', sequence: '9007199254740993' }

function routeStatus(overrides: Partial<NativeGenerationStatus> = {}): NativeGenerationStatus {
    return {
        ticket, characterId: 'c', conversationId: 'v', phase: 'running', messageId: 'm', checkpoint: '9007199254740993',
        committedRevision: 7, pendingCommit: false, streaming: false, preparationReady: true, preparationError: null,
        dispatch: 'issued', output: 'none', cancelDecision: null, failure: null, diagnosticsAvailable: false,
        ...overrides,
    }
}

describe('native generation facade', () => {
    beforeEach(() => {
        mocks.invoke.mockReset()
        mocks.isTauri = true
    })

    describe('request patch acknowledgement', () => {
        const scope = {
            ticket, consumer: '6a7c64a6-e3ac-4d88-b9ee-0456ba19234b', holding: '9007199254740993',
            characterId: 'c', conversationId: 'v', assertCurrent: () => {},
        }
        const conflict = { code: 'revision-conflict', expected: 7, actual: 8 }
        const input = () => ({
            expectedRevision: 7,
            unitMutations: [{ key: '["conversation","c","v","scriptstate"]', type: 'set' as const, value: { $bridge: false } }],
        })

        it('recovers a lost reply with the identical request even if the caller edits its working copy', async () => {
            const commit = input()
            let delivered = ''
            mocks.invoke.mockImplementationOnce(async (_command, args) => {
                delivered = JSON.stringify(args)
                commit.unitMutations[0].value.$bridge = true
                throw new Error('reply lost')
            }).mockImplementationOnce(async (_command, args) => {
                if (JSON.stringify(args) !== delivered) throw conflict
                return 8
            })

            await expect(nativeGenerationRequestPatch(scope, commit)).resolves.toEqual({ revision: 8 })
            expect(JSON.parse(delivered).patch).toMatchObject({ requestId: expect.any(String), ...input() })
        })

        it('allows replanning only on an unambiguous conflict', async () => {
            mocks.invoke.mockRejectedValueOnce(JSON.stringify(conflict))
            await expect(nativeGenerationRequestPatch(scope, input())).rejects.toEqual(new RevisionConflictError(7, 8))

            mocks.invoke.mockRejectedValueOnce({ code: 'commit-busy' }).mockRejectedValueOnce(conflict)
            await expect(nativeGenerationRequestPatch(scope, input())).rejects.toBeInstanceOf(NativeGenerationPatchAmbiguousError)
        })

        it('keeps a lost acknowledgement ambiguous when the callback closes before retry', async () => {
            let current = true
            mocks.invoke.mockImplementationOnce(async () => {
                current = false
                throw new Error('reply lost')
            }).mockResolvedValueOnce(8)
            await expect(nativeGenerationRequestPatch({
                ...scope, assertCurrent: () => { if (!current) throw new Error('closed') },
            }, input())).rejects.toBeInstanceOf(NativeGenerationPatchAmbiguousError)
        })
    })

    it('hands decimal-string epochs, sequences and checkpoints back exactly as the command returned them', async () => {
        const status = {
            ticket, characterId: 'c', conversationId: 'v', phase: 'running', messageId: 'm', checkpoint: '9007199254740993',
            committedRevision: 7, pendingCommit: false, streaming: false, preparationReady: true, preparationError: null,
            dispatch: 'issued', output: 'none', cancelDecision: null, failure: null, diagnosticsAvailable: false,
        } satisfies NativeGenerationStatus
        mocks.invoke.mockResolvedValue(status)

        const result = await nativeGenerationExecute(ticket)

        expect(result.ticket).toEqual(ticket)
        expect(result).toMatchObject({ characterId: 'c', conversationId: 'v' })
        expect(result.checkpoint).toBe('9007199254740993')
        expect(typeof result.ticket.sequence).toBe('string')
        expect(mocks.invoke).toHaveBeenCalledWith('native_generation_execute', { ticket })
    })

    it('sends each operation to its command with decimal tickets unchanged', async () => {
        mocks.invoke.mockResolvedValue(undefined)
        const request = {
            characterId: 'c', conversationId: 'v', expectedRevision: 3,
            libraryIdentity: 'lib', bindingAuthority: '18446744073709551614', effectivePresetId: 'p',
            intent: { kind: 'continue', usedContinueTokens: 73 },
        } satisfies NativeGenerationReserveRequest

        await nativeGenerationHostInit('agent')
        await nativeGenerationReserveOllama(request)
        await nativeGenerationCancel(ticket, 'user')
        await nativeGenerationActive()
        await nativeGenerationProof(ticket)

        expect(mocks.invoke.mock.calls).toEqual([
            ['native_generation_host_init', { userAgent: 'agent' }],
            ['native_generation_reserve_ollama', { request: { ...request, document: rendererDocument() } }],
            ['native_generation_cancel', { ticket, reason: 'user' }],
            ['native_generation_active'],
            ['native_generation_proof', { ticket }],
        ])
    })

    it('caps the status wait at 25 seconds and never sends a negative wait', async () => {
        mocks.invoke.mockResolvedValue(undefined)

        await nativeGenerationStatus(ticket)
        await nativeGenerationStatus(ticket, 60_000)
        await nativeGenerationStatus(ticket, -5)

        expect(mocks.invoke.mock.calls.map(([, args]) => args.waitMs)).toEqual([null, 25_000, 0])
    })

    it('never calls the native commands outside the native app', async () => {
        mocks.isTauri = false

        await expect(nativeGenerationReserveOllama({
            characterId: 'c', conversationId: 'v', expectedRevision: 1,
            libraryIdentity: 'lib', bindingAuthority: '1', effectivePresetId: 'p', intent: { kind: 'ordinary' },
        })).rejects.toThrow('requires Tauri')
        await expect(nativeGenerationFinishReroll({ ticket, action: 'recover' })).rejects.toThrow('requires Tauri')
        await expect(nativeGenerationStatus(ticket, 10)).rejects.toThrow('requires Tauri')
        await expect(nativeGenerationStream(ticket, undefined, 0)).rejects.toThrow('requires Tauri')
        await expect(nativeGenerationHostInit('agent')).rejects.toThrow('requires Tauri')

        expect(mocks.invoke).not.toHaveBeenCalled()
    })

    describe('storage port adapter', () => {
        it('forwards active targets, proofs and cancellation with decimal tickets unchanged', async () => {
            const status = routeStatus()
            const proof = { ticket, revision: 7, at: 'issued', affectedUnitKeys: ['["messages","c","v"]'] }
            mocks.invoke.mockImplementation(async (command, args) => {
                if (command === 'native_generation_active') return [status]
                if (command === 'native_generation_proof') {
                    expect(args).toEqual({ ticket })
                    return proof
                }
                expect(command).toBe('native_generation_cancel')
                expect(args.ticket).toEqual(ticket)
                return { ...status, cancelDecision: args.reason }
            })
            const port = createNativeGenerationPort()

            expect(await port.active()).toEqual([status])
            expect(await port.proof(ticket)).toBe(proof)
            await port.cancel(ticket, 'user', { onScreen: false })
            expect(mocks.invoke).toHaveBeenLastCalledWith('native_generation_cancel', { ticket, reason: 'user', onScreen: false })
            for (const reason of ['user', 'edit', 'plugin', 'authority', 'lifecycle'] as const) {
                expect(await port.cancel(ticket, reason)).toMatchObject({ ticket, cancelDecision: reason })
                expect(mocks.invoke).toHaveBeenLastCalledWith('native_generation_cancel', { ticket, reason })
            }
        })

        it('recovers a detached candidate through the open renderer without replacing the output revision', async () => {
            const status = routeStatus({
                phase: 'completed', output: 'committed', rerollPending: true, rerollDetached: true,
            })
            const projection = {
                kind: 'projected', revision: 9, characterId: 'c', conversationId: 'v',
                affectedUnitKeys: ['["conversation","c","v","rerollRecovery"]'],
            }
            mocks.invoke.mockResolvedValueOnce([status]).mockResolvedValueOnce(projection)
            const port = createNativeGenerationPort()
            const [active] = await port.active()
            expect(active).toMatchObject({ rerollPending: true, rerollDetached: true, pendingCommit: false })
            expect(await port.finishReroll!({ ticket: active.ticket, action: 'recover' })).toEqual(projection)
            expect(mocks.invoke).toHaveBeenLastCalledWith('native_generation_finish_reroll', {
                request: { ticket, action: 'recover', document: rendererDocument() },
            })
            expect(active.committedRevision).toBe(7)
        })

        it('reads stream updates with an optional decimal cursor and a bounded wait', async () => {
            const reset = { sequence: '9007199254740993', keep: 0, append: '🦊', closed: false } satisfies NativeGenerationStreamUpdate
            const delta = { sequence: '9007199254740994', keep: 2, append: '!', closed: false } satisfies NativeGenerationStreamUpdate
            mocks.invoke.mockResolvedValueOnce(reset).mockResolvedValueOnce(delta).mockResolvedValueOnce(delta)
            const port = createNativeGenerationPort()

            expect(await port.stream(ticket, undefined, -5)).toEqual(reset)
            expect(await port.stream(ticket, reset.sequence, 60_000, 0)).toEqual(delta)
            expect(await port.stream(ticket, delta.sequence, 10, 3)).toEqual(delta)
            expect(mocks.invoke.mock.calls).toEqual([
                ['native_generation_stream', { ticket, waitMs: 0 }],
                ['native_generation_stream', { ticket, have: reset.sequence, waitMs: 25_000, seenEmotions: 0 }],
                ['native_generation_stream', { ticket, have: delta.sequence, waitMs: 10, seenEmotions: 3 }],
            ])
        })

        it('returns a newly observed or settled ticket immediately before polling again', async () => {
            const running = routeStatus()
            const completed = routeStatus({ phase: 'completed', output: 'committed' })
            const waits: unknown[] = []
            mocks.invoke.mockImplementation(async (_command, args) => {
                waits.push(args.waitMs)
                return waits.length === 1 ? running : completed
            })
            const port = createNativeGenerationPort()

            expect(await port.status(ticket, 25_000)).toBe(running)
            expect(await port.status(ticket, 25_000)).toBe(completed)
            expect(waits).toEqual([null, null])
        })

        it('returns a dispatch change since the active listing without waiting for another change', async () => {
            const preparing = routeStatus({ preparationReady: false, dispatch: 'none' })
            const issued = routeStatus()
            mocks.invoke.mockResolvedValueOnce([preparing]).mockResolvedValueOnce(issued)
            const port = createNativeGenerationPort()
            await port.active()

            expect(await port.status(ticket, 25_000)).toBe(issued)
            expect(mocks.invoke.mock.calls.at(-1)).toEqual(['native_generation_status', { ticket, waitMs: null }])
        })

        it('long polls an unchanged running ticket after checking its current status', async () => {
            const running = routeStatus({ streaming: true })
            const completed = routeStatus({ phase: 'completed', output: 'committed' })
            const live = routeStatus({ streaming: true, streamEmotions: { count: 1, names: ['happy'] } })
            mocks.invoke.mockResolvedValueOnce([running]).mockResolvedValueOnce(live).mockResolvedValueOnce(completed)
            const port = createNativeGenerationPort()
            await port.active()

            expect(await port.status(ticket, 60_000)).toBe(completed)
            expect(mocks.invoke.mock.calls.slice(1)).toEqual([
                ['native_generation_status', { ticket, waitMs: null }],
                ['native_generation_status', { ticket, waitMs: 25_000, after: {
                    phase: 'running', dispatch: 'issued', checkpoint: '9007199254740993', committedRevision: 7,
                    pendingCommit: false, streaming: true, preparationReady: true, output: 'none', cancelDecision: null, diagnosticsAvailable: false,
                } }],
            ])
        })

        it('observes dispatch that changes between its immediate read and the long poll', async () => {
            const preparing = routeStatus({ preparationReady: false, dispatch: 'none' })
            const issued = routeStatus()
            mocks.invoke.mockImplementation(async (command, args) => {
                if (command === 'native_generation_active') return [preparing]
                if (args.waitMs === null) return preparing
                // Native has issued the request since the no-wait read. The observation
                // lets it return that change without waiting for the held provider reply.
                if (args.after?.dispatch === 'none' && args.after.preparationReady === false) return issued
                throw new Error('The status request missed the dispatch change')
            })
            const port = createNativeGenerationPort()
            await port.active()

            expect(await port.status(ticket, 25_000)).toBe(issued)
        })

        it.each([
            ['unknown-ticket', false], ['unknown-ticket', true],
            ['expired-ticket', false], ['expired-ticket', true],
        ] as const)('maps a gone ticket (%s) to the recovery error, long poll: %s', async (code, poll) => {
            const unknown = { code: 'validation', message: 'native-generation:' + code }
            const port = createNativeGenerationPort()
            if (poll) {
                const running = routeStatus()
                mocks.invoke.mockResolvedValueOnce([running]).mockResolvedValueOnce(running)
                await port.active()
            }
            mocks.invoke.mockRejectedValueOnce(unknown)

            await expect(port.status(ticket, 25_000)).rejects.toBeInstanceOf(NativeGenerationUnknownTicketError)
        })

        it('preserves other failures and leaves the raw facade rejection unchanged', async () => {
            const port = createNativeGenerationPort()
            for (const code of ['unknown-ticket', 'expired-ticket']) {
                const gone = { code: 'validation', message: 'native-generation:' + code }
                const other = { ...gone, code: 'store' }
                mocks.invoke.mockRejectedValueOnce(gone).mockRejectedValueOnce(other)

                await expect(nativeGenerationStatus(ticket)).rejects.toBe(gone)
                await expect(port.status(ticket)).rejects.toBe(other)
            }
            const transient = { code: 'validation', message: 'native-generation:store-unavailable' }
            mocks.invoke.mockRejectedValueOnce(transient)
            await expect(port.status(ticket)).rejects.toBe(transient)
        })
    })

    it.each(['replacer-before', 'replacer-after', 'preparation', 'output'] as const)('reports only a live lost %s failure on a followed ticket', stage => {
        const report = vi.fn()
        const port = createNativeGenerationPort(undefined, report)
        const failure = { category: 'plugin', stage, field: 'lost',
            httpStatus: null, sdkMessage: 'Plugin sandbox terminated' } as const
        port.reportRestoredHostFailure?.(routeStatus({ phase: 'failed', failure: { ...failure, sdkMessage: null } }))
        port.reportRestoredHostFailure?.(routeStatus({ phase: 'failed', failure: { ...failure, field: 'thrown' } }))
        port.reportRestoredHostFailure?.(routeStatus({ phase: 'running', failure }))
        expect(report).not.toHaveBeenCalled()
        port.reportRestoredHostFailure?.(routeStatus({ phase: 'failed', failure }))
        expect(report.mock.calls).toEqual([['Plugin sandbox terminated']])
    })

    it.each([false, true])('leaves a lost plugin to the notice of the failed handoff (failed=%s)', async failed => {
        const report = vi.fn()
        let end = () => {}
        const port = createNativeGenerationPort(() => new Promise((resolve, reject) => {
            end = failed ? () => reject(new Error('Synthetic lost exchange')) : resolve
        }), report)
        const handoff = port.handoffRestoredHost!(ticket, new AbortController().signal)
        port.reportRestoredHostFailure?.(routeStatus({ ticket, phase: 'failed', failure: { category: 'plugin', stage: 'output', field: 'lost',
            httpStatus: null, sdkMessage: 'Plugin sandbox terminated' } }))
        end()
        await handoff.catch(() => {})
        expect(report.mock.calls).toEqual(failed ? [] : [['Plugin sandbox terminated']])
    })

    it.each(['http', 'sdk', 'network', 'type', 'decode', 'plugin'] as const)('shows the trimmed thrown-error message for a %s failure', (category) => {
        const failure = { field: null, stage: 'body', httpStatus: null, sdkMessage: '  model x not found\n' }

        expect(nativeGenerationFailureMessage({ ...failure, category })).toBe('model x not found')
        expect(nativeGenerationFailureMessage({ ...failure, category, sdkMessage: null })).toBeNull()
    })

    it('displays the live memory error verbatim and has no detail after reopen', () => {
        const failure = { category: 'memory', field: null, stage: 'preparation', httpStatus: null, sdkMessage: 'Synthetic summary failure.\n' } as const
        expect(nativeGenerationFailureMessage(failure)).toBe(failure.sdkMessage)
        expect(nativeGenerationFailureMessage({ ...failure, sdkMessage: null })).toBeNull()
    })

    it.each([
        { category: 'decode', field: 'unexpected-tool-use', sdkMessage: null, key: 'unexpectedToolUse' },
        { category: 'decode', field: 'unknown-model', sdkMessage: 'Error: Unknown model selected', key: 'unknownModel' },
        { category: 'invalid', field: 'limit:history', sdkMessage: null, key: 'chatTooLong' },
    ] as const)('shows the localized failure for $field', async ({ category, field, sdkMessage, key }) => {
        const failure = { category, field, stage: 'buffered-json', httpStatus: null, sdkMessage } as const
        expect(nativeGenerationFailureMessage(failure)).toBe(language.errors[key])
        const english = language.errors[key]
        try {
            await changeLanguage('ko')
            expect(language.errors[key]).not.toBe(english)
            expect(nativeGenerationFailureMessage(failure)).toBe(language.errors[key])
        } finally {
            await changeLanguage('en')
        }
    })

    it('names the character set of a rejected reply in the app language', async () => {
        const failure = (field: string) => ({ category: 'banned', field, stage: 'offer', httpStatus: null, sdkMessage: null }) as const
        expect(nativeGenerationFailureMessage(failure('Hang'))).toBe(language.bannedCharacterset('Hangul'))
        try {
            await changeLanguage('ko')
            expect(nativeGenerationFailureMessage(failure('Hang'))).toBe(language.bannedCharacterset('한글'))
            // An imported setting can hold a name that is no script code.
            expect(nativeGenerationFailureMessage(failure('Hangul'))).toBe(language.bannedCharacterset('Hangul'))
        } finally {
            await changeLanguage('en')
        }
    })

    it.each(['unsupported', 'invalid', 'tokenizer', 'context-limit', 'limit', 'compat', 'consumer', 'unsupported-output', 'stale', 'interrupted'] as const)(
        'has no TS wording for a %s failure even when a message is present', (category) => {
            expect(nativeGenerationFailureMessage({ category, field: null, stage: null, httpStatus: null, sdkMessage: 'text' })).toBeNull()
        })
})
