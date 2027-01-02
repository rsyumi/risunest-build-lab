import { withCommitTakeover, type CommitTakeover, type TakeoverAsk } from './commitTakeover'
import { ConversationJournalConflictError } from './conversationJournalRebase'
import { readCurrentRevision, type DataRevision } from './persistentDataStore'
import { NativeGenerationAdoptionError, type NativeScriptCommit, type PersistentDataRuntime } from './persistentDataRuntime'
import type { PersistentMutationToken } from './saveCoordinator'

/** The conversation a native script command runs in. */
export type NativeScriptTarget = Pick<NativeScriptCommit, 'characterId' | 'conversationId'>

/**
 * What a native script command is called with: the revision and storage authority epoch the save
 * before it reached, and the library identity and sync binding read then.
 */
export type NativeScriptCall = Omit<NativeScriptCommit, 'revision' | 'affectedUnitKeys' | 'appended' | 'takeover'>

/** A native script command's `committed` reply: the revision it committed and every unit it changed. */
export interface NativeScriptCommitted {
    readonly kind: 'committed'
    readonly revision: DataRevision
    readonly affectedUnitKeys: readonly string[]
    readonly appended?: NativeScriptCommit['appended']
}

/** A native script command's reply. Only a `committed` reply wrote to the store. */
export type NativeScriptReply = NativeScriptCommitted | { readonly kind: string }

export type NativeScriptCommitAdoption =
    /** The working set holds the commit, and sync was told of it as an edit. */
    | { readonly kind: 'adopted'; readonly revision: DataRevision }
    /** Editing waits for a working-set refresh, which loads the commit; sync is told of it after that. */
    | { readonly kind: 'refresh-required'; readonly error: unknown }
    /** The commit went into a library this WebView no longer shows. */
    | { readonly kind: 'stale' }

export interface NativeScriptCommandResult<Reply extends NativeScriptReply> {
    /** The command's reply, unchanged. */
    readonly reply: Reply
    /** How a `committed` reply was adopted; null for any other reply. */
    readonly adoption: NativeScriptCommitAdoption | null
}

/** Takes over what other writers committed, so that the next command is called with the newest revision. */
export async function adoptNewerRevision(runtime: Pick<PersistentDataRuntime, 'store' | 'revision' | 'adoptObservedRevision'>): Promise<void> {
    const newest = await readCurrentRevision(runtime.store)
    if (newest > runtime.revision) await runtime.adoptObservedRevision(newest)
}

/** Adoptions of one commit, each after a save placed what kept the one before out. */
const ADOPTION_ATTEMPTS = 8

type AdoptionAttempt = NativeScriptCommitAdoption | { readonly kind: 'save-first' }

const isCommitted = (reply: NativeScriptReply): reply is NativeScriptCommitted => reply.kind === 'committed'

/**
 * Whether a save places what kept the commit out: held journal edits or recency of the windowed
 * target. A complete conversation's save would write its rows from before the commit instead.
 */
const placedBySaving = (runtime: PersistentDataRuntime, commit: NativeScriptCommit, error: unknown) => {
    const selected = runtime.captureSelectedConversationTarget()
    return runtime.getSelectedConversationMode() === 'windowed' && selected?.characterId === commit.characterId &&
        selected.conversationId === commit.conversationId && (error instanceof ConversationJournalConflictError ||
        (error instanceof NativeGenerationAdoptionError && error.reason === 'windowed-journal'))
}

/**
 * Runs a native script command in `target` while this WebView's writes are paused, after saving what
 * is pending, and adopts a `committed` reply before writes resume. The command is called once; it
 * invokes native through `ask`, also to replay a lost reply. Rejects only when the command did not run or rejected;
 * once it answered, its reply comes back with how a commit was adopted.
 */
export async function runNativeScriptCommand<Reply extends NativeScriptReply>(
    runtime: PersistentDataRuntime,
    target: NativeScriptTarget,
    command: (call: NativeScriptCall, ask: TakeoverAsk) => Promise<Reply>,
): Promise<NativeScriptCommandResult<Reply>> {
    return withCommitTakeover(runtime.store, () => runtime.captureTakeoverReads(target), (ask, takeover) =>
        runAndAdopt(runtime, target, call => command(call, ask), takeover))
}

async function runAndAdopt<Reply extends NativeScriptReply>(
    runtime: PersistentDataRuntime,
    target: NativeScriptTarget,
    command: (call: NativeScriptCall) => Promise<Reply>,
    takeover: () => CommitTakeover | undefined,
): Promise<NativeScriptCommandResult<Reply>> {
    const answered: { value?: { readonly reply: Reply; readonly commit: NativeScriptCommit | null } } = {}
    let attempt: AdoptionAttempt | null
    try {
        attempt = await runtime.withPausedPersistentWrites('native-script-command', async (token) => {
            const authorityEpoch = runtime.getStorageAuthorityEpoch()
            const { store } = runtime
            if (!store.readLibraryIdentity || !store.lwwBindingState) throw new Error('Native script storage is unavailable')
            const [libraryIdentity, binding] = await Promise.all([store.readLibraryIdentity(), store.lwwBindingState()])
            runtime.assertPersistentMutationAllowed(authorityEpoch)
            const call: NativeScriptCall = {
                characterId: target.characterId, conversationId: target.conversationId, expectedRevision: token.revision,
                libraryIdentity, bindingAuthority: binding.targetAuthority, authorityEpoch,
            }
            const reply = await command(call)
            const commit = isCommitted(reply) ? { ...call, revision: reply.revision, affectedUnitKeys: [...reply.affectedUnitKeys], appended: reply.appended, takeover: takeover() } : null
            answered.value = { reply, commit }
            return commit && attemptAdoption(runtime, token, commit, false)
        })
    } catch (error) {
        const value = answered.value
        if (!value) throw error
        return { reply: value.reply, adoption: value.commit ? await settleRefusal(runtime, null, value.commit, error) : null }
    }
    const { reply, commit } = answered.value!
    if (!commit || !attempt) return { reply, adoption: null }
    return { reply, adoption: attempt.kind === 'save-first' ? await adoptAfterSaving(runtime, commit) : attempt }
}

/** Adopts the commit again in new pauses, whose opening save places what kept the last attempt out. */
async function adoptAfterSaving(runtime: PersistentDataRuntime, commit: NativeScriptCommit): Promise<NativeScriptCommitAdoption> {
    for (let attempt = 2; ; attempt++) {
        let outcome: AdoptionAttempt
        try {
            outcome = await runtime.withPausedPersistentWrites('native-script-commit', (token) =>
                attemptAdoption(runtime, token, commit, attempt >= ADOPTION_ATTEMPTS))
        } catch (error) {
            return settleRefusal(runtime, null, commit, error)
        }
        if (outcome.kind !== 'save-first') return outcome
    }
}

/** Adopts the commit inside the pause that owns `token`; a refusal a save places asks for that save unless this is the last attempt. */
async function attemptAdoption(runtime: PersistentDataRuntime, token: PersistentMutationToken, commit: NativeScriptCommit, last: boolean): Promise<AdoptionAttempt> {
    try {
        return { kind: 'adopted', revision: await runtime.adoptNativeScriptCommitInQueue(token, commit) }
    } catch (error) {
        if (!last && placedBySaving(runtime, commit, error)) return { kind: 'save-first' }
        return settleRefusal(runtime, token, commit, error)
    }
}

/**
 * Settles a commit the working set did not adopt. Nothing is saved first: the commit wins over
 * unsaved state of the target, as a fenced generation's commit does, and a refresh loads it.
 */
async function settleRefusal(runtime: PersistentDataRuntime, token: PersistentMutationToken | null, commit: NativeScriptCommit, error: unknown): Promise<NativeScriptCommitAdoption> {
    let library: string | undefined
    try { library = await runtime.store.readLibraryIdentity?.() } catch { library = undefined }
    if (library !== undefined && library !== commit.libraryIdentity) return { kind: 'stale' }
    const authorityEpoch = runtime.getStorageAuthorityEpoch()
    // A refresh since the call already loaded the commit; adopting it under the new authority only tells sync of it.
    if (token && library === commit.libraryIdentity && authorityEpoch !== commit.authorityEpoch &&
        runtime.pendingWorkingSetRefreshRevision === null && runtime.revision >= commit.revision) {
        try {
            return { kind: 'adopted', revision: await runtime.adoptNativeScriptCommitInQueue(token, { ...commit, authorityEpoch }) }
        } catch (retried) {
            error = retried
        }
    }
    runtime.requireNativeScriptCommitRefresh(commit, error)
    return { kind: 'refresh-required', error }
}
