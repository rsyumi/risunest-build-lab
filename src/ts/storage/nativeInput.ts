import { invoke } from '@tauri-apps/api/core'
import { get } from 'svelte/store'
import { language } from '../../lang'
import { beginDisplayWork } from '../displayRecovery.svelte'
import { isTauri } from '../platform'
import { capturePluginParticipation, pluginV2 } from '../plugins/plugins.svelte'
import { waitForPluginStart } from '../plugins/pluginStartWait'
import type { CommandGeneration } from '../process/command'
import { isConversationStop } from '../process/conversationStop'
import { usesTypeScript } from '../process/inputFallback'
import { captureNativeEnvironment } from '../process/nativeHostCapture'
import { runInputInteraction } from '../process/nativeInteraction'
import { endNativeInputHost, startNativeInputHost } from '../process/nativePluginHost'
import { interruptedMessage, unsupportedInteractionMessage } from '../process/nativeRefusalMessage'
import { applyScriptRedraws } from '../process/scriptDisplayRefresh'
import { showScriptErrors } from '../process/scriptErrorWindow'
import { noticeRegexTimeout, noticeScriptTimeout } from '../process/scriptTimeoutNotice'
import { CharEmotion, DBState } from '../stores.svelte'
import { getDeviceSettings } from './deviceSettings'
import { getEffectivePresetId } from './effectiveIdentityState'
import { stalledRecoveryMessage, type NativeGenerationHost, type NativeLuaNotice, type NativePluginParticipation } from './nativeGeneration'
import { prepareNativePersistenceValue } from './nativePersistenceValue'
import { adoptNewerRevision, runNativeScriptCommand, type NativeScriptCall, type NativeScriptCommitted, type NativeScriptTarget } from './nativeScriptCommit'
import type { PersistentDataRuntime } from './persistentDataRuntime'
import { isStoreBusy, onceStoreFree } from './storeBusy'

/** The WebView state the native input stage reads. */
export interface NativeInputHost {
    readonly cbs?: NativeGenerationHost['cbs']
    readonly timeZone: { readonly transitions: readonly (readonly [number, number])[]; readonly end: number }
    /** A recovery start keeps regex off. */
    readonly regexExcluded: boolean
    readonly plugins: { readonly settled: boolean; readonly editInput: number; readonly provider?: NativePluginParticipation['provider'] }
}

/** `native_script_input`'s reply. */
export type NativeInputReply = {
    readonly luaInputTriggerNotice?: NativeLuaNotice
    readonly luaInputNotice?: NativeLuaNotice
    readonly redraw?: { readonly rows: readonly (number | string | null)[] }
} & (
    | NativeScriptCommitted & { readonly text?: string;
        readonly emotions: readonly (readonly [string, string])[]
        /** A limit stopped an `editinput` rule, and the row went on without it. */
        readonly regexTimeoutNotice?: boolean }
    | { readonly kind: 'unchanged'; readonly revision: number; readonly text?: string }
    /** The exact final request committed, but the detailed receipt has since expired. */
    | { readonly kind: 'recovered'; readonly revision: number }
    /** Nothing ran: the scripts need the page, a model or token counts, as `name` says. */
    | { readonly kind: 'interactive'; readonly name: string }
    | { readonly kind: 'stale'; readonly reason: string }
    /** `message` is the text TypeScript shows, in place of the name. */
    | { readonly kind: 'failed'; readonly name: string; readonly message?: string }
    /** The `handlers` call's reply: the text the `editinput` plugin handlers returned. */
    | { readonly kind: 'chained'; readonly text: string }
    /** The send stopped without a user row. A previous trigger commit remains. */
    | { readonly kind: 'cancelled'; readonly emotions: readonly (readonly [string, string])[] }
)

export interface NativeInputSubmit {
    readonly target: NativeScriptTarget
    /** The same object on a retry until this composer is edited or cleared. */
    readonly draft?: object
    /** The character the input is for, whose emotions a matched `@@emo` rule sets. */
    readonly character: { readonly chaId: string; readonly type?: string }
    /** The composer text with its `{{inlayed::<file>}}` suffixes. */
    readonly text: string
    readonly effectivePresetId: string
    /** The send's history window; null reads the whole conversation. */
    readonly historyWindow: { readonly multiplier: number } | null
    readonly host: NativeInputHost
    /** Rechecks a plain composer's window and rules immediately before issuing its first request. */
    readonly canAppend?: (revision: number) => boolean
    /** Continue reads only the last row when a history limit is enabled. */
    readonly blankContinue?: boolean
    /** The send this input belongs to. Its Stop withdraws a plugin handler call no handler has received yet. */
    readonly generation?: CommandGeneration
    /** Whether the send stopped or left the conversation during the input stage. */
    readonly stopped?: () => boolean
}

export type NativeInputOutcome =
    /** The input is in the conversation, or a blank input added nothing: send without the TypeScript input stage. */
    | { readonly kind: 'stored' }
    /** Nothing ran: the native send is off or the native engine declined the scripts, so the TypeScript input stage runs. */
    | { readonly kind: 'declined'; readonly name: string }
    /**
     * The submit ends. `stored` says the input reached the conversation, so the composer is cleared;
     * otherwise it keeps its text. `message` is shown when set.
     */
    | { readonly kind: 'ended'; readonly stored: boolean; readonly message: string | null }

const COMMAND = 'native_script_input'
/** Tries of a call, each on the revision another writer left. Scripts that ran before it are not run again. */
const ATTEMPTS = 8

function failureMessage(name: string): string {
    return name === 'history-limit' ? language.errors.chatTooLong : interruptedMessage(name)
}

function errorName(error: unknown): string {
    if (typeof error === 'string') {
        try { error = JSON.parse(error) } catch { return error as string }
    }
    if (error && typeof error === 'object' && 'message' in error && typeof error.message === 'string') return error.message
    return 'unknown'
}

function reportInputNotices(reply: NativeInputReply) {
    try {
        showScriptErrors(language.risuNest.luaInputTriggerError, reply.luaInputTriggerNotice)
        showScriptErrors(language.risuNest.luaInputError, reply.luaInputNotice)
        if (reply.luaInputTriggerNotice?.timedOut || reply.luaInputNotice?.timedOut) noticeScriptTimeout(false)
    } catch (error) { console.error(error) }
}

/** What `processScript` records for each matched `@@emo` rule, with this call's time. */
function recordEmotions(character: NativeInputSubmit['character'], emotions: readonly (readonly [string, string])[]) {
    if (character.type === 'simple' || emotions.length === 0) return
    const now = Date.now()
    for (const [name, image] of emotions) {
        const stored = get(CharEmotion)
        const history = stored[character.chaId] ??= []
        if (history.length > 4) history.shift()
        history.push([name, image, now])
        CharEmotion.set(stored)
    }
}

type InputPhase = 'trigger' | 'chained' | 'stopped'
type PendingInput = {
    original: string
    phase?: InputPhase
    request: Omit<NativeScriptCall, 'authorityEpoch'> & Pick<NativeInputSubmit, 'host' | 'effectivePresetId' | 'historyWindow' | 'text'> & {
        requestId: string
        phase?: InputPhase | 'append' | 'tail'
    }
}

// A double loss of the acknowledgement leaves the composer intact. Resolve the original
// reservation on retry, even when the final stage ran after plugin handlers.
const pendingInputs = new WeakMap<object, PendingInput>()

/** A partially handled command pipeline must not run again before its native reservation is settled. */
export function hasPendingNativeInput(draft: object): boolean {
    return pendingInputs.has(draft)
}

/**
 * Runs the input stage of a submit natively and adopts its commit before the send reserves. A lost
 * reply is asked for again under the same request ID, which returns the first call's reply.
 */
export async function runNativeInput(runtime: PersistentDataRuntime, submit: NativeInputSubmit): Promise<NativeInputOutcome> {
    const blocked = await untilWritable(runtime, submit)
    if (blocked) return blocked
    try {
        const pending = submit.draft && pendingInputs.get(submit.draft)
        if (pending && pending.original === submit.text && pending.request.characterId === submit.target.characterId &&
            pending.request.conversationId === submit.target.conversationId) {
            const { host, effectivePresetId, historyWindow, text } = pending.request
            return await runStage(runtime, { ...submit, host, effectivePresetId, historyWindow }, text, pending.phase, pending)
        }
        // `processScript` calls the `editinput` plugin handlers for an input that is not blank.
        if (submit.host.plugins.editInput > 0 && submit.text !== '') return await runStage(runtime, submit, submit.text, 'trigger')
        return await runStage(runtime, submit, submit.text)
    } catch (error) {
        if (!isStoreBusy(error)) throw error
        return ended(stopped(submit) ? null : language.risuNest.nativeGeneration.storeBusy)
    }
}

const stopped = (submit: NativeInputSubmit) => submit.generation?.signal.aborted || submit.stopped?.()
const ended = (message: string | null): NativeInputOutcome => ({ kind: 'ended', stored: false, message })

/** Waits until the input can be stored, or ends the submit. A native generation holds the conversation until its reply is stored. */
async function untilWritable(runtime: PersistentDataRuntime, submit: NativeInputSubmit): Promise<NativeInputOutcome | null> {
    const held = await untilStopped(Promise.race([
        runtime.waitForNativeGenerationTarget(submit.target), runtime.waitForStalledNativeRecovery(submit.target),
    ]), submit.generation?.signal)
    if (stopped(submit)) return ended(null)
    if (held === 'stalled' || held === 'stalled-reply') return ended(stalledRecoveryMessage(held))
    if (held === 'fenced') return ended(language.chatConversationActionFailed)
    return await runtime.receiveInterrupted() ? ended(language.risuNest.nativeGeneration.receiveInterrupted) : null
}

function untilStopped<T>(work: Promise<T>, signal: AbortSignal | undefined): Promise<T | undefined> {
    if (!signal) return work
    return new Promise((resolve, reject) => {
        const stop = () => resolve(undefined)
        signal.addEventListener('abort', stop, { once: true })
        if (signal.aborted) stop()
        work.then(resolve, reject).finally(() => signal.removeEventListener('abort', stop))
    })
}

/**
 * Without handlers, the whole stage is atomic. With handlers, adopt the trigger first. After the handlers,
 * run the rest over their text (`chained`), or only record its `@@emo` matches (`stopped`). Scripts that need
 * the page or the network run as an interaction in place of the first call.
 */
async function runStage(runtime: PersistentDataRuntime, submit: NativeInputSubmit, text: string,
    phase?: InputPhase, pending?: PendingInput): Promise<NativeInputOutcome> {
    const { characterId, conversationId } = submit.target
    for (let attempt = 1; ; attempt++) {
        // The revision of a request whose end is open, or null while nothing can have been stored.
        let expectedRevision: number | null = null
        let dispatched: PendingInput | undefined
        let authorityEpoch: number | undefined
        let result
        try {
            result = await onceStoreFree(() => runNativeScriptCommand<NativeInputReply>(runtime, submit.target, async (call, askNative) => {
                if ((!phase || phase === 'trigger' || pending) && stopped(submit)) return { kind: 'cancelled', emotions: [] }
                if (pending && (pending.request.libraryIdentity !== call.libraryIdentity || pending.request.bindingAuthority !== call.bindingAuthority)) {
                    return { kind: 'stale', reason: 'stale-authority' }
                }
                let append = false
                if (!pending && !phase && submit.canAppend) {
                    const editInput = pluginV2.editinput.size
                    if (editInput) {
                        submit = { ...submit, host: { ...submit.host, plugins: { ...submit.host.plugins, editInput } } }
                        phase = 'trigger'
                    } else append = submit.canAppend(call.expectedRevision) && getEffectivePresetId(DBState.db) === submit.effectivePresetId &&
                        runtime.peekDisplayRecordRevision(characterId, conversationId) === call.expectedRevision
                }
                if (phase === 'chained' && stopped(submit)) phase = 'stopped'
                expectedRevision = call.expectedRevision
                authorityEpoch = call.authorityEpoch
                const inputPhase = append ? 'append' : submit.blankContinue ? 'tail' : phase
                const request: PendingInput['request'] = pending?.request ?? {
                    requestId: crypto.randomUUID(), characterId, conversationId, expectedRevision: call.expectedRevision,
                    libraryIdentity: call.libraryIdentity, bindingAuthority: call.bindingAuthority,
                    effectivePresetId: submit.effectivePresetId, text, historyWindow: submit.historyWindow,
                    host: submit.host, ...(inputPhase && { phase: inputPhase }),
                }
                dispatched = { original: submit.text, phase, request }
                const ask = () => askNative(takeover => {
                    const reply = invoke<NativeInputReply>(COMMAND, {
                        request: pending ? { ...request, resolveOnly: true } : request, ...(takeover && { takeover }),
                    })
                    // The message is displayed once it is stored. The record its display waits for is written meanwhile.
                    beginDisplayWork({ characterId, conversationId }).release()
                    return reply
                })
                try {
                    return await ask()
                } catch (error) {
                    // The same request settles a commit of the first call before it stores anything.
                    const settled = await onceStoreFree(ask, () => !stopped(submit))
                    if (isStoreBusy(error) && settled.kind === 'stale' && settled.reason === 'revision') {
                        expectedRevision = null
                        throw error
                    }
                    return settled
                }
            }), () => expectedRevision === null && !stopped(submit))
        } catch (error) {
            if (expectedRevision === null) throw error
            // Whether the request committed is unknown, so a refresh loads what the store holds.
            if (phase !== 'stopped') {
                if (submit.draft && dispatched) pendingInputs.set(submit.draft, dispatched)
                runtime.markCommittedWorkingSetRefreshRequired(expectedRevision, error)
            }
            if (isStoreBusy(error)) throw error
            return ended(failureMessage(errorName(error)))
        }
        const { reply, adoption } = result
        if (pending && submit.draft && (dispatched || reply.kind === 'stale')) pendingInputs.delete(submit.draft)
        pending = undefined
        if (!submit.generation?.signal.aborted && runtime.getStorageAuthorityEpoch() === authorityEpoch) {
            if (reply.redraw) applyScriptRedraws(reply.redraw.rows)
            reportInputNotices(reply)
        }
        // Native tells this once, so it is shown also when the send was stopped meanwhile.
        if (reply.kind === 'committed' && reply.regexTimeoutNotice) noticeRegexTimeout()
        switch (reply.kind) {
            case 'committed':
                // The commit went into a library this WebView no longer shows.
                if (!adoption || adoption.kind === 'stale') return ended(null)
                if (phase === 'trigger') return adoption.kind === 'adopted' ? runWithHandlers(runtime, submit, reply.text ?? text) : ended(null)
                recordEmotions(submit.character, reply.emotions)
                // A refresh loads the commit; the send waits for the user.
                return adoption.kind === 'adopted' ? { kind: 'stored' } : { kind: 'ended', stored: true, message: null }
            case 'recovered':
                if (runtime.getStorageAuthorityEpoch() !== authorityEpoch) return ended(null)
                if (runtime.revision >= reply.revision) return { kind: 'stored' }
                runtime.markCommittedWorkingSetRefreshRequired(reply.revision, new Error('Input receipt expired'))
                return { kind: 'ended', stored: true, message: null }
            case 'unchanged':
                return phase === 'trigger' ? runWithHandlers(runtime, submit, reply.text ?? text) : { kind: 'stored' }
            case 'interactive':
                return runInteractively(runtime, submit, text)
            case 'stale':
                if (reply.reason !== 'revision' || attempt === ATTEMPTS) return ended(language.chatConversationActionFailed)
                await adoptNewerRevision(runtime)
                continue
            case 'failed':
                return ended(reply.message ?? failureMessage(reply.name))
            case 'cancelled':
                recordEmotions(submit.character, reply.emotions)
                return ended(null)
            default:
                return ended(failureMessage(String((reply as { kind: unknown }).kind)))
        }
    }
}

async function runInteractively(runtime: PersistentDataRuntime, submit: NativeInputSubmit, text: string): Promise<NativeInputOutcome> {
    if (stopped(submit)) return ended(null)
    let scripts
    try {
        scripts = await runInputInteraction(text, submit.generation, submit.effectivePresetId)
    } catch (error) {
        return ended(isConversationStop(error) ? null : errorName(error))
    }
    if (stopped(submit)) return ended(null)
    if (scripts.kind === 'declined') return usesTypeScript(true) ? scripts : ended(unsupportedInteractionMessage(scripts.name))
    // A `/multisend` of the scripts has sent its own messages.
    const blocked = await untilWritable(runtime, submit)
    if (blocked) return blocked
    return submit.host.plugins.editInput > 0 ? runWithHandlers(runtime, submit, scripts.text) : runStage(runtime, submit, scripts.text, 'chained')
}

/** Serves the `handlers` call until it answers. Stop withdraws it while no handler has received it. */
async function serveHandlers(operation: string, reply: Promise<NativeInputReply>, submit: NativeInputSubmit): Promise<NativeInputReply> {
    const signal = submit.generation?.signal
    let skipped = false
    const host = startNativeInputHost(operation, () => {
        skipped = !!stopped(submit)
        return skipped
    })
    const withdraw = () => { endNativeInputHost(operation, 'withdraw').catch(() => {}) }
    signal?.addEventListener('abort', withdraw, { once: true })
    if (signal?.aborted) withdraw()
    // A pump that fails ends the call lost, so the reply still comes.
    host.finished.catch(() => endNativeInputHost(operation, 'close')).catch(() => {})
    try {
        const result = await reply
        return skipped ? { kind: 'cancelled', emotions: [] } : result
    } finally {
        signal?.removeEventListener('abort', withdraw)
        host.stop()
    }
}

/**
 * Start the host call on a fresh revision. Serve it after the pause ends so a handler can save.
 * A lost host reply ends the submit because the handlers may already have run.
 */
async function runWithHandlers(runtime: PersistentDataRuntime, submit: NativeInputSubmit, text: string): Promise<NativeInputOutcome> {
    const { characterId, conversationId } = submit.target
    for (let attempt = 1; ; attempt++) {
        if (stopped(submit)) return ended(null)
        const operation = crypto.randomUUID()
        let handlers: Promise<NativeInputReply> | undefined
        await onceStoreFree(() => runNativeScriptCommand<{ readonly kind: 'started' | 'cancelled' }>(runtime, submit.target, async (call) => {
            if (stopped(submit)) return { kind: 'cancelled' }
            handlers = invoke<NativeInputReply>(COMMAND, { request: {
                requestId: operation, characterId, conversationId, expectedRevision: call.expectedRevision,
                libraryIdentity: call.libraryIdentity, bindingAuthority: call.bindingAuthority,
                effectivePresetId: submit.effectivePresetId, text, historyWindow: submit.historyWindow,
                host: submit.host, phase: 'handlers',
            } })
            // Awaited once the pause ends.
            handlers.catch(() => {})
            return { kind: 'started' }
        }), () => !handlers && !stopped(submit))
        if (!handlers) return ended(null)
        let reply: NativeInputReply
        try {
            reply = await serveHandlers(operation, handlers, submit)
        } catch (error) {
            // The `handlers` call writes nothing.
            return ended(failureMessage(errorName(error)))
        }
        switch (reply.kind) {
            case 'chained':
                // `processScript` runs every handler and regex after Stop, and the send then ends without appending.
                if (stopped(submit)) {
                    await runStage(runtime, submit, reply.text, 'stopped').catch(() => undefined)
                    return ended(null)
                }
                return runStage(runtime, submit, reply.text, 'chained')
            case 'stale':
                if (reply.reason !== 'revision' || attempt === ATTEMPTS) return ended(language.chatConversationActionFailed)
                await adoptNewerRevision(runtime)
                continue
            case 'failed':
                return ended(reply.message ?? failureMessage(reply.name))
            case 'cancelled':
                return ended(null)
            default:
                return ended(failureMessage(String((reply as { kind: unknown }).kind)))
        }
    }
}

export function captureNativeInputHost(now = Date.now()): NativeInputHost {
    const { settled, provider } = capturePluginParticipation()
    return {
        ...captureNativeEnvironment(now),
        plugins: { settled, editInput: pluginV2.editinput.size, ...(provider && { provider }) },
    }
}

/** Whether the input stage runs natively here: where the native send runs. */
export function nativeInputAvailable(): boolean {
    return isTauri && !usesTypeScript()
}

/**
 * The input stage of a chat-screen submit, run natively where the native send runs. Anywhere else it is `declined`
 * and the TypeScript stage runs. Text that starts with `/` comes here once no command has taken it.
 */
export async function submitNativeInput(runtime: PersistentDataRuntime,
    submit: Pick<NativeInputSubmit, 'target' | 'character' | 'text' | 'generation' | 'stopped' | 'canAppend' | 'blankContinue' | 'draft'> & { readonly historyWindow: boolean }): Promise<NativeInputOutcome> {
    if (!nativeInputAvailable()) return { kind: 'declined', name: 'unavailable' }
    await waitForPluginStart(submit.generation?.signal)
    if (submit.generation?.signal.aborted || submit.stopped?.()) return ended(null)
    const host = captureNativeInputHost()
    if (!host.plugins.settled) return ended(language.risuNest.pluginStartup.requestRefused)
    const effectivePresetId = getEffectivePresetId(DBState.db)
    if (!effectivePresetId) return ended(failureMessage('preset'))
    return runNativeInput(runtime, {
        // The store keeps an isolated surrogate as U+FFFD, and a command string cannot carry one.
        ...submit, text: prepareNativePersistenceValue(submit.text, 'message'), effectivePresetId, host,
        historyWindow: submit.historyWindow ? { multiplier: getDeviceSettings().generationHistoryLimitMultiplier } : null,
    })
}
