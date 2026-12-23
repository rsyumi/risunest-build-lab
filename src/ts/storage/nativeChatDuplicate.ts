import { invoke } from '@tauri-apps/api/core'
import { hasCommittedWorkingSetContinuation, registerCommittedWorkingSetContinuation } from './committedWorkingSetContinuation'
import { getPersistentDataRuntime } from './persistentDataRuntime.svelte'
import { readCurrentRevision } from './persistentDataStore'
import { PersistentMutationFencedError } from './saveCoordinator'

type DuplicateChatResult =
    | { kind: 'committed'; revision: number }
    | { kind: 'stale'; revision: number }
    | { kind: 'missing' }

function storeFault(error: unknown): { code?: string; actual?: number; message?: string } {
    if (typeof error === 'string') {
        try { error = JSON.parse(error) } catch { return {} }
    }
    return error && typeof error === 'object' ? error : {}
}

export async function duplicateNativeChat(
    characterId: string,
    conversationId: string,
    selectedConversationId: string | undefined,
    isSelectionCurrent: () => boolean,
    openCopy: (id: string) => Promise<boolean>,
): Promise<boolean> {
    const runtime = getPersistentDataRuntime()
    const originNavigation = runtime.getNavigationGeneration()
    const originAuthority = runtime.getStorageAuthorityEpoch()
    const selectionAt = (generation: number) => runtime.getNavigationGeneration() === generation && isSelectionCurrent()
    const isOriginCurrent = () => selectionAt(originNavigation) && runtime.getStorageAuthorityEpoch() === originAuthority

    const expectedLibraryIdentity = await runtime.store.readLibraryIdentity?.()
    if (!expectedLibraryIdentity || !isOriginCurrent()) return false
    const token = await runtime.capturePersistentMutationToken('duplicate-chat')
    if (!isOriginCurrent()) return false
    const args = {
        characterId, conversationId, expectedLibraryIdentity,
        expectedRevision: token.revision, requestId: crypto.randomUUID(),
    }
    const fence = await runtime.acquireDestructiveReplacementFence(token)
    let retainFence = false
    let submitted = false
    let installedAuthority: number | undefined
    // Installing the committed working set invalidates the previous navigation once.
    const canOpen = () => selectionAt(originNavigation + 1)
    const canResumeCopy = () => selectionAt(originNavigation) || canOpen()

    const attempt = async (): Promise<DuplicateChatResult> => {
        let receipt: { revision: number; conversationId: string }
        try {
            receipt = await invoke('pds_duplicate_chat', args)
        } catch (error) {
            const { code, actual, message } = storeFault(error)
            if (code === 'revision-conflict' && actual !== undefined && Number.isSafeInteger(actual)) {
                return { kind: 'stale', revision: actual }
            }
            if (code === 'validation' && (message === 'duplicate-chat-source-missing' || message === 'duplicate-chat-library-changed')) {
                return { kind: 'missing' }
            }
            throw error
        }
        if (receipt.conversationId !== args.requestId || receipt.revision !== fence.revision + 1) {
            throw new Error('Native chat duplicate returned an invalid receipt')
        }
        return { kind: 'committed', revision: receipt.revision }
    }
    const isDefinitive = (error: unknown) => {
        const { code, message } = storeFault(error)
        if (code === 'store-error') return message !== 'chat duplication worker stopped'
        return ['validation', 'library-operation-busy', 'commit-busy', 'schema-mismatch'].includes(code ?? '')
    }
    const settlesReplay = (error: unknown) => {
        const { code, message } = storeFault(error)
        // A busy or unavailable service refused this call before resolving the earlier submission.
        return code === 'validation' && ['request-id-integrity', 'binding-authority-changed', 'duplicate-chat-id-exists',
            'duplicate-chat-incomplete-source', 'invalid-duplicate-chat-id'].includes(message ?? '')
    }

    const recoverProjection = (
        revision: number,
        mayOpen: boolean,
        settle?: () => Promise<boolean>,
    ) => {
        const navigation = runtime.getNavigationGeneration()
        let navigationAfterRefresh: number | undefined
        registerCommittedWorkingSetContinuation(revision, runtime, runtime.getStorageAuthorityEpoch(), async () => {
            if (navigationAfterRefresh === undefined ||
                await runtime.store.readLibraryIdentity?.() !== expectedLibraryIdentity) return
            if (selectionAt(navigationAfterRefresh)) {
                await openCopy(args.requestId)
            }
        }, async () => {
            const committed = settle ? await settle() : true
            if (committed && mayOpen && selectionAt(navigation)) {
                navigationAfterRefresh = navigation + 1
            }
        }, true)
    }

    try {
        if (hasCommittedWorkingSetContinuation(runtime, originAuthority)) throw new PersistentMutationFencedError()
        const currentLibrary = await runtime.store.readLibraryIdentity?.()
        if (currentLibrary !== expectedLibraryIdentity || !isOriginCurrent()) return false
        submitted = true
        let outcome: DuplicateChatResult
        try {
            outcome = await attempt()
        } catch (error) {
            if (isDefinitive(error)) throw error
            try {
                // The committed receipt belongs to this request ID, including when its first IPC reply was lost.
                outcome = await attempt()
            } catch (secondError) {
                if (settlesReplay(secondError)) throw secondError
                const mayOpen = isOriginCurrent()
                runtime.markCommittedWorkingSetRefreshRequired(fence.revision, secondError)
                recoverProjection(fence.revision, mayOpen, async () => {
                    let committed = false
                    try {
                        committed = (await attempt()).kind === 'committed'
                    } catch (error) {
                        if (!settlesReplay(error)) throw error
                    }
                    await fence.release({ verifyStoreRevision: true })
                    return committed
                })
                retainFence = true
                return false
            }
        }

        if (outcome.kind === 'missing') return false
        let mayOpen = outcome.kind === 'committed' && isOriginCurrent()
        try {
            if (await runtime.store.readLibraryIdentity?.() !== expectedLibraryIdentity) return false
            const latest = await readCurrentRevision(runtime.store)
            if (latest < outcome.revision) throw new Error('Native chat duplicate revision is not readable yet')
            if (outcome.kind === 'stale' && latest <= fence.revision) return false
            mayOpen &&= isOriginCurrent()
            const projection = await fence.refreshCommittedWorkingSet(latest,
                outcome.kind === 'committed' && latest === outcome.revision ? {
                    changeSet: { root: false, presets: false, pluginStorage: false, wholeLibrary: false,
                        characterIds: [characterId], conversations: [{ characterId, conversationId: args.requestId }] },
                    ...(selectedConversationId && isSelectionCurrent()
                        ? { unchangedSelectedConversation: { characterId, conversationId: selectedConversationId } }
                        : {}),
                } : undefined)
            if (projection.projection === 'refresh-required') {
                if (outcome.kind === 'committed') {
                    recoverProjection(outcome.revision, mayOpen && canResumeCopy())
                }
                return false
            }
            if (mayOpen && canOpen()) installedAuthority = runtime.getStorageAuthorityEpoch()
        } catch (error) {
            if (outcome.kind !== 'committed') throw error
            const stillCurrent = mayOpen && canResumeCopy()
            runtime.markCommittedWorkingSetRefreshRequired(outcome.revision, error)
            recoverProjection(outcome.revision, stillCurrent)
            return false
        }
    } finally {
        if (!retainFence) await fence.release({ verifyStoreRevision: submitted })
    }
    return installedAuthority !== undefined &&
        runtime.getStorageAuthorityEpoch() === installedAuthority &&
        canOpen() && await openCopy(args.requestId)
}
