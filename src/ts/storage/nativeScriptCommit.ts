import { ConversationJournalConflictError } from './conversationJournalRebase'
import { hasCommittedWorkingSetContinuation, registerCommittedWorkingSetContinuation } from './committedWorkingSetContinuation'
import type { DataRevision } from './persistentDataStore'
import { NativeGenerationAdoptionError, type NativeScriptCommit, type PersistentDataRuntime } from './persistentDataRuntime'

/**
 * What a native script command is called with. The caller flushes pending data first and passes the
 * revision and storage authority epoch it reached, and the library identity and sync binding it read.
 */
export type NativeScriptCall = Omit<NativeScriptCommit, 'revision' | 'affectedUnitKeys'>

/** The `committed` reply of a native script command: the revision it committed and the units it changed. */
export type NativeScriptCommitted = Pick<NativeScriptCommit, 'revision' | 'affectedUnitKeys'>

export type NativeScriptCommitAdoption =
    /** The working set holds the commit, and sync was told of it as an edit. */
    | { readonly kind: 'adopted'; readonly revision: DataRevision }
    /** Editing waits for a working-set refresh, which loads the commit; sync is told of it after that. */
    | { readonly kind: 'refresh-required'; readonly error: unknown }
    /** The commit went into a library this WebView no longer shows. */
    | { readonly kind: 'stale' }

/** Unsaved state of the target, which a save first places on the commit. */
const placedBySaving = (error: unknown) => error instanceof ConversationJournalConflictError ||
    (error instanceof NativeGenerationAdoptionError && (error.reason === 'windowed-journal' || error.reason === 'unplaceable-edit'))

/**
 * Adopts a native script command's `committed` reply into the working set. Call it outside the save
 * queue. Unsaved state of the target is saved onto the commit first, once a generation guarding the
 * target settled. When adoption fails, editing waits for a refresh that loads the commit from the store.
 */
export async function adoptCommittedNativeScript(
    runtime: PersistentDataRuntime,
    call: NativeScriptCall,
    committed: NativeScriptCommitted,
): Promise<NativeScriptCommitAdoption> {
    const commit: NativeScriptCommit = {
        characterId: call.characterId, conversationId: call.conversationId, expectedRevision: call.expectedRevision,
        libraryIdentity: call.libraryIdentity, bindingAuthority: call.bindingAuthority, authorityEpoch: call.authorityEpoch,
        revision: committed.revision, affectedUnitKeys: [...committed.affectedUnitKeys],
    }
    let failure: unknown
    try {
        return { kind: 'adopted', revision: await runtime.adoptNativeScriptCommit(commit) }
    } catch (error) {
        failure = error
    }
    if (placedBySaving(failure)) {
        try {
            // A save of a target a generation guards is held until that generation settles.
            await runtime.flushPendingDataLocally('native-script-commit')
            return { kind: 'adopted', revision: await runtime.adoptNativeScriptCommit(commit) }
        } catch (error) {
            failure = error
        }
    }
    return requireRefresh(runtime, commit, failure)
}

async function requireRefresh(runtime: PersistentDataRuntime, commit: NativeScriptCommit, error: unknown): Promise<NativeScriptCommitAdoption> {
    let library: string | undefined
    try { library = await runtime.store.readLibraryIdentity?.() } catch { library = undefined }
    if (library !== undefined && library !== commit.libraryIdentity) return { kind: 'stale' }
    // The library that holds the commit reaches its revision; an unreadable identity refreshes from the current one.
    const revision = library === commit.libraryIdentity ? commit.revision : runtime.revision
    const markedEpoch = runtime.getStorageAuthorityEpoch()
    runtime.markCommittedWorkingSetRefreshRequired(revision, error)
    // Marking can start a new authority, which the refresh then runs under.
    const authorityEpoch = runtime.getStorageAuthorityEpoch()
    // Another operation's continuation keeps its place; sync then learns of the commit with the next edit.
    if (!hasCommittedWorkingSetContinuation(runtime, markedEpoch) && !hasCommittedWorkingSetContinuation(runtime, authorityEpoch)) {
        registerCommittedWorkingSetContinuation(revision, runtime, authorityEpoch, async () => {
            if (await runtime.store.readLibraryIdentity?.() !== commit.libraryIdentity) return
            // The refreshed working set holds the commit, so adopting it again only announces it. A failure
            // is not retained: it would hold back other operations' recoveries for an announcement only.
            await runtime.adoptNativeScriptCommit({ ...commit, authorityEpoch: runtime.getStorageAuthorityEpoch() })
        })
    }
    return { kind: 'refresh-required', error }
}
