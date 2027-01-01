import { untrack } from 'svelte'
import isEqual from 'lodash/isEqual'
import {
    ChatParserHistoryProjectionStaleError,
    createChatParserHistoryProjection,
    type BoundedChatParserHistoryProjection,
    type ChatParserCompleteProjectionLease,
    type ChatParserCompleteProjectionReason,
    type ChatParserHistoryProjectionReader,
} from './chatParserHistoryProjection'
import {
    planChatParserHistory,
    type ChatParserUnsafeHistoryDependency,
} from './chatParserHistory'
import { captureResidentCbsHistory, prepareCbsHistory, type CbsHistoryReader } from './prepareCbsHistory'
import { CbsHistoryDependencies, hasCbsHistoryChanges } from './cbsHistoryAccess'
import { forkChatParserContext } from './chatParserContextSeed.svelte'
import { hasCbsSyntax } from './parser/cbsSyntax'
import { openDisplayHistory, type DisplayHistoryStore } from './parser/displayHistory'
import { routesDisplayNatively } from './parser/nativeDisplayRouting'
import type { ConversationViewportRow } from './conversationViewportSource'
import type { CurrentChatMessageTarget } from './chatMessageUi'
import { ConversationRevisionChangedError } from './projectedConversationWindowReader'
import type { ProcessScriptCaptureContext } from './process/scripts'
import { runsRegexAction } from './process/scriptActions'
import type { DisplayReadRecord } from './process/scriptVariableReads'
import type {
    CompleteConversationLease,
    SelectedConversationTarget,
} from './storage/activeWorkingSet.svelte'
import type { NativeGenerationTicket } from './storage/nativeGeneration'
import type { PersistentDataRuntime } from './storage/persistentDataRuntime'
import { RevisionConflictError } from './storage/persistentDataStore'
import { isMetadataOnlySelectedConversation } from './storage/selectedConversationLifecycle'
import type { customscript, Database, Message, triggerscript } from './storage/database.svelte'

export function collectLiveChatParserUnsafeDependencies(input: {
    readonly triggers: readonly triggerscript[]
    readonly pluginV2EditDisplay: boolean
    readonly regexScripts: readonly customscript[]
}): ChatParserUnsafeHistoryDependency[] {
    const dependencies: ChatParserUnsafeHistoryDependency[] = []
    if (input.triggers.some((trigger) => trigger.effect?.[0]?.type === 'triggerlua')) {
        dependencies.push('lua')
    }
    if (input.triggers.some((trigger) => trigger.type === 'display')) {
        dependencies.push('display-trigger')
    }
    if (input.pluginV2EditDisplay) dependencies.push('plugin-v2')
    if (input.regexScripts.some((script) => runsRegexAction(script, 'editdisplay', 'inject'))) dependencies.push('inject')
    if (input.regexScripts.some((script) => runsRegexAction(script, 'editdisplay', 'repeat_back'))) dependencies.push('repeat-back')
    return dependencies
}

export interface LiveChatParserProjectionRequest {
    readonly dependencies?: CbsHistoryDependencies
    readonly row: ConversationViewportRow
    readonly totalMessages: number
    readonly signal?: AbortSignal
    readonly isCurrent?: () => boolean
    readonly onStale?: () => void
}

export interface LiveChatParserConversationStartRequest {
    readonly dependencies?: CbsHistoryDependencies
    readonly greeting: string
    readonly totalMessages: number
    readonly signal?: AbortSignal
    readonly isCurrent?: () => boolean
    readonly onStale?: () => void
}

export interface LiveChatParserTransientTailRequest {
    readonly message: Message
    readonly storedTotalMessages: number
    /** Where the reply stands. Without it the reply is the last message. */
    readonly index?: number
    readonly replaceTail?: boolean
    readonly signal: AbortSignal
    readonly onStale: () => void
}

/** A text whose CBS ran already, for the page to show in place of `source`. */
export interface PreparedDisplaySource {
    readonly source: string
    readonly text: string
    readonly reads: DisplayReadRecord
    /** Nothing ran the CBS, and `text` is the source. */
    readonly failed?: true
}

export type BoundedLiveChatParserProjection = BoundedChatParserHistoryProjection & {
    /** Set where the CBS of the row's text needs messages the page does not have. */
    readonly preparedText?: PreparedDisplaySource
    /** The same for the custom HTML around the row. */
    readonly preparedLayout?: PreparedDisplaySource
    /** Whether that HTML can show the text of the running reply it is around. */
    readonly layoutReadsReply?: () => boolean
    readonly liveDelivery?: {
        readonly ticket: NativeGenerationTicket
        readonly sequence: string
        readonly replaceTail?: true
    }
    /** Set for a running reply that stored messages follow. It is displayed as an unsaved message at its place. */
    readonly followedReply?: { readonly replaces: boolean }
}

export interface CompleteLiveChatParserProjection {
    readonly kind: 'complete'
    readonly characterId: string
    readonly conversationId: string
    readonly revision: number
    readonly totalMessages: number
    readonly chatID: number
    readonly projectedChatID: number
    readonly historyOffset: 0
    readonly reasons: readonly ChatParserCompleteProjectionReason[]
    release(): void
}

export type LiveChatParserProjection =
    | BoundedLiveChatParserProjection
    | CompleteLiveChatParserProjection

export interface LiveChatParserProjectionResolver {
    resolve(input: LiveChatParserProjectionRequest): Promise<LiveChatParserProjection>
    resolveTransientTail?(input: LiveChatParserTransientTailRequest): Promise<BoundedLiveChatParserProjection>
    acquireConversationStart?(
        input: LiveChatParserConversationStartRequest,
    ): Promise<{ projection?: BoundedLiveChatParserProjection; release(): void } | null>
}

type LiveParserRuntime = DisplayHistoryStore & Pick<
    PersistentDataRuntime,
    | 'store'
    | 'captureSelectedConversationTarget'
    | 'acquireCompleteConversation'
> & Partial<Pick<PersistentDataRuntime, 'getActiveConversationViewportSource' | 'subscribeActiveConversationViewportSource'>>

export interface SelectedConversationLiveParserProjectionDependencies {
    readonly runtime: LiveParserRuntime
    readonly maxProjectionMessages: number
    captureCurrent(): CurrentChatMessageTarget | null
    createBoundedContextSeed(current: CurrentChatMessageTarget): ProcessScriptCaptureContext
    createCompleteContext(current: CurrentChatMessageTarget): ProcessScriptCaptureContext
    parserSource(current: CurrentChatMessageTarget): unknown
    parserIndirections?(current: CurrentChatMessageTarget): Readonly<Record<string, unknown>>
    unsafeDependencies(
        current: CurrentChatMessageTarget,
    ): readonly ChatParserUnsafeHistoryDependency[]
}

export function bindCompleteLiveParserContextAuthority(
    context: ProcessScriptCaptureContext,
    current: CurrentChatMessageTarget,
): ProcessScriptCaptureContext {
    const characters = [...context.parserContext.database.characters]
    characters[context.parserContext.selectedCharID] = current.character
    return {
        ...context,
        parserContext: {
            ...context.parserContext,
            database: {
                ...context.parserContext.database,
                characters,
            },
            character: current.character,
        },
    }
}

/** Runs the CBS of the row's text and of the custom HTML around it, so that the row shows both from its first frame. */
export async function prepareNativeSources(
    projection: BoundedLiveChatParserProjection, text: string | undefined, signal?: AbortSignal,
): Promise<BoundedLiveChatParserProjection> {
    const { theme, guiHTML } = projection.context.parserContext.database
    const prepare = async (source: string | undefined, markup: boolean) => {
        if (!source || !hasCbsSyntax(source)) return
        const { prepareNativeDisplaySource } = await import('./parser/parser.svelte')
        return prepareNativeDisplaySource(projection, source, markup, signal)
    }
    const [preparedText, preparedLayout] = await Promise.all([
        prepare(text, false), prepare(theme === 'customHTML' ? guiHTML : undefined, true),
    ])
    return preparedText || preparedLayout ? { ...projection, preparedText, preparedLayout } : projection
}

export function createSelectedConversationLiveParserProjectionResolver(
    dependencies: SelectedConversationLiveParserProjectionDependencies,
): LiveChatParserProjectionResolver {
    async function prepareTransientTail(
        target: SelectedConversationTarget,
        { message, storedTotalMessages, index, replaceTail, signal, onStale }: LiveChatParserTransientTailRequest,
        { revisionAdvanced, pageFollows }: ReturnType<typeof captureRevisionAdvance>,
    ): Promise<BoundedLiveChatParserProjection> {
        const current = captureExactCurrent(dependencies, target)
        const wholeMessages = createWholeMessageReader(dependencies, target)
        const source = dependencies.runtime.getActiveConversationViewportSource?.()
        const snapshot = source?.snapshot()
        const totalMessages = replaceTail ? storedTotalMessages : storedTotalMessages + 1
        const chatID = index ?? totalMessages - 1
        // Only the app core reads the other messages then. Stored places do not count the reply.
        const followed = chatID < totalMessages - 1
        const storedTail = (latest: typeof snapshot) => {
            const tail = latest ? latest.rowAt(chatID)?.message : wholeMessages()[chatID]
            if (!message.chatId || tail?.chatId !== message.chatId) throw new ChatParserHistoryProjectionStaleError()
            return tail
        }
        const projectedMessage = replaceTail ? { ...storedTail(snapshot), data: message.data } : { ...message }
        const historyDependencies = new CbsHistoryDependencies()
        const checkCurrent = () => {
            signal.throwIfAborted()
            const latest = source?.snapshot()
            if (replaceTail) storedTail(latest)
            if (
                (latest?.totalMessages ?? wholeMessages().length) !== storedTotalMessages ||
                dependencies.runtime.getActiveConversationViewportSource?.() !== source ||
                latest?.version !== snapshot?.version ||
                (latest && hasCbsHistoryChanges(latest, snapshot?.historyVersion, historyDependencies))
            ) throw new ChatParserHistoryProjectionStaleError()
            captureExactCurrent(dependencies, target)
        }
        const windowReader = source?.captureProjectedReader?.(dependencies.runtime.store) ?? dependencies.runtime.store
        const reader: CbsHistoryReader = {
            revision: target.storeRevision,
            readResidentMessage: (index) => index === chatID ? projectedMessage
                : snapshot ? snapshot.rowAt(index)?.message : wholeMessages()[index],
            readConversationWindow: async (query) => {
                const result = await windowReader.readConversationWindow(query)
                return result ? { ...result, value: { ...result.value, totalMessages,
                    hasMoreAfter: result.value.endIndex < totalMessages } } : null
            },
        }
        const parserIndirections = dependencies.parserIndirections?.(current)
        const unsafeDependencies = dependencies.unsafeDependencies(current)
        const context = forkChatParserContext(dependencies.createBoundedContextSeed(current))
        const native = routesDisplayNatively('')
        const needed = planChatParserHistory({
            source: [projectedMessage, dependencies.parserSource(current)],
            indirections: parserIndirections,
            unsafeDependencies,
        })
        const plan = native ? { ...needed, requiresFullHistory: false, ...(followed && { absoluteMessageIndices: [], requirements: [] }) } : needed
        const prepare = (plan: ReturnType<typeof planChatParserHistory>, index: number) => prepareCbsHistory({
            dependencies: historyDependencies,
            characterId: target.characterId,
            conversationId: target.conversationId,
            totalMessages,
            chatID: index,
            plan,
            reader,
            signal,
            assertCurrent: checkCurrent,
        })
        checkCurrent()
        context.transientReply = true
        const history = await prepare(plan, chatID)
        checkCurrent()
        const historyOffset = plan.requiresFullHistory ? 0 : chatID
        const messages = plan.requiresFullHistory ? [...history.all().slice(0, -1), projectedMessage] : [projectedMessage]
        const parser = context.parserContext
        const character = parser.character
        character.chats[character.chatPage].message = messages
        parser.database.characters[parser.selectedCharID] = character
        parser.historyOffset = historyOffset
        parser.historyAccess = history
        if (!followed) parser.prepareHistory = async (value, index, complete) => {
            try {
                return await prepare(planChatParserHistory({
                    source: value,
                    indirections: parserIndirections,
                    unsafeDependencies: complete ? ['regex-reparse'] : [],
                }), index)
            } catch (error) {
                await pageFollows(error)
                if (!signal.aborted && (revisionAdvanced() || error instanceof ChatParserHistoryProjectionStaleError)) queueMicrotask(onStale)
                throw error
            }
        }
        const projection: BoundedLiveChatParserProjection = {
            kind: 'bounded', characterId: target.characterId, conversationId: target.conversationId,
            revision: target.storeRevision, totalMessages, chatID, projectedChatID: chatID - historyOffset,
            historyOffset, messages, context, ...(followed && { followedReply: { replaces: !!replaceTail } }),
        }
        if (!native) return projection
        // Listeners run on each text of the reply, and what they write to the chat variables stays.
        const listens = unsafeDependencies.some((dependency) => dependency === 'lua' || dependency === 'plugin-v2')
        parser.displayHistory = openDisplayHistory(dependencies.runtime, target.characterId, target.conversationId, {
            pass: listens ? 'ordered' : 'detached', dependencies: historyDependencies, snapshot: () => source?.snapshot(), onStale,
        })
        const prepared = await prepareNativeSources(projection, undefined, signal)
        checkCurrent()
        const layout = prepared.preparedLayout?.source
        return layout === undefined ? prepared : { ...prepared, layoutReadsReply: () => {
            if (!historyDependencies.affectedBy([{ start: chatID, end: chatID + 1, countChanged: false }])) return false
            // The other CBS that read this row take its role or its time.
            const read = planChatParserHistory({ source: layout, indirections: parserIndirections })
            return read.requiresFullHistory || read.requirements.includes('tail') || read.absoluteMessageIndices.includes(chatID)
        } }
    }

    return {
        async resolveTransientTail(input) {
            for (;;) {
                input.signal.throwIfAborted()
                const target = dependencies.runtime.captureSelectedConversationTarget()
                if (!target) throw new ChatParserHistoryProjectionStaleError()
                const page = captureRevisionAdvance(dependencies.runtime, target, input.signal, input.onStale)
                try {
                    return await prepareTransientTail(target, input, page)
                } catch (error) {
                    await page.pageFollows(error)
                    // A save during the preparation, such as one of the chat variables, must not leave this text out.
                    if (!(error instanceof ChatParserHistoryProjectionStaleError || error instanceof ConversationRevisionChangedError)
                        || !page.revisionAdvanced()) throw error
                }
            }
        },
        async acquireConversationStart(input) {
            assertConversationStartCurrent(input)
            const target = dependencies.runtime.captureSelectedConversationTarget()
            if (!target) throw new ChatParserHistoryProjectionStaleError()
            const current = captureExactCurrent(dependencies, target)
            const unsafeDependencies = dependencies.unsafeDependencies(current)
            const needed = planChatParserHistory({
                source: [input.greeting, dependencies.parserSource(current)],
                indirections: dependencies.parserIndirections?.(current),
                unsafeDependencies,
            })
            const native = routesDisplayNatively('')
            const classification = native ? { ...needed, requiresFullHistory: false } : needed
            if (!classification.requiresFullHistory) {
                const context = forkChatParserContext(dependencies.createBoundedContextSeed(current))
                const wholeMessages = createWholeMessageReader(dependencies, target)
                const authority = dependencies.runtime.captureSelectedConversationAuthority()
                const source = dependencies.runtime.getActiveConversationViewportSource?.()
                const version = source?.snapshot().version
                const historyVersion = source?.snapshot().historyVersion
                const historyDependencies = input.dependencies ?? new CbsHistoryDependencies()
                const historyChanged = () => !!source && hasCbsHistoryChanges(source.snapshot(), historyVersion, historyDependencies)
                const { revisionAdvanced, pageFollows } = captureRevisionAdvance(dependencies.runtime, target, input.signal, () => input.onStale?.())
                const assertCurrent = () => {
                    assertConversationStartCurrent(input)
                    captureExactCurrent(dependencies, target)
                    if (source?.snapshot().version !== version || historyChanged()) throw new ChatParserHistoryProjectionStaleError()
                }
                const windowReader = source?.captureProjectedReader?.(dependencies.runtime.store) ?? dependencies.runtime.store
                const reader: CbsHistoryReader = { revision: target.storeRevision,
                    readResidentMessage: (index) => source?.snapshot().rowAt(index)?.message,
                    readConversationWindow: async (query) => {
                        const result = await windowReader.readConversationWindow(query)
                        return result ? { ...result, value: { ...result.value, totalMessages: input.totalMessages,
                            hasMoreAfter: result.value.endIndex < input.totalMessages } } : null
                    } }
                try {
                    const historyAccess = authority ? await prepareCbsHistory({
                        dependencies: historyDependencies,
                        characterId: target.characterId, conversationId: target.conversationId,
                        totalMessages: input.totalMessages, chatID: -1, plan: classification,
                        signal: input.signal, assertCurrent, reader,
                    }) : captureResidentCbsHistory(wholeMessages(), classification, -1, historyDependencies)
                    assertCurrent()
                    context.parserContext.historyAccess = historyAccess
                } catch (error) {
                    await pageFollows(error)
                    if (!input.signal?.aborted && input.isCurrent?.() !== false && (historyChanged() || revisionAdvanced())) input.onStale?.()
                    throw error
                }
                context.parserContext.prepareHistory = async (text, chatID, complete) => {
                    try {
                        assertCurrent()
                        const plan = planChatParserHistory({ source: text,
                            indirections: dependencies.parserIndirections?.(captureExactCurrent(dependencies, target)),
                            unsafeDependencies: complete ? ['regex-reparse'] : [] })
                        return authority ? await prepareCbsHistory({
                            dependencies: historyDependencies,
                            characterId: target.characterId, conversationId: target.conversationId,
                            totalMessages: input.totalMessages, chatID, plan, signal: input.signal, assertCurrent, reader,
                        }) : captureResidentCbsHistory(wholeMessages(), plan, chatID, historyDependencies)
                    } catch (error) {
                        // A later pass can depend on a row that changed before it was read,
                        // which greeting refreshes skipped, and a storage-only commit advances
                        // the revision without changing a row, so the greeting has to prepare
                        // again. Notify after this parse call stack, which may be inside a derived.
                        await pageFollows(error)
                        const requested = () => !input.signal?.aborted && input.isCurrent?.() !== false
                        if (requested() && (historyChanged() || revisionAdvanced() || error instanceof ChatParserHistoryProjectionStaleError)) queueMicrotask(() => {
                            if (requested()) input.onStale?.()
                        })
                        throw error
                    }
                }
                const projection: BoundedLiveChatParserProjection = {
                    kind: 'bounded', characterId: target.characterId, conversationId: target.conversationId,
                    revision: target.storeRevision, totalMessages: input.totalMessages,
                    chatID: -1, projectedChatID: -1, historyOffset: 0, messages: [], context,
                }
                if (!native) return { projection, release() {} }
                context.parserContext.displayHistory = openDisplayHistory(dependencies.runtime, target.characterId, target.conversationId, {
                    pass: unsafeDependencies.length ? 'ordered' : 'live', dependencies: historyDependencies,
                    snapshot: () => source?.snapshot(), onStale: input.onStale,
                })
                const prepared = await prepareNativeSources(projection, input.greeting, input.signal)
                assertConversationStartCurrent(input)
                return { projection: prepared, release() {} }
            }

            // A greeting is not a persisted message row, including in an empty
            // conversation. Its live scripts still need the same owned history
            // as ordinary rows, for the entire asynchronous component lifetime.
            const lease = await dependencies.runtime.acquireCompleteConversation(
                'live-chat-greeting',
                target,
            )
            try {
                assertConversationStartCurrent(input)
                // Promotion can flush pending data and retarget the same
                // conversation to a newer store revision. The acquired lease
                // owns that revision; navigation must still match the request.
                if (
                    target.characterId !== lease.target.characterId ||
                    target.conversationId !== lease.target.conversationId ||
                    target.navigationGeneration !== lease.target.navigationGeneration
                )
                    throw new ChatParserHistoryProjectionStaleError()
                captureExactCurrent(dependencies, lease.target, lease)
                if (lease.session.totalMessages !== input.totalMessages) {
                    throw new ChatParserHistoryProjectionStaleError()
                }
                return { release: idempotentRelease(lease) }
            } catch (error) {
                lease.release()
                throw error
            }
        },
        async resolve(input): Promise<LiveChatParserProjection> {
            input = { ...input, dependencies: input.dependencies ?? new CbsHistoryDependencies() }
            input.dependencies!.range(input.row.absoluteIndex, input.row.absoluteIndex + 1)
            assertRequestCurrent(input)
            const target = dependencies.runtime.captureSelectedConversationTarget()
            if (!target) throw new ChatParserHistoryProjectionStaleError()
            const current = captureExactCurrent(dependencies, target)
            const authority = dependencies.runtime.captureSelectedConversationAuthority()
            const unsafeDependencies = dependencies.unsafeDependencies(current)
            const native = routesDisplayNatively('')

            if (!authority && !native) {
                const lease = await acquireExactCompleteLease(dependencies, target, input)
                return completeResultFromLease(lease, input, [])
            }
            const wholeMessages = authority ? null : createWholeMessageReader(dependencies, target)
            if (wholeMessages ? wholeMessages().length !== input.totalMessages : (
                authority!.characterId !== target.characterId
                || authority!.conversationId !== target.conversationId
                || authority!.storeRevision !== target.storeRevision
                || authority!.totalMessages !== input.totalMessages
            )) throw new ChatParserHistoryProjectionStaleError()

            const source = dependencies.runtime.getActiveConversationViewportSource?.()
            const windowReader = source?.captureProjectedReader?.(dependencies.runtime.store) ?? dependencies.runtime.store
            const { revisionAdvanced, pageFollows } = captureRevisionAdvance(dependencies.runtime, target, input.signal, () => input.onStale?.())
            let resident = captureResidentParserRows(dependencies, target, input)
            try {
                const projection = await createChatParserHistoryProjection({
                    dependencies: input.dependencies,
                    nativeHistory: native,
                    characterId: target.characterId,
                    conversationId: target.conversationId,
                    revision: target.storeRevision,
                    totalMessages: input.totalMessages,
                    currentAbsoluteIndex: input.row.absoluteIndex,
                    maxProjectionMessages: dependencies.maxProjectionMessages,
                    parserSource: dependencies.parserSource(current),
                    parserIndirections: dependencies.parserIndirections?.(current),
                    unsafeDependencies,
                    contextSeed: dependencies.createBoundedContextSeed(current),
                    reader: {
                        revision: target.storeRevision,
                        readRoleWindow: dependencies.runtime.store.messageMetadataReadMode === 'projected'
                            && authority?.sessionVersion === authority?.persistedSessionVersion
                            ? (query) => windowReader.readConversationMessageMetadataWindow!(query) : undefined,
                        readResidentMessage: wholeMessages ? (index) => wholeMessages()[index]
                            : resident ? (index) => resident?.readMessage(index) : undefined,
                        readConversationWindow: async (query) => {
                            const result = await windowReader.readConversationWindow(query)
                            return result ? { ...result, value: { ...result.value, totalMessages: input.totalMessages,
                                hasMoreAfter: result.value.endIndex < input.totalMessages } } : null
                        },
                    },
                    signal: input.signal,
                    isCurrent: () => requestMatchesSelection(dependencies, target, input)
                        && (resident?.isCurrent() ?? true)
                        && !(wholeMessages && isPagedOut(dependencies)),
                    acquireCompleteProjection: async () => {
                        resident?.release()
                        resident = null
                        const lease = await acquireExactCompleteLease(dependencies, target, input)
                        let context: ProcessScriptCaptureContext
                        try {
                            context = dependencies.createCompleteContext(
                                captureExactCurrent(dependencies, target, lease),
                            )
                        } catch (error) {
                            lease.release()
                            throw error
                        }
                        return completeProjectionLease(lease, context, input.totalMessages)
                    },
                })
                if (projection.kind === 'complete') {
                    return completeResultFromLease(
                        projection.lease,
                        input,
                        projection.reasons,
                    )
                }
                if (resident && !resident.isCurrent()) throw new ChatParserHistoryProjectionStaleError()
                if (!isEqual(
                    projection.messages[projection.projectedChatID],
                    input.row.message,
                )) throw new ChatParserHistoryProjectionStaleError()
                const historyChanged = resident?.historyChanged
                const prepareHistory = projection.context.parserContext.prepareHistory
                if (prepareHistory) projection.context.parserContext.prepareHistory = async (text, chatID, complete) => {
                    try {
                        return await prepareHistory(text, chatID, complete)
                    } catch (error) {
                        // A later pass can depend on a row that changed after the resident
                        // rows were captured, which row refreshes skipped, and a storage-only
                        // commit advances the revision without changing a row, so the row has
                        // to prepare again. The owner's own check also fails when its baseline
                        // predates the edit, so only cancellation stops the notification.
                        // Being past an await, this already runs outside the parse call
                        // stack, which may be inside a derived.
                        await pageFollows(error)
                        if (!input.signal?.aborted && (historyChanged?.() || revisionAdvanced() || error instanceof ChatParserHistoryProjectionStaleError)) input.onStale?.()
                        throw error
                    }
                }
                if (!native) return projection
                projection.context.parserContext.displayHistory = openDisplayHistory(dependencies.runtime, target.characterId, target.conversationId, {
                    pass: unsafeDependencies.length ? 'ordered' : 'live', dependencies: input.dependencies,
                    snapshot: () => source?.snapshot(), onStale: input.onStale,
                })
                const prepared = await prepareNativeSources(projection, input.row.message.data, input.signal)
                assertRequestCurrent(input)
                return prepared
            } catch (error) {
                resident?.release()
                resident = null
                await pageFollows(error)
                if (!input.signal?.aborted && revisionAdvanced()) {
                    input.onStale?.()
                    if (error instanceof DOMException && error.name === 'AbortError') throw new ChatParserHistoryProjectionStaleError()
                }
                throw error
            } finally {
                resident?.release()
            }
        },
    }
}

/** How long failed reads wait for the page to adopt the revision that the store already has. */
const PAGE_REVISION_WAIT_MS = 5_000
/** Rows are prepared one after another, so the ones that meet the same revision of the page share one limit. */
const pageRevisionWaits = new WeakMap<object, { revision: number; until: number }>()

/**
 * Tells whether the page has moved past the revision that a projection reads.
 *
 * A commit reaches the store before the page, and a read in between fails. A projection prepared again
 * at once would fail the same way, so `pageFollows` waits for the page first. Leaving the conversation
 * aborts the wait. It gives up after a limit. `prepareAgain` runs if the page follows after that, or at
 * once when a complete load of the conversation replaced the source.
 */
export function captureRevisionAdvance(
    runtime: Pick<LiveParserRuntime, 'captureSelectedConversationTarget' | 'getActiveConversationViewportSource' | 'subscribeActiveConversationViewportSource'>,
    target: SelectedConversationTarget,
    signal: AbortSignal | undefined,
    prepareAgain: () => void,
): { revisionAdvanced(): boolean; pageFollows(error: unknown): Promise<void> } {
    const source = runtime.getActiveConversationViewportSource?.()
    const sourceToken = source?.snapshot().sourceToken
    const openTarget = () => {
        const current = runtime.captureSelectedConversationTarget()
        return current?.characterId === target.characterId && current.conversationId === target.conversationId
            && current.navigationGeneration === target.navigationGeneration ? current : null
    }
    const sourceReplaced = () => !!openTarget() && runtime.getActiveConversationViewportSource?.() !== source
    const revisionAdvanced = () => !!source && runtime.getActiveConversationViewportSource?.() === source
        && source.snapshot().sourceToken === sourceToken
        && (openTarget()?.storeRevision ?? target.storeRevision) > target.storeRevision
    let wait: Promise<void> | undefined
    const waitForPage = (source: object) => new Promise<void>((resolve) => {
        let shared = pageRevisionWaits.get(source)
        if (shared?.revision !== target.storeRevision) {
            shared = { revision: target.storeRevision, until: performance.now() + PAGE_REVISION_WAIT_MS }
            pageRevisionWaits.set(source, shared)
        }
        let late = false
        const end = () => {
            clearTimeout(limit)
            unsubscribe?.()
            signal?.removeEventListener('abort', end)
            resolve()
        }
        const limit = setTimeout(() => {
            late = true
            // Without a signal nothing would end the subscription.
            if (signal) resolve()
            else end()
        }, Math.max(0, shared.until - performance.now()))
        const follow = () => {
            const replaced = sourceReplaced()
            if (!replaced && !revisionAdvanced()) return
            // Before the read fails, so that its owner has given up the pass by then.
            if (late || replaced) queueMicrotask(() => { if (!signal?.aborted) prepareAgain() })
            end()
        }
        const unsubscribe = runtime.subscribeActiveConversationViewportSource?.(follow)
        signal?.addEventListener('abort', end, { once: true })
        follow()
    })
    return {
        revisionAdvanced,
        async pageFollows(error) {
            if (!(error instanceof ConversationRevisionChangedError || error instanceof RevisionConflictError)) return
            if (!source || !runtime.subscribeActiveConversationViewportSource || signal?.aborted || revisionAdvanced()) return
            await (wait ??= waitForPage(source))
        },
    }
}

function captureResidentParserRows(
    dependencies: SelectedConversationLiveParserProjectionDependencies,
    target: SelectedConversationTarget,
    input: LiveChatParserProjectionRequest,
): {
    readMessage: NonNullable<ChatParserHistoryProjectionReader['readResidentMessage']>
    isCurrent(): boolean
    historyChanged(): boolean
    release(): void
} | null {
    const source = dependencies.runtime.getActiveConversationViewportSource?.()
    const authority = dependencies.runtime.captureSelectedConversationAuthority()
    if (!source || !authority) return null
    const snapshot = source.snapshot()
    const currentRow = snapshot.rowAt(input.row.absoluteIndex)
    if (
        snapshot.storeRevision !== target.storeRevision
        || snapshot.totalMessages !== input.totalMessages
        || currentRow?.key !== input.row.key
        || currentRow.sourceVersion !== input.row.sourceVersion
        || !isEqual(currentRow.message, input.row.message)
    ) return null

    const isCurrent = () => {
        const currentAuthority = dependencies.runtime.captureSelectedConversationAuthority()
        const currentSource = dependencies.runtime.getActiveConversationViewportSource?.()
        const currentSnapshot = currentSource?.snapshot()
        return requestMatchesSelection(dependencies, target, input)
            && currentAuthority?.characterId === authority.characterId
            && currentAuthority?.conversationId === authority.conversationId
            && currentAuthority?.sessionToken === authority.sessionToken
            && (currentAuthority?.sessionVersion === authority.sessionVersion || currentSnapshot?.historyVersion !== snapshot.historyVersion)
            && currentAuthority?.storeRevision === authority.storeRevision
            && currentSource === source
            && currentSnapshot?.sourceToken === snapshot.sourceToken
            && currentSnapshot?.version === snapshot.version
            && currentSnapshot?.storeRevision === snapshot.storeRevision
            && !hasCbsHistoryChanges(currentSnapshot, snapshot.historyVersion, input.dependencies!)
    }
    const pin = source.acquireRangePin(
        Math.max(0, input.row.absoluteIndex - dependencies.maxProjectionMessages + 1),
        Math.min(input.totalMessages, input.row.absoluteIndex + dependencies.maxProjectionMessages),
        'viewport',
    )
    const rows = source.captureResidentRows
        ? new Map(source.captureResidentRows().map((row) => [row.absoluteIndex, row])) : undefined
    return {
        isCurrent,
        historyChanged: () => dependencies.runtime.getActiveConversationViewportSource?.() === source
            && hasCbsHistoryChanges(source.snapshot(), snapshot.historyVersion, input.dependencies!),
        readMessage: (index) => {
            if (!isCurrent()) throw new ChatParserHistoryProjectionStaleError()
            const row = rows ? rows.get(index) : snapshot.rowAt(index)
            if (
                !row || row.absoluteIndex !== index || row.key !== snapshot.keyAt(index)
                || row.sourceVersion !== snapshot.version
            ) return undefined
            return row.message
        },
        release: () => pin.release(),
    }
}

async function acquireExactCompleteLease(
    dependencies: SelectedConversationLiveParserProjectionDependencies,
    target: SelectedConversationTarget,
    input: LiveChatParserProjectionRequest,
): Promise<CompleteConversationLease> {
    const lease = await dependencies.runtime.acquireCompleteConversation(
        'live-chat-parser',
        target,
    )
    try {
        assertRequestCurrent(input)
        const current = captureExactCurrent(dependencies, target, lease)
        if (lease.session.totalMessages !== input.totalMessages) {
            throw new ChatParserHistoryProjectionStaleError()
        }
        const currentMessage = lease.session.readMessage(
            lease.session.locate(input.row.absoluteIndex),
        )
        if (!isEqual(currentMessage, input.row.message)) {
            throw new ChatParserHistoryProjectionStaleError()
        }
        void current
        return lease
    } catch (error) {
        lease.release()
        throw error
    }
}

function captureExactCurrent(
    dependencies: SelectedConversationLiveParserProjectionDependencies,
    target: SelectedConversationTarget,
    lease?: CompleteConversationLease,
): CurrentChatMessageTarget {
    const recaptured = dependencies.runtime.captureSelectedConversationTarget()
    const current = dependencies.captureCurrent()
    if (
        !recaptured
        || !current
        || !matchesSelection(target, recaptured)
        || (lease && !matchesSelection(target, lease.target))
        || current.character.chaId !== target.characterId
        || current.conversation.id !== target.conversationId
        || current.character.chats[current.character.chatPage] !== current.conversation
        || (lease && !lease.session.matchesConversation(target.characterId, current.conversation))
    ) throw new ChatParserHistoryProjectionStaleError()
    return current
}

function isPagedOut(dependencies: SelectedConversationLiveParserProjectionDependencies): boolean {
    const current = untrack(() => dependencies.captureCurrent())
    return !!current && isMetadataOnlySelectedConversation(current.conversation)
}

/**
 * Reads the messages of a chat that the page holds whole. A mounted row keeps the functions it was prepared with after
 * its chat was paged out, so they look the chat up each time instead of keeping every message with them.
 */
function createWholeMessageReader(
    dependencies: SelectedConversationLiveParserProjectionDependencies,
    target: SelectedConversationTarget,
): () => readonly Message[] {
    return () => {
        const { conversation } = untrack(() => captureExactCurrent(dependencies, target))
        if (isMetadataOnlySelectedConversation(conversation)) throw new ChatParserHistoryProjectionStaleError()
        return conversation.message
    }
}

function completeProjectionLease(
    lease: CompleteConversationLease,
    context: ProcessScriptCaptureContext,
    totalMessages: number,
): ChatParserCompleteProjectionLease {
    return {
        characterId: lease.target.characterId,
        conversationId: lease.target.conversationId,
        revision: lease.target.storeRevision,
        totalMessages,
        context,
        release: idempotentRelease(lease),
    }
}

function completeResultFromLease(
    lease: CompleteConversationLease | ChatParserCompleteProjectionLease,
    input: LiveChatParserProjectionRequest,
    reasons: readonly ChatParserCompleteProjectionReason[],
): CompleteLiveChatParserProjection {
    const release = idempotentRelease(lease)
    const identity = 'target' in lease
        ? {
            characterId: lease.target.characterId,
            conversationId: lease.target.conversationId,
            revision: lease.target.storeRevision,
        }
        : {
            characterId: lease.characterId,
            conversationId: lease.conversationId,
            revision: lease.revision,
        }
    return {
        kind: 'complete',
        ...identity,
        totalMessages: input.totalMessages,
        chatID: input.row.absoluteIndex,
        projectedChatID: input.row.absoluteIndex,
        historyOffset: 0,
        reasons,
        release,
    }
}

function requestMatchesSelection(
    dependencies: SelectedConversationLiveParserProjectionDependencies,
    target: SelectedConversationTarget,
    input: LiveChatParserProjectionRequest,
): boolean {
    if (input.signal?.aborted || input.isCurrent?.() === false) return false
    const recaptured = dependencies.runtime.captureSelectedConversationTarget()
    return recaptured !== null && matchesSelection(target, recaptured)
}

function assertRequestCurrent(input: LiveChatParserProjectionRequest): void {
    if (input.signal?.aborted) {
        throw new DOMException('Live chat parser projection was cancelled', 'AbortError')
    }
    if (input.isCurrent?.() === false) throw new ChatParserHistoryProjectionStaleError()
    if (
        !Number.isSafeInteger(input.totalMessages)
        || input.totalMessages <= 0
        || input.row.absoluteIndex < 0
        || input.row.absoluteIndex >= input.totalMessages
    ) throw new RangeError('Live chat parser projection row is out of range')
}

function assertConversationStartCurrent(input: LiveChatParserConversationStartRequest): void {
    if (input.signal?.aborted) {
        throw new DOMException('Live greeting parser was cancelled', 'AbortError')
    }
    if (input.isCurrent?.() === false) throw new ChatParserHistoryProjectionStaleError()
    if (!Number.isSafeInteger(input.totalMessages) || input.totalMessages < 0) {
        throw new RangeError('Live greeting parser message count must be nonnegative')
    }
}

function matchesSelection(
    left: SelectedConversationTarget,
    right: SelectedConversationTarget,
): boolean {
    return left.characterId === right.characterId
        && left.conversationId === right.conversationId
        && left.navigationGeneration === right.navigationGeneration
        && left.storeRevision === right.storeRevision
}

function idempotentRelease(lease: { release(): void | Promise<void> }): () => void {
    let released = false
    return () => {
        if (released) return
        released = true
        void lease.release()
    }
}
