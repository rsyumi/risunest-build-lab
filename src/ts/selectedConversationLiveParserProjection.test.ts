import { afterEach, describe, expect, test, vi } from 'vitest'
import { EditableViewportFixture as PersistentConversationViewportSource } from './conversationViewportSource.testSupport'
import type { ConversationViewportRow } from './conversationViewportSource'
import type { ProcessScriptCaptureContext } from './process/scripts'
import { nativeDisplayContext } from './parser/nativeDisplayRender'
import type { prepareNativeDisplaySource } from './parser/parser.svelte'
import { DisplayReadRecord } from './process/scriptVariableReads'
import {
    bindCompleteLiveParserContextAuthority,
    collectLiveChatParserUnsafeDependencies,
    createSelectedConversationLiveParserProjectionResolver,
    type SelectedConversationLiveParserProjectionDependencies,
} from './selectedConversationLiveParserProjection'
import type { Chat, character, Database, Message } from './storage/database.svelte'
import { ActiveConversationSession, createConversationSessionToken } from './storage/activeConversationSession'
import { createMetadataOnlySelectedConversation } from './storage/selectedConversationLifecycle'

const app = vi.hoisted(() => ({ runtime: 'web' as 'web' | 'tauri' }))
vi.mock('./platform', async () => (await import('./platform.testSupport')).platformModule(() => ({ runtime: app.runtime, os: 'windows' })))
vi.mock(import('./parser/parser.svelte'), () => ({
    // The app core's answer.
    prepareNativeDisplaySource: (async (projection, source, markup) => ({
        source, text: `${markup ? 'markup' : 'text'} of ${projection.chatID}`, reads: new DisplayReadRecord(),
    })) satisfies typeof prepareNativeDisplaySource,
} as unknown as typeof import('./parser/parser.svelte')))
afterEach(() => { app.runtime = 'web' })

const openHistory = () => ({ pass: 'live' as const, capture: () => null, settle: async () => null })
const CHARACTER_ID = 'character-id'
const CONVERSATION_ID = 'conversation-id'

function message(index: number, data = `message-${index}`): Message {
    return {
        role: index % 2 === 0 ? 'char' : 'user',
        data,
        chatId: `message-${index}`,
    }
}

function conversation(messages: Message[]): Chat {
    return {
        id: CONVERSATION_ID,
        message: messages,
    } as Chat
}

function owner(chat: Chat): character {
    return {
        type: 'character',
        chaId: CHARACTER_ID,
        name: 'Character',
        chatPage: 0,
        chats: [chat],
        customscript: [],
        triggerscript: [],
        additionalAssets: [],
        emotionImages: [],
    } as unknown as character
}

function context(currentCharacter: character): ProcessScriptCaptureContext {
    return {
        presetRegex: [],
        moduleRegexScripts: [],
        moduleAssets: [],
        dynamicAssets: false,
        dynamicAssetsEditDisplay: false,
        parserContext: {
            database: { characters: [currentCharacter] } as Database,
            character: currentCharacter,
            userName: 'User',
            personaPrompt: '',
            modules: [],
            moduleLorebooks: [],
            selectedCharID: 0,
            chatVariables: {},
            globalChatVariables: {},
            currentTime: 1,
        },
    }
}

function row(index: number, value: Message): ConversationViewportRow {
    return {
        key: `row-${index}` as ConversationViewportRow['key'],
        absoluteIndex: index,
        message: value,
        sourceVersion: 0,
    }
}

function harness(options: {
    messages?: Message[]
    unsafeDependencies?: SelectedConversationLiveParserProjectionDependencies['unsafeDependencies']
    onAcquire?: () => void
    metadataOnly?: boolean
    advanceRevisionDuringAcquire?: boolean
    navigateDuringAcquire?: boolean
    whole?: boolean
    maxProjectionMessages?: number
} = {}) {
    const messages = options.messages ?? Array.from({ length: 8 }, (_, index) => message(index))
    let currentChat = conversation([])
    let forbiddenHistoryReads = 0
    if (options.metadataOnly) {
        Object.defineProperty(currentChat, 'message', {
            get() {
                forbiddenHistoryReads += 1
                throw new Error('Metadata-only history must not be read')
            },
            enumerable: false,
        })
    }
    if (options.whole) currentChat = conversation(messages)
    let currentCharacter = owner(currentChat)
    let windowed = !options.whole
    let releases = 0
    const boundedContextMessageCounts: number[] = []
    const completeContextMessageCounts: number[] = []
    const target = {
        characterId: CHARACTER_ID,
        conversationId: CONVERSATION_ID,
        navigationGeneration: 1,
        storeRevision: 4,
    } as any
    const dependencies: SelectedConversationLiveParserProjectionDependencies = {
        runtime: {
            store: {
                async readConversationWindow({ characterId, conversationId, startIndex, limit }) {
                    const selected = messages.slice(startIndex, startIndex + limit)
                    return {
                        revision: target.storeRevision,
                        value: {
                            characterId,
                            conversationId,
                            startIndex,
                            endIndex: startIndex + selected.length,
                            totalMessages: messages.length,
                            messages: selected,
                            hasMoreBefore: startIndex > 0,
                            hasMoreAfter: startIndex + selected.length < messages.length,
                        },
                    }
                },
            } as any,
            captureSelectedConversationTarget: () => ({ ...target }),
            getActiveConversationSession: () => null, peekDisplayRecordRevision: () => null, flushPendingDataLocallyForCheckpoint: async () => true,
            captureSelectedConversationAuthority: () => windowed
                ? {
                    kind: 'windowed',
                    characterId: CHARACTER_ID,
                    conversationId: CONVERSATION_ID,
                    storeRevision: target.storeRevision,
                    totalMessages: messages.length,
                    sessionToken: 'session',
                    persistedSessionVersion: 0,
                    sessionVersion: 0,
                } as any
                : null,
            acquireCompleteConversation: vi.fn(async () => {
                options.onAcquire?.()
                if (options.advanceRevisionDuringAcquire) target.storeRevision += 1
                if (options.navigateDuringAcquire) target.navigationGeneration += 1
                windowed = false
                currentChat = conversation(messages)
                currentCharacter = owner(currentChat)
                return {
                    reason: 'live-render',
                    target: { ...target },
                    session: {
                        totalMessages: messages.length,
                        storeRevision: target.storeRevision,
                        isActive: true,
                        matchesConversation: (characterId: string, chat: Chat) => (
                            characterId === CHARACTER_ID && chat === currentChat
                        ),
                        locate: (absoluteIndex: number) => ({ absoluteIndex }),
                        readMessage: (locator: { absoluteIndex: number }) => messages[locator.absoluteIndex],
                    } as any,
                    release: () => releases += 1,
                }
            }),
        },
        captureCurrent: () => ({ character: currentCharacter, conversation: currentChat }),
        createBoundedContextSeed: ({ character }) => {
            boundedContextMessageCounts.push(options.metadataOnly ? 0 : character.chats[character.chatPage].message.length)
            return context({ ...character, chatPage: 0, chats: [{ ...character.chats[character.chatPage], message: [] }] } as character)
        },
        createCompleteContext: ({ character }) => {
            completeContextMessageCounts.push(character.chats[character.chatPage].message.length)
            return context(character as character)
        },
        parserSource: () => ({ guiHTML: '' }),
        unsafeDependencies: options.unsafeDependencies ?? (() => []),
        maxProjectionMessages: options.maxProjectionMessages ?? 6,
    }
    return {
        target,
        resolver: createSelectedConversationLiveParserProjectionResolver(dependencies),
        dependencies,
        messages,
        acquire: dependencies.runtime.acquireCompleteConversation,
        releases: () => releases,
        pageOut() {
            windowed = true
            currentChat = createMetadataOnlySelectedConversation(currentChat)
            currentCharacter = owner(currentChat)
        },
        boundedContextMessageCounts,
        completeContextMessageCounts,
        forbiddenHistoryReads: () => forbiddenHistoryReads,
    }
}

async function cachedHarness(options: Parameters<typeof harness>[0] = {}, startIndex = 2, limit = 6) {
    const result = harness(options)
    const source = new PersistentConversationViewportSource({
        reader: result.dependencies.runtime.store,
        characterId: CHARACTER_ID,
        conversationId: CONVERSATION_ID,
        revision: 4,
        totalMessages: result.messages.length,
        rowBudget: 64,
    })
    result.dependencies.runtime.getActiveConversationViewportSource = () => source
    await source.ensureRange({ startIndex, limit, reason: 'viewport' })
    const readWindow = result.dependencies.runtime.store.readConversationWindow.bind(result.dependencies.runtime.store)
    const reads = vi.spyOn(result.dependencies.runtime.store, 'readConversationWindow')
    const releases = vi.fn()
    const acquirePin = source.acquireRangePin.bind(source)
    vi.spyOn(source, 'acquireRangePin').mockImplementation((...args) => {
        const pin = acquirePin(...args)
        return { release: () => { releases(); pin.release() } }
    })
    return { ...result, source, reads, readWindow, pinReleases: releases }
}

describe('selected conversation live parser projection', () => {
    test('reuses leased persisted viewport rows without store reads and isolates parser mutations', async () => {
        const testHarness = await cachedHarness()
        const result = await testHarness.resolver.resolve({
            row: testHarness.source.snapshot().rowAt(7)!,
            totalMessages: 8,
        })
        expect(result.kind).toBe('bounded')
        if (result.kind !== 'bounded') throw new Error('Expected bounded projection')
        expect(result.messages).toEqual(testHarness.messages.slice(7))
        expect(testHarness.reads).not.toHaveBeenCalled()
        expect(testHarness.pinReleases).toHaveBeenCalledOnce()
        result.context.parserContext.character.chats[0].message[0].data = 'parser side effect'
        expect(testHarness.source.snapshot().rowAt(7)!.message.data).toBe('message-7')
    })

    test('reads only gaps around reusable rows and preserves literal dependencies outside the viewport', async () => {
        const messages = Array.from({ length: 8 }, (_, index) => message(index))
        messages[7].data = '{{previouschatlog::0}}'
        const testHarness = await cachedHarness({ messages, maxProjectionMessages: 8 }, 5, 3)
        const result = await testHarness.resolver.resolve({
            row: testHarness.source.snapshot().rowAt(7)!, totalMessages: 8,
        })
        expect(result).toMatchObject({ kind: 'bounded', historyOffset: 7 })
        if (result.kind !== 'bounded') throw new Error('Expected bounded projection')
        expect(result.context.parserContext.historyAccess?.row(0)?.data).toBe('message-0')
        expect(testHarness.reads).toHaveBeenCalledExactlyOnceWith({
            characterId: CHARACTER_ID, conversationId: CONVERSATION_ID, startIndex: 0, limit: 1,
        })
        expect(testHarness.pinReleases).toHaveBeenCalledOnce()
    })

    test('names a row to the app core by its place without reading the shell history', async () => {
        app.runtime = 'tauri'
        const testHarness = await cachedHarness({ metadataOnly: true })
        testHarness.dependencies.parserSource = () => '{{previouscharchat}}'
        const projection = await testHarness.resolver.resolve({
            row: testHarness.source.snapshot().rowAt(7)!, totalMessages: 8,
        })
        if (projection.kind !== 'bounded') throw new Error('Expected bounded projection')
        const selected = owner(testHarness.dependencies.captureCurrent()!.conversation)
        const context = { parserProjection: projection, scriptContext: projection.context }
        const target = nativeDisplayContext(selected, 7, context, {}, selected, () => 'preset', openHistory)
        expect(target).toMatchObject({
            characterId: CHARACTER_ID, conversationId: CONVERSATION_ID, chatId: 'message-7', index: 7, message: message(7),
        })
        expect(target?.history).toBe(projection.context.parserContext.displayHistory)
        expect(nativeDisplayContext(selected, 7, { scriptContext: projection.context }, {}, selected, () => 'preset', openHistory)).toBeUndefined()
        expect(testHarness.forbiddenHistoryReads()).toBe(0)
        const unloaded = owner(createMetadataOnlySelectedConversation(conversation([])))
        const byIndex = nativeDisplayContext(unloaded, 7, {}, { chatRole: 'user' }, unloaded, () => 'preset', openHistory)
        expect(byIndex).toMatchObject({ characterId: CHARACTER_ID, conversationId: CONVERSATION_ID, index: 7 })
        expect(byIndex?.message).toBeUndefined()
    })

    test('reads resident optimistic edits before persistence without hydrating the conversation', async () => {
        const testHarness = await cachedHarness()
        const capture = testHarness.dependencies.runtime.captureSelectedConversationAuthority
        testHarness.dependencies.runtime.captureSelectedConversationAuthority = () => ({
            ...capture()!, sessionVersion: 1,
        })
        testHarness.source.applyOptimisticRange(3, 1, [message(3, 'pending edit')])
        testHarness.dependencies.parserSource = () => '{{previouschatlog::3}}'
        const result = await testHarness.resolver.resolve({
            row: testHarness.source.snapshot().rowAt(7)!, totalMessages: 8,
        })
        expect(result.kind).toBe('bounded')
        if (result.kind !== 'bounded') throw new Error('Expected bounded projection')
        expect(result.messages[0].data).toBe('message-7')
        expect(result.context.parserContext.historyAccess?.row(3)?.data).toBe('pending edit')
        expect(testHarness.reads).not.toHaveBeenCalled()
        expect(testHarness.pinReleases).toHaveBeenCalledOnce()
    })

    test('does not reuse rows from a replaced viewport revision', async () => {
        const testHarness = await cachedHarness()
        const selectedRow = testHarness.source.snapshot().rowAt(7)!
        testHarness.source.advanceRevision(5, 8)
        const result = await testHarness.resolver.resolve({ row: selectedRow, totalMessages: 8 })
        expect(result.kind).toBe('bounded')
        expect(testHarness.reads).toHaveBeenCalledTimes(1)
        expect(testHarness.pinReleases).not.toHaveBeenCalled()
    })

    test('retains completed projections and captures a new revision when unchanged viewport rows advance', async () => {
        const testHarness = await cachedHarness()
        const runtime = testHarness.dependencies.runtime
        const captureTarget = runtime.captureSelectedConversationTarget
        const captureAuthority = runtime.captureSelectedConversationAuthority
        let revision = 4
        runtime.captureSelectedConversationTarget = () => ({ ...captureTarget()!, storeRevision: revision })
        runtime.captureSelectedConversationAuthority = () => ({ ...captureAuthority()!, storeRevision: revision })
        // Model the storage-only seam, which preserves the source, rows, keys and render version.
        const selectedRow = testHarness.source.snapshot().rowAt(7)!
        const retained = await testHarness.resolver.resolve({ row: selectedRow, totalMessages: 8 })
        revision = 5
        testHarness.source.advanceUnchangedRevision(revision)
        const fresh = await testHarness.resolver.resolve({ row: selectedRow, totalMessages: 8 })

        expect(retained).toMatchObject({ kind: 'bounded', revision: 4 })
        expect(fresh).toMatchObject({ kind: 'bounded', revision: 5 })
        if (retained.kind !== 'bounded' || fresh.kind !== 'bounded') throw new Error('Expected bounded projections')
        expect(fresh.messages).toEqual(retained.messages)
        expect(testHarness.reads).not.toHaveBeenCalled()
        expect(testHarness.pinReleases).toHaveBeenCalledTimes(2)
    })

    test.each([true, false])('renews a retained projection on its next pass after a silent revision advance (resident %s)', async (resident) => {
        const h = await cachedHarness({}, 7, 1)
        const onStale = vi.fn()
        const selectedRow = resident ? h.source.snapshot().rowAt(7)! : row(7, h.messages[7])
        const retained = await h.resolver.resolve({ row: selectedRow, totalMessages: 8, onStale })
        if (retained.kind !== 'bounded') throw new Error('Expected bounded projection')
        const changed = vi.fn()
        const unsubscribe = h.source.subscribe(changed)
        changed.mockClear()
        h.target.storeRevision = 5
        h.source.advanceUnchangedRevision(5)
        expect(changed).not.toHaveBeenCalled()
        expect(onStale).not.toHaveBeenCalled()
        await expect(retained.context.parserContext.prepareHistory!('{{previouschatlog::0}}', 7, false)).rejects.toThrow()
        expect(onStale).toHaveBeenCalledOnce()
        const fresh = await h.resolver.resolve({ row: selectedRow, totalMessages: 8 })
        if (fresh.kind !== 'bounded') throw new Error('Expected bounded projection')
        expect((await fresh.context.parserContext.prepareHistory!('{{previouschatlog::0}}', 7, false)).row(0)?.data).toBe('message-0')
        unsubscribe()
        h.source.dispose()
    })

    describe.each(['row', 'later pass of a row', 'greeting', 'later pass of a greeting'] as const)('a %s that reads a revision the page has not adopted yet', (reader) => {
        async function readAhead() {
            const h = await cachedHarness({}, 7, 1)
            const listeners = new Set<Parameters<NonNullable<typeof h.dependencies.runtime.subscribeActiveConversationViewportSource>>[0]>()
            h.dependencies.runtime.subscribeActiveConversationViewportSource = (listener) => {
                listeners.add(listener)
                return () => { listeners.delete(listener) }
            }
            const far = '{{previouschatlog::0}}'
            const later = reader.startsWith('later')
            const prepare = async (input: { signal?: AbortSignal, onStale?: () => void }) => {
                if (reader.endsWith('greeting')) {
                    return (await h.resolver.acquireConversationStart!({ greeting: later ? 'plain' : far, totalMessages: 8, ...input }))!.projection!
                }
                h.dependencies.parserSource = () => later ? '' : far
                const projection = await h.resolver.resolve({ row: h.source.snapshot().rowAt(7)!, totalMessages: 8, ...input })
                if (projection.kind !== 'bounded') throw new Error('Expected bounded projection')
                return projection
            }
            const controller = new AbortController()
            const onStale = vi.fn()
            const input = { signal: controller.signal, onStale }
            const retained = later ? await prepare(input) : null
            const pass = async (projection: Awaited<ReturnType<typeof prepare>> | null, options: typeof input | {}) => projection
                ? await projection.context.parserContext.prepareHistory!(far, reader.endsWith('greeting') ? -1 : 7, false)
                : (await prepare(options)).context.parserContext.historyAccess!
            let stored = 5
            h.reads.mockImplementation(async (query) => ({ ...(await h.readWindow(query))!, revision: stored }))
            return {
                commit: () => { stored++ },
                replaceSource() {
                    h.dependencies.runtime.getActiveConversationViewportSource = () => null
                    for (const listener of [...listeners]) listener(null)
                },
                leave() {
                    h.target.navigationGeneration++
                    this.replaceSource()
                },
                beforeNextRead: (action: () => void) => h.reads.mockImplementationOnce(async (query) => {
                    action()
                    return { ...(await h.readWindow(query))!, revision: stored }
                }),
                controller, onStale, listeners,
                read: () => pass(retained, input),
                readFresh: async () => pass(later ? await prepare({}) : null, {}),
                adopt() {
                    h.target.storeRevision = stored
                    h.source.advanceUnchangedRevision(stored)
                    for (const listener of [...listeners]) listener(h.source)
                },
            }
        }

        test('is prepared again once the page has it', async () => {
            const h = await readAhead()
            const settled = vi.fn()
            const read = h.read().catch(settled)
            await vi.waitFor(() => expect(h.listeners.size).toBe(1))
            // Another change of the page does not bring the revision.
            for (const listener of [...h.listeners]) listener(null)
            await new Promise((resolve) => setTimeout(resolve))
            expect(settled).not.toHaveBeenCalled()
            expect(h.onStale).not.toHaveBeenCalled()
            h.adopt()
            await read
            expect(settled).toHaveBeenCalledOnce()
            await vi.waitFor(() => expect(h.onStale).toHaveBeenCalledOnce())
            expect(h.listeners.size).toBe(0)
            expect((await h.readFresh()).row(0)?.data).toBe('message-0')
        })

        test('ends quietly when its conversation is left', async () => {
            const h = await readAhead()
            const read = expect(h.read()).rejects.toThrow()
            await vi.waitFor(() => expect(h.listeners.size).toBe(1))
            // The page changes before the screen lets go of the row.
            h.leave()
            await new Promise((resolve) => setTimeout(resolve))
            expect(h.listeners.size).toBe(1)
            h.controller.abort()
            await read
            h.adopt()
            await new Promise((resolve) => setTimeout(resolve))
            expect(h.onStale).not.toHaveBeenCalled()
            expect(h.listeners.size).toBe(0)
        })

        test.each(['while it waits', 'before its read fails'])('is prepared again at once when a complete load replaces the source %s', async (when) => {
            const h = await readAhead()
            const order: string[] = []
            h.onStale.mockImplementation(() => { order.push('prepared again') })
            if (when === 'before its read fails') h.beforeNextRead(h.replaceSource)
            const read = h.read().catch(() => { order.push('failed') })
            if (when === 'while it waits') {
                await vi.waitFor(() => expect(h.listeners.size).toBe(1))
                h.replaceSource()
            }
            await read
            expect(order).toEqual(['prepared again', 'failed'])
            expect(h.listeners.size).toBe(0)
        })

        test('fails after a while, and is prepared again when the page follows later', async () => {
            const h = await readAhead()
            vi.useFakeTimers()
            try {
                const read = expect(h.read()).rejects.toThrow('Conversation revision changed')
                await vi.advanceTimersByTimeAsync(5_000)
                await read
                // Neither the next pass nor another reader waits again while the page stays where it is.
                if (reader.startsWith('later')) await expect(h.read()).rejects.toThrow('Conversation revision changed')
                const other = expect(h.readFresh()).rejects.toThrow('Conversation revision changed')
                await vi.advanceTimersByTimeAsync(0)
                await other
                expect(h.onStale).not.toHaveBeenCalled()
                h.adopt()
                await vi.advanceTimersByTimeAsync(0)
                expect(h.onStale).toHaveBeenCalledOnce()
                expect(h.listeners.size).toBe(0)
                // The next commit is waited for again.
                h.commit()
                const settled = vi.fn()
                const next = h.readFresh().catch(settled)
                await vi.advanceTimersByTimeAsync(1_000)
                expect(settled).not.toHaveBeenCalled()
                h.adopt()
                await next
                expect(settled).toHaveBeenCalledOnce()
            } finally {
                vi.useRealTimers()
            }
        })
    })

    test.each([false, true])('shows a streamed text that reads a revision the page has not adopted yet (later pass %s)', async (later) => {
        const h = await cachedHarness({}, 7, 1)
        const listeners = new Set<(source: typeof h.source) => void>()
        h.dependencies.runtime.subscribeActiveConversationViewportSource = (listener) => {
            listeners.add(listener)
            return () => { listeners.delete(listener) }
        }
        const far = '{{previouschatlog::0}}'
        const onStale = vi.fn()
        const request = { message: message(8, later ? 'plain' : far), storedTotalMessages: 8, signal: new AbortController().signal, onStale }
        const retained = later ? await h.resolver.resolveTransientTail!(request) : null
        h.reads.mockImplementation(async (query) => ({ ...(await h.readWindow(query))!, revision: 5 }))
        const pending = retained ? retained.context.parserContext.prepareHistory!(far, 8, false) : h.resolver.resolveTransientTail!(request)
        const failed = vi.fn()
        const read = pending.catch(failed)
        await vi.waitFor(() => expect(listeners.size).toBe(1))
        expect(onStale).not.toHaveBeenCalled()
        h.target.storeRevision = 5
        h.source.advanceUnchangedRevision(5)
        for (const listener of [...listeners]) listener(h.source)
        const shown = await read
        // The text itself is prepared again here. A pass that already runs asks its owner.
        await vi.waitFor(() => expect(onStale).toHaveBeenCalledTimes(later ? 1 : 0))
        expect(failed).toHaveBeenCalledTimes(later ? 1 : 0)
        if (!later) expect(shown).toMatchObject({ kind: 'bounded', revision: 5, chatID: 8 })
        expect(listeners.size).toBe(0)
    })

    test('notifies a revision advance during an in-flight row resolve before rejecting it', async () => {
        const h = await cachedHarness({}, 7, 1)
        h.dependencies.parserSource = () => '{{previouschatlog::0}}'
        h.reads.mockImplementationOnce(async (query) => {
            const result = await h.readWindow(query)
            h.target.storeRevision = 5
            h.source.advanceUnchangedRevision(5)
            return result
        })
        const controller = new AbortController()
        const onStale = vi.fn(() => controller.abort())
        await expect(h.resolver.resolve({ row: h.source.snapshot().rowAt(7)!, totalMessages: 8,
            signal: controller.signal, onStale })).rejects.toThrow()
        expect(onStale).toHaveBeenCalledOnce()
        expect(controller.signal.aborted).toBe(true)
        expect(await h.resolver.resolve({ row: h.source.snapshot().rowAt(7)!, totalMessages: 8 })).toMatchObject({ revision: 5 })
        h.source.dispose()
    })

    test('notifies a revision advance during initial greeting preparation before rejecting it', async () => {
        const h = await cachedHarness({}, 7, 1)
        h.reads.mockImplementationOnce(async (query) => {
            const result = await h.readWindow(query)
            h.target.storeRevision = 5
            h.source.advanceUnchangedRevision(5)
            return result
        })
        const controller = new AbortController()
        const onStale = vi.fn(() => controller.abort())
        await expect(h.resolver.acquireConversationStart!({ greeting: '{{previouschatlog::0}}', totalMessages: 8,
            signal: controller.signal, onStale })).rejects.toThrow()
        expect(onStale).toHaveBeenCalledOnce()
        expect(controller.signal.aborted).toBe(true)
        const lease = await h.resolver.acquireConversationStart!({ greeting: '{{previouschatlog::0}}', totalMessages: 8 })
        expect(lease!.projection!.context.parserContext.historyAccess!.row(0)?.data).toBe('message-0')
        lease?.release()
        h.source.dispose()
    })

    test.each([false, true])('prepares greeting gaps with an optimistic total (later pass %s)', async (later) => {
        const h = await cachedHarness({}, 7, 1)
        h.source.applyOptimisticRange(8, 0, [message(8, 'pending tail')])
        const lease = await h.resolver.acquireConversationStart!({ greeting: later ? 'plain' : '{{previouschatlog::0}}', totalMessages: 9 })
        const parser = lease!.projection!.context.parserContext
        const access = later ? await parser.prepareHistory!('{{previouschatlog::0}}', -1, false) : parser.historyAccess!
        expect(access.row(0)?.data).toBe('message-0')
        lease?.release()
        h.source.dispose()
    })

    test('fences an in-flight gap read after an unchanged revision advance and renews at the new revision', async () => {
        const testHarness = await cachedHarness({}, 7, 1)
        testHarness.dependencies.parserSource = () => '{{previouschatlog::0}}'
        const runtime = testHarness.dependencies.runtime
        const captureTarget = runtime.captureSelectedConversationTarget
        const captureAuthority = runtime.captureSelectedConversationAuthority
        let revision = 4
        runtime.captureSelectedConversationTarget = () => ({ ...captureTarget()!, storeRevision: revision })
        runtime.captureSelectedConversationAuthority = () => ({ ...captureAuthority()!, storeRevision: revision })
        testHarness.reads.mockImplementation(async (query) => {
            const result = await testHarness.readWindow(query)
            revision = 5
            testHarness.source.advanceUnchangedRevision(revision)
            return result && { ...result, revision }
        })
        const selectedRow = testHarness.source.snapshot().rowAt(7)!

        await expect(testHarness.resolver.resolve({ row: selectedRow, totalMessages: 8 }))
            .rejects.toMatchObject({ name: 'ChatParserHistoryProjectionStaleError' })
        const fresh = await testHarness.resolver.resolve({ row: selectedRow, totalMessages: 8 })
        expect(fresh).toMatchObject({ kind: 'bounded', revision: 5 })
        if (fresh.kind !== 'bounded') throw new Error('Expected bounded projection')
        expect(fresh.context.parserContext.historyAccess?.row(0)?.data).toBe('message-0')
        expect(testHarness.pinReleases).toHaveBeenCalledTimes(2)
    })

    test.each(['navigation', 'mutation', 'abort', 'source', 'revision', 'session'])(
        'rejects cached projections after %s during a missing-range read and releases the pin',
        async (change) => {
            const testHarness = await cachedHarness({}, 7, 1)
            testHarness.dependencies.parserSource = () => '{{previouschatlog::0}}'
            const controller = new AbortController()
            let current = true
            testHarness.reads.mockImplementation(async (query) => {
                const result = await testHarness.readWindow(query)
                if (change === 'navigation') current = false
                if (change === 'abort') controller.abort()
                if (change === 'source') testHarness.dependencies.runtime.getActiveConversationViewportSource = () => null
                if (change === 'revision') testHarness.source.advanceRevision(5, 8)
                if (change === 'session') {
                    const capture = testHarness.dependencies.runtime.captureSelectedConversationAuthority
                    testHarness.dependencies.runtime.captureSelectedConversationAuthority = () => ({
                        ...capture()!, sessionToken: createConversationSessionToken(),
                    })
                }
                if (change === 'mutation') {
                    const capture = testHarness.dependencies.runtime.captureSelectedConversationAuthority
                    testHarness.dependencies.runtime.captureSelectedConversationAuthority = () => ({
                        ...capture()!, sessionVersion: 1,
                    })
                }
                return result
            })
            await expect(testHarness.resolver.resolve({
                row: testHarness.source.snapshot().rowAt(7)!, totalMessages: 8,
                signal: controller.signal, isCurrent: () => current,
            })).rejects.toMatchObject({ name: change === 'abort' ? 'AbortError' : 'ChatParserHistoryProjectionStaleError' })
            expect(testHarness.pinReleases).toHaveBeenCalledOnce()
        },
    )

    test.each(['lua', 'plugin-v2', 'display-trigger'] as const)(
        'still supplies complete history to %s and releases the viewport pin before promotion',
        async (dependency) => {
            const testHarness = await cachedHarness({ unsafeDependencies: () => [dependency] })
            const result = await testHarness.resolver.resolve({
                row: testHarness.source.snapshot().rowAt(7)!, totalMessages: 8,
            })
            expect(result.kind).toBe('complete')
            expect(testHarness.completeContextMessageCounts).toEqual([8])
            expect(testHarness.pinReleases).toHaveBeenCalledOnce()
            expect(testHarness.releases()).toBe(0)
            if (result.kind === 'complete') result.release()
            expect(testHarness.releases()).toBe(1)
        },
    )
    test.each(['history', 'revision'] as const)('keeps a plain greeting windowed and prepares it again when a later pass meets a skipped %s change', async (change) => {
        const testHarness = await cachedHarness({ metadataOnly: true })
        const runtime = testHarness.dependencies.runtime
        const captureTarget = runtime.captureSelectedConversationTarget
        const captureAuthority = runtime.captureSelectedConversationAuthority
        let revision = 4
        runtime.captureSelectedConversationTarget = () => ({ ...captureTarget()!, storeRevision: revision })
        runtime.captureSelectedConversationAuthority = () => ({ ...captureAuthority()!, storeRevision: revision })
        const controller = new AbortController()
        const onStale = vi.fn()
        const lease = await testHarness.resolver.acquireConversationStart!({
            greeting: 'Synthetic greeting',
            totalMessages: 8,
            signal: controller.signal,
            onStale,
        })
        expect(lease?.projection?.context.parserContext.historyAccess?.length).toBe(8)
        expect(testHarness.acquire).not.toHaveBeenCalled()
        expect(testHarness.forbiddenHistoryReads()).toBe(0)
        // The greeting read no row, so refreshes skip this edit until a later pass reads it.
        if (change === 'history') testHarness.source.applyOptimisticRange(7, 1, [message(7, 'pending tail')])
        else revision = 5
        const prepareHistory = lease!.projection!.context.parserContext.prepareHistory!
        await expect(prepareHistory('{{lastmessage}}', -1, false)).rejects.toThrow('Chat parser history projection became stale')
        expect(onStale).toHaveBeenCalledOnce()
        // The greeting hears about it after the parse call stack, which can be a Svelte derived.
        const repeated = prepareHistory('{{lastmessage}}', -1, false)
        expect(onStale).toHaveBeenCalledOnce()
        await expect(repeated).rejects.toThrow('Chat parser history projection became stale')
        expect(onStale).toHaveBeenCalledTimes(2)
        controller.abort()
        await expect(prepareHistory('{{lastmessage}}', -1, false)).rejects.toThrow()
        expect(onStale).toHaveBeenCalledTimes(2)
    })

    test.each(['history', 'revision', 'unpinned revision'] as const)('asks a row to prepare again only when its later pass fails on a changed %s', async (change) => {
        const testHarness = await cachedHarness()
        const runtime = testHarness.dependencies.runtime
        const captureTarget = runtime.captureSelectedConversationTarget
        const captureAuthority = runtime.captureSelectedConversationAuthority
        let revision = 4
        runtime.captureSelectedConversationTarget = () => ({ ...captureTarget()!, storeRevision: revision })
        runtime.captureSelectedConversationAuthority = () => ({ ...captureAuthority()!, storeRevision: revision })
        const controller = new AbortController()
        const onStale = vi.fn()
        const row = testHarness.source.snapshot().rowAt(5)!
        // Without a viewport source the row reads its history from storage and keeps no resident rows.
        if (change === 'unpinned revision') runtime.getActiveConversationViewportSource = () => null
        const result = await testHarness.resolver.resolve({
            row,
            totalMessages: 8,
            signal: controller.signal,
            onStale,
        })
        if (result.kind !== 'bounded') throw new Error('Expected bounded projection')
        const prepareHistory = result.context.parserContext.prepareHistory!
        // A failure without a history change would only fail again.
        testHarness.reads.mockRejectedValueOnce(new Error('Synthetic read failure'))
        await expect(prepareHistory('{{previouschatlog::0}}', 5, false)).rejects.toThrow('Synthetic read failure')
        expect(onStale).not.toHaveBeenCalled()
        if (change === 'history') testHarness.source.applyOptimisticRange(7, 1, [message(7, 'pending tail')])
        // A storage-only commit, such as a character edit while a response streams, changes no row.
        else revision = 5
        await expect(prepareHistory('{{lastmessage}}', 5, false)).rejects.toThrow('Chat parser history projection became stale')
        expect(onStale).toHaveBeenCalledOnce()
        controller.abort()
        await expect(prepareHistory('{{lastmessage}}', 5, false)).rejects.toThrow()
        expect(onStale).toHaveBeenCalledOnce()
    })

    test('uses the resident greeting history while a same-ID message edit is pending', async () => {
        const { dependencies, resolver, target } = harness()
        const chat = conversation([message(0)])
        const character = owner(chat)
        const session = new ActiveConversationSession({
            characterId: CHARACTER_ID, conversationId: CONVERSATION_ID, conversation: chat, storeRevision: target.storeRevision,
        })
        dependencies.captureCurrent = () => ({ character, conversation: chat })
        dependencies.runtime.captureSelectedConversationAuthority = () => null
        const lastMessage = async () => {
            const lease = await resolver.acquireConversationStart!({ greeting: '{{lastmessage}}', totalMessages: 1 })
            const text = lease!.projection!.context.parserContext.historyAccess!.row(0)?.data
            lease!.release()
            return text
        }
        expect(await lastMessage()).toBe('message-0')
        session.edit(session.locate(0), message(0, 'pending'))
        expect(await lastMessage()).toBe('pending')
    })

    test('holds complete authority for a Lua greeting even when there are no message rows', async () => {
        const testHarness = harness({
            messages: [],
            metadataOnly: true,
            unsafeDependencies: () => ['lua'],
        })
        const lease = await testHarness.resolver.acquireConversationStart!({
            greeting: 'Synthetic greeting',
            totalMessages: 0,
        })
        expect(testHarness.acquire).toHaveBeenCalledTimes(1)
        expect(testHarness.forbiddenHistoryReads()).toBe(0)
        expect(testHarness.releases()).toBe(0)
        expect(lease).not.toBeNull()
        lease!.release()
        lease!.release()
        expect(testHarness.releases()).toBe(1)
    })

    test('accepts the same empty conversation retargeted after promotion flushes pending data', async () => {
        const testHarness = harness({
            messages: [],
            unsafeDependencies: () => ['lua'],
            advanceRevisionDuringAcquire: true,
        })
        const lease = await testHarness.resolver.acquireConversationStart!({
            greeting: 'Synthetic greeting',
            totalMessages: 0,
        })
        expect(lease).not.toBeNull()
        expect(testHarness.releases()).toBe(0)
        lease!.release()
        expect(testHarness.releases()).toBe(1)
    })

    test('rejects a greeting retargeted by navigation even if character and chat IDs match', async () => {
        const testHarness = harness({
            messages: [],
            unsafeDependencies: () => ['lua'],
            advanceRevisionDuringAcquire: true,
            navigateDuringAcquire: true,
        })
        await expect(
            testHarness.resolver.acquireConversationStart!({
                greeting: 'Synthetic greeting',
                totalMessages: 0,
            }),
        ).rejects.toThrow('Chat parser history projection became stale')
        expect(testHarness.releases()).toBe(1)
    })

    test.each(['{{history}}', '{{previouschatlog::0}}', '{{previouscharchat}}', '{#history}}', '{#previouscharchat}}', '{#lastmessage}}'])(
        'prepares greeting history expressions without reading the metadata-only shell: %s',
        async (greeting) => {
            const testHarness = harness({ metadataOnly: true })
            const lease = await testHarness.resolver.acquireConversationStart!({
                greeting,
                totalMessages: 8,
            })
            expect(testHarness.acquire).toHaveBeenCalledTimes(greeting.includes('history') ? 1 : 0)
            if (greeting === '{{previouschatlog::0}}') expect(lease?.projection?.context.parserContext.historyAccess?.row(0)?.data).toBe('message-0')
            if (greeting.includes('previouscharchat')) expect(lease?.projection?.context.parserContext.historyAccess?.previous('char', 8, 1)[0]?.data).toBe('message-6')
            if (greeting.includes('lastmessage')) expect(lease?.projection?.context.parserContext.historyAccess?.row(7)?.data).toBe('message-7')
            expect(testHarness.forbiddenHistoryReads()).toBe(0)
            lease!.release()
            expect(testHarness.releases()).toBe(greeting.includes('history') ? 1 : 0)
        },
    )

    test('releases a greeting lease when the component is cancelled during promotion', async () => {
        const controller = new AbortController()
        const testHarness = harness({
            unsafeDependencies: () => ['lua'],
            onAcquire: () => controller.abort(),
        })
        await expect(
            testHarness.resolver.acquireConversationStart!({
                greeting: 'Synthetic greeting',
                totalMessages: 8,
                signal: controller.signal,
            }),
        ).rejects.toMatchObject({ name: 'AbortError' })
        expect(testHarness.releases()).toBe(1)
    })

    test('releases a greeting lease when navigation supersedes its request', async () => {
        let current = true
        const testHarness = harness({
            unsafeDependencies: () => ['lua'],
            onAcquire: () => {
                current = false
            },
        })
        await expect(
            testHarness.resolver.acquireConversationStart!({
                greeting: 'Synthetic greeting',
                totalMessages: 8,
                isCurrent: () => current,
            }),
        ).rejects.toThrow('Chat parser history projection became stale')
        expect(testHarness.releases()).toBe(1)
    })

    test('rejects a greeting whose message count changed while acquiring history', async () => {
        const testHarness = harness({ unsafeDependencies: () => ['lua'] })
        await expect(
            testHarness.resolver.acquireConversationStart!({
                greeting: 'Synthetic greeting',
                totalMessages: 9,
            }),
        ).rejects.toThrow('Chat parser history projection became stale')
        expect(testHarness.releases()).toBe(1)
    })

    test('binds the production complete context to promoted shared authority without mutating the bounded seed', () => {
        const boundedCharacter = owner(conversation([]))
        const boundedSeed = context(boundedCharacter)
        const completeConversation = conversation(Array.from({ length: 4 }, (_, index) => message(index)))
        const completeCharacter = owner(completeConversation)

        const complete = bindCompleteLiveParserContextAuthority(boundedSeed, {
            character: completeCharacter,
            conversation: completeConversation,
        })

        expect(boundedSeed.parserContext.character).toBe(boundedCharacter)
        expect(boundedCharacter.chats[0].message).toEqual([])
        expect(complete.parserContext.character).toBe(completeCharacter)
        expect(complete.parserContext.database.characters[0]).toBe(completeCharacter)
        expect(complete.parserContext.character.chats[0]).toBe(completeConversation)
        expect(complete.parserContext.database.characters[0].chats[0]).toBe(completeConversation)
        expect(completeConversation.message).toHaveLength(4)
        expect(completeConversation.message.every((_, index) => index in completeConversation.message)).toBe(true)
    })

    test('classifies live-only Lua, display trigger, plugin, and inject dependencies', () => {
        expect(collectLiveChatParserUnsafeDependencies({
            triggers: [
                { type: 'manual', effect: [{ type: 'triggerlua' }] },
                { type: 'display', effect: [] },
            ] as any,
            pluginV2EditDisplay: true,
            regexScripts: [{
                comment: '',
                type: 'editdisplay',
                in: 'match',
                out: '@@inject replacement',
            }],
        })).toEqual(['lua', 'display-trigger', 'plugin-v2', 'inject'])
    })

    test('returns a bounded context with absolute and projected parser indices', async () => {
        const testHarness = harness()

        const result = await testHarness.resolver.resolve({
            row: row(7, message(7)),
            totalMessages: 8,
        })

        expect(result.kind).toBe('bounded')
        if (result.kind !== 'bounded') throw new Error('Expected bounded projection')
        expect(result.chatID).toBe(7)
        expect(result.projectedChatID).toBe(0)
        expect(result.context?.parserContext.historyOffset).toBe(7)
        expect(
            result.context?.parserContext.character.chats[0].message.map((entry) => entry.data),
        ).toEqual(['message-7'])
        expect(testHarness.acquire).not.toHaveBeenCalled()
        expect(testHarness.boundedContextMessageCounts).toEqual([0])
    })

    test('projects the transient tail into CBS history without adding it to the store or viewport', async () => {
        const testHarness = await cachedHarness({ metadataOnly: true })
        const live = { role: 'char', data: '{{lastmessage}} {{previouscharchat}}', chatId: 'stream-message', time: 42 } satisfies Message
        const projection = await testHarness.resolver.resolveTransientTail!({
            message: live, storedTotalMessages: 8, signal: new AbortController().signal, onStale: () => {},
        })
        const parser = projection.context.parserContext
        expect(projection.chatID).toBe(8)
        expect(projection.projectedChatID).toBe(0)
        expect(parser.historyAccess?.length).toBe(9)
        expect(parser.historyAccess?.row(8)).toEqual(live)
        const selected = owner(testHarness.dependencies.captureCurrent()!.conversation)
        expect(nativeDisplayContext(selected, 8, { parserProjection: projection, scriptContext: { ...projection.context, parserContext: { ...parser, displayHistory: openHistory() } } },
            {}, selected, () => 'preset', openHistory)).toMatchObject({ index: 8, transient: live })
        const extended = await parser.prepareHistory!('{{chat::0}}', 8, true)
        expect(extended.all()).toEqual([...testHarness.messages, live])
        expect(testHarness.source.snapshot().totalMessages).toBe(8)
        expect(testHarness.source.snapshot().rowAt(8)).toBeUndefined()
        expect(testHarness.forbiddenHistoryReads()).toBe(0)
    })

    test('overlays Continue on the exact stored tail throughout bounded and complete CBS history', async () => {
        const messages = Array.from({ length: 8 }, (_, index) => message(index))
        messages[7] = { ...messages[7], saying: 'speaker', time: 42, generationInfo: { model: 'original' } }
        const original = structuredClone(messages)
        const h = await cachedHarness({ messages, metadataOnly: true })
        const data = 'message-7 {{lastmessage}} {{previouscharchat}}'
        const expected = { ...original[7], data }
        const request = {
            message: { ...message(7, data), role: 'char' as const }, storedTotalMessages: 8, replaceTail: true,
            signal: new AbortController().signal, onStale: () => {},
        }
        const liveDelivery = { ticket: { epoch: '48', sequence: '31' }, sequence: '9007199254740993', replaceTail: true as const }
        const selected = owner(h.dependencies.captureCurrent()!.conversation)
        const project = async () => ({ ...await h.resolver.resolveTransientTail!(request), liveDelivery })
        const projection = await project()
        const parser = projection.context.parserContext
        expect(projection.messages).toEqual([expected])
        expect(parser.historyAccess?.length).toBe(8)
        expect(parser.historyAccess?.row(7)).toEqual(expected)
        const scriptContext = { ...projection.context, parserContext: { ...parser, displayHistory: openHistory() } }
        expect(nativeDisplayContext(selected, 7, { parserProjection: projection, scriptContext }, { chatRole: 'user' }, selected, () => 'preset', openHistory)).toMatchObject({
            index: 7, chatId: 'message-7', transient: expected, live: liveDelivery, messageTimestamp: 42,
        })
        const extended = await parser.prepareHistory!('{{chat::0}}', 7, true)
        expect(extended.all()).toEqual([...original.slice(0, 7), expected])
        expect(h.messages).toEqual(original)
        expect(h.source.snapshot().rowAt(7)?.message).toEqual(original[7])
        expect(h.forbiddenHistoryReads()).toBe(0)

        const capture = h.dependencies.runtime.captureSelectedConversationAuthority
        h.dependencies.runtime.captureSelectedConversationAuthority = () => ({ ...capture()!, sessionVersion: 1 })
        h.source.applyOptimisticRange(6, 1, [message(6, 'pending edit')])
        const dirty = await project()
        expect(dirty.context.parserContext.historyAccess?.row(6)?.data).toBe('pending edit')
    })

    describe('while the app core reads the messages', () => {
        const passes = [
            ['plain text', 'plain', undefined, 'live'],
            ['CBS over every message', '{{history}}', undefined, 'live'],
            ['CBS of the row itself', 'Hello {{char}}', undefined, 'live'],
            ['a Lua listener', 'plain', 'lua', 'ordered'],
            ['a plugin hook', 'plain', 'plugin-v2', 'ordered'],
            ['a display trigger', 'plain', 'display-trigger', 'ordered'],
            ['@@inject', 'plain', 'inject', 'ordered'],
        ] as const

        test.each(passes)('shows %s without loading the conversation', async (_name, data, dependency, pass) => {
            app.runtime = 'tauri'
            const messages = Array.from({ length: 8 }, (_, index) => message(index, index === 7 ? data : undefined))
            const h = await cachedHarness({ messages, metadataOnly: true, unsafeDependencies: () => dependency ? [dependency] : [] }, 7, 1)
            const signal = new AbortController().signal
            const live = message(8, data)
            const row = await h.resolver.resolve({ row: h.source.snapshot().rowAt(7)!, totalMessages: 8 })
            const greeting = (await h.resolver.acquireConversationStart!({ greeting: data, totalMessages: 8 }))?.projection
            const tail = await h.resolver.resolveTransientTail!({ message: live, storedTotalMessages: 8, signal, onStale() {} })
            const followed = await h.resolver.resolveTransientTail!({ message: live, storedTotalMessages: 8, index: 6, signal, onStale() {} })
            if (row.kind !== 'bounded') throw new Error('Expected a bounded projection')

            expect([row, greeting, tail].map(projection => projection?.context.parserContext.displayHistory?.pass)).toEqual([pass, pass, dependency === 'lua' || dependency === 'plugin-v2' ? 'ordered' : 'detached'])
            // The page holds the row itself, and asks the app core for a text with CBS.
            expect([row, greeting, tail].map(projection => projection?.messages.length)).toEqual([1, 0, 1])
            expect(followed).toMatchObject({ chatID: 6, projectedChatID: 0, totalMessages: 9, messages: [live], followedReply: { replaces: false } })
            expect(tail).not.toHaveProperty('followedReply')
            expect([row, greeting].map(projection => projection?.preparedText?.text)).toEqual(data.includes('{{') ? ['text of 7', 'text of -1'] : [undefined, undefined])
            expect(h.reads).not.toHaveBeenCalled()
            expect(h.acquire).not.toHaveBeenCalled()
            expect(h.forbiddenHistoryReads()).toBe(0)
        })

        test('reads a chat held whole where it is, until the chat is paged out', async () => {
            app.runtime = 'tauri'
            const h = harness({ whole: true })
            const onStale = vi.fn()
            const request = { totalMessages: 8, onStale, signal: new AbortController().signal }
            const row7 = await h.resolver.resolve({ ...request, row: row(7, h.messages[7]) })
            const greeting = (await h.resolver.acquireConversationStart!({ ...request, greeting: 'plain' }))?.projection
            const tail = await h.resolver.resolveTransientTail!({ ...request, message: message(8), storedTotalMessages: 8 })
            if (row7.kind !== 'bounded') throw new Error('Expected a bounded projection')
            const passes = [[row7, 7], [greeting!, -1], [tail, 8]] as const
            const read = ([projection, index]: typeof passes[number], source: string) =>
                projection.context.parserContext.prepareHistory!(source, index, false)

            h.messages[3].data = 'edited in place'
            for (const pass of passes) expect((await read(pass, '{{previouschatlog::3}}')).row(3)?.data).toBe('edited in place')
            expect(h.acquire).not.toHaveBeenCalled()
            expect(onStale).not.toHaveBeenCalled()

            h.pageOut()
            for (const pass of passes) await expect(read(pass, '{{previouschatlog::4}}')).rejects.toMatchObject({ name: 'ChatParserHistoryProjectionStaleError' })
            await vi.waitFor(() => expect(onStale).toHaveBeenCalledTimes(passes.length))
        })

        test('asks for custom HTML once per row', async () => {
            app.runtime = 'tauri'
            const h = await cachedHarness({ metadataOnly: true }, 7, 1)
            h.dependencies.parserSource = () => ({ guiHTML: '<b>{{char}}</b>' })
            const createSeed = h.dependencies.createBoundedContextSeed
            h.dependencies.createBoundedContextSeed = (current) => {
                const seed = createSeed(current)
                Object.assign(seed.parserContext.database, { theme: 'customHTML', guiHTML: '<b>{{char}}</b>' })
                return seed
            }
            const row = await h.resolver.resolve({ row: h.source.snapshot().rowAt(7)!, totalMessages: 8 })
            expect(row).toMatchObject({ kind: 'bounded', preparedLayout: { source: '<b>{{char}}</b>', text: 'markup of 7' } })
            expect(row).not.toHaveProperty('preparedText.text')
            expect(h.acquire).not.toHaveBeenCalled()
        })

        test.each([
            ['{{char}}', false], ['{{messagetime}} {{role}}', false], ['{{getvar::hp}}', false], ['{{previouschatlog::3}}', false],
            ['{{lastmessage}}', true], ['{{previouschatlog::8}}', true], ['{{history}}', true],
        ])('tells whether the custom HTML %s around a running reply can show its text', async (guiHTML, reads) => {
            app.runtime = 'tauri'
            const h = harness({ whole: true })
            h.dependencies.parserSource = () => ({ guiHTML })
            const createSeed = h.dependencies.createBoundedContextSeed
            h.dependencies.createBoundedContextSeed = (current) => {
                const seed = createSeed(current)
                Object.assign(seed.parserContext.database, { theme: 'customHTML', guiHTML })
                return seed
            }
            const tail = await h.resolver.resolveTransientTail!({
                message: message(8), storedTotalMessages: 8, signal: new AbortController().signal, onStale() {},
            })
            // The app core reports what it read of the messages.
            if (guiHTML === '{{history}}') tail.context.parserContext.historyAccess!.dependencies!.all = true
            expect([tail.preparedLayout?.source, tail.layoutReadsReply?.()]).toEqual([guiHTML, reads])
        })

        test('loads the conversation for scripts that run in the page', async () => {
            app.runtime = 'web'
            const h = await cachedHarness({ unsafeDependencies: () => ['lua'] })
            const row = await h.resolver.resolve({ row: h.source.snapshot().rowAt(7)!, totalMessages: 8 })
            expect(row.kind).toBe('complete')
            if (row.kind === 'complete') row.release()
        })
    })

    test('rejects Continue when the delivered ID still exists but is no longer last', async () => {
        const h = await cachedHarness({ metadataOnly: true })
        await expect(h.resolver.resolveTransientTail!({
            message: message(6, 'continued'), storedTotalMessages: 8, replaceTail: true,
            signal: new AbortController().signal, onStale: () => {},
        })).rejects.toMatchObject({ name: 'ChatParserHistoryProjectionStaleError' })
    })

    test('promotes unsafe display parsing and exposes an idempotent complete lease', async () => {
        const testHarness = harness({ unsafeDependencies: () => ['lua'] })

        const promoted = await testHarness.resolver.resolve({
            row: row(7, message(7)),
            totalMessages: 8,
        })

        expect(promoted.kind).toBe('complete')
        if (promoted.kind !== 'complete') throw new Error('Expected complete projection')
        expect(testHarness.acquire).toHaveBeenCalledTimes(1)
        expect(testHarness.boundedContextMessageCounts).toEqual([0])
        expect(testHarness.completeContextMessageCounts).toEqual([8])
        promoted.release()
        promoted.release()
        expect(testHarness.releases()).toBe(1)

        const mounted = await testHarness.resolver.resolve({
            row: row(7, message(7)),
            totalMessages: 8,
        })
        expect(mounted.kind).toBe('complete')
        if (mounted.kind !== 'complete') throw new Error('Expected complete projection')
        expect(testHarness.acquire).toHaveBeenCalledTimes(2)
        mounted.release()
        expect(testHarness.releases()).toBe(2)
    })

    test('releases a promoted lease when the request becomes stale', async () => {
        let current = true
        const testHarness = harness({
            unsafeDependencies: () => ['display-trigger'],
            onAcquire: () => {
                current = false
            },
        })

        await expect(testHarness.resolver.resolve({
            row: row(7, message(7)),
            totalMessages: 8,
            isCurrent: () => current,
        })).rejects.toMatchObject({ name: 'ChatParserHistoryProjectionStaleError' })
        expect(testHarness.releases()).toBe(1)
    })
})
