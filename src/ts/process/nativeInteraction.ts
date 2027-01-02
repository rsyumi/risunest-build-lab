import { invoke } from '@tauri-apps/api/core'
import { language } from '../../lang'
import { isTauri } from '../platform'
import { waitForPluginStart } from '../plugins/pluginStartWait'
import type { SelectedConversationOperations } from '../selectedConversationOperations'
import { ConversationSessionInactiveError } from '../storage/activeConversationSession'
import { getDatabase } from '../storage/database.svelte'
import { getEffectivePresetId } from '../storage/effectiveIdentityState'
import { NATIVE_GENERATION_STATUS_WAIT_CAP_MS, retryNativeEnd, type NativeLuaNotice } from '../storage/nativeGeneration'
import { prepareNativePersistenceValue } from '../storage/nativePersistenceValue'
import type { TakeoverAsk } from '../storage/commitTakeover'
import { adoptNewerRevision, runNativeScriptCommand, type NativeScriptCommitted } from '../storage/nativeScriptCommit'
import type { PersistentDataRuntime } from '../storage/persistentDataRuntime'
import { SelectedConversationPromotionStaleError } from '../storage/activeWorkingSet.svelte'
import { getPersistentDataRuntime } from '../storage/persistentDataRuntime.svelte'
import { CurrentTriggerIdStore } from '../stores.svelte'
import { isConversationStop } from './conversationStop'
import { holdScriptRun } from './generationBackground'
import { nativeSendReleased, reserveGeneration } from './generationState'
import { runInteractionInTypeScript, runTriggerCommandInTypeScript, usesTypeScript } from './interactionFallback'
import { holdFollowUp } from './leftFollowUps'
import { serveNativeMcpPage } from './mcp/nativeMcp'
import { getModuleMcps } from './modules'
import { capturePreparingProviders, captureStartedHost, templateMonthNames } from './nativeHostCapture'
import { endNativeInputHost, startNativeInteractionHost } from './nativePluginHost'
import { bannedReplyText, unsupportedInteractionMessage } from './nativeRefusalMessage'
import { applyScriptRedraws, rebuildScriptDisplayRow } from './scriptDisplayRefresh'
import { showScriptErrors } from './scriptErrorWindow'
import { noticeRegexTimeout, noticeScriptTimeout } from './scriptTimeoutNotice'
import { reserveUserGeneration } from './userGeneration'
import type { CommandGeneration } from './command'

/** What a user starts by hand in a chat. */
export type ChatInteraction =
    | { readonly kind: 'trigger'; readonly name: string; readonly id?: string }
    /** A Lua button: `onButtonClick(key, data)` of every script. */
    | { readonly kind: 'button'; readonly data: string }
    /** A Lua form: `onFormSubmit(key, data, json)` of every script. */
    | { readonly kind: 'form'; readonly data: string; readonly meta: object }

/** The input trigger and the `editInput` listeners of a composer send, over its text. */
type InputInteraction = { readonly kind: 'input'; readonly text: string }

/** How a native run ended. */
interface InteractionEnd {
    /** Something was there to run. */
    readonly ran: boolean
    /** The conversation was left or changed: what the run could not store is dropped. */
    readonly stopped: boolean
    readonly timedOut: boolean
    /** A regular expression of the trigger took too long and was left out. */
    readonly regexTimedOut?: boolean
    /** The text the script or trigger threw. */
    readonly error?: string
    /** The native name of a failure after the run already stored, showed or requested something. */
    readonly failed?: string
    /** The messages to draw again by the index the script gave, or `null` for every message. */
    readonly redraw?: readonly (number | string | null)[]
    /** The text of a composer send as its listeners left it. */
    readonly text?: string
    /** The errors of the `editInput` listeners. */
    readonly listenerNotice?: NativeLuaNotice
    /** The arguments of the `/multisend` commands that ran, for this page to send in order. */
    readonly sends?: readonly string[]
}

/** The reply of `native_script_interaction` and its status command. */
export type NativeInteractionReply =
    | { readonly kind: 'pending' }
    /** The run waits until this segment is stored. `reason` names what kept an earlier try from storing it. */
    | { readonly kind: 'ready'; readonly segment: number; readonly reason?: string }
    | NativeScriptCommitted & { readonly end?: InteractionEnd }
    | { readonly kind: 'done'; readonly end: InteractionEnd }
    /** Nothing was stored, shown or requested. */
    | { readonly kind: 'declined'; readonly name: string }
    | { readonly kind: 'stale'; readonly reason: string }

type Selection = { readonly characterId: string; readonly conversationId: string; readonly navigationGeneration: number }
/** `failed` is what TypeScript throws, once the page sent what the run left. */
type Ended = { readonly kind: 'ended'; readonly end: InteractionEnd; readonly failed?: Error }
type Outcome = Ended | Extract<NativeInteractionReply, { kind: 'declined' | 'stale' }>

const COMMAND = 'native_script_interaction'
const STATUS = 'native_script_interaction_status'
/** Tries of a start or a segment, each on the revision another writer left. */
const ATTEMPTS = 8

const turns = new Map<string, Promise<void>>()

const selectionKey = (selection: Selection) =>
    JSON.stringify([selection.characterId, selection.conversationId, selection.navigationGeneration])

/** Runs a conversation's presses one after another. Leaving the conversation starts a new line. */
async function inTurn<T>(key: string, run: () => Promise<T>): Promise<T> {
    const turn = (turns.get(key) ?? Promise.resolve()).then(run)
    const settled = turn.then(() => {}, () => {})
    turns.set(key, settled)
    try { return await turn }
    finally { if (turns.get(key) === settled) turns.delete(key) }
}

function isSelected(runtime: PersistentDataRuntime, selection: Selection): boolean {
    const current = runtime.captureSelectedConversationTarget()
    return current?.characterId === selection.characterId && current.conversationId === selection.conversationId
        && current.navigationGeneration === selection.navigationGeneration
}

/** A lost reply is asked for again: the same operation and segment get the first call's reply. */
async function ask(command: string, payload: Record<string, unknown>, askNative: TakeoverAsk = call => call()): Promise<NativeInteractionReply> {
    const call = () => askNative(takeover => invoke<NativeInteractionReply>(command, { ...payload, ...(takeover && { takeover }) }))
    try { return await call() }
    catch { return await call() }
}

function failure(name: unknown): Error {
    console.error('Native interaction', name)
    return new Error(unsupportedInteractionMessage(typeof name === 'string' ? name : undefined), { cause: name })
}

function captureHost() {
    return {
        ...captureStartedHost(undefined, 'send', true),
        monthNames: templateMonthNames(),
        httpErrorPrefix: language.errors.httpError,
        bannedText: bannedReplyText(getDatabase().banCharacterset),
        localMiniLM: true as const,
        pageCalls: true as const,
    }
}

/**
 * Runs `interaction` natively and adopts each part it stores. The run keeps the variables it wrote before a dialog,
 * a timer or a request, and hands over the rest at its end, so the page's own writes only wait while a part is stored.
 */
async function runNative(runtime: PersistentDataRuntime, selection: Selection, interaction: ChatInteraction | InputInteraction,
    effectivePresetId: string, signal?: AbortSignal): Promise<Outcome> {
    const { characterId, conversationId } = selection
    const operation = crypto.randomUUID()
    const authorityEpoch = runtime.getStorageAuthorityEpoch()
    const isCurrent = () => runtime.getStorageAuthorityEpoch() === authorityEpoch && isSelected(runtime, selection)
    const requireCurrent = () => { if (!isCurrent()) throw new ConversationSessionInactiveError() }
    let regexTimedOut = false
    const exchange = async (command: string, payload: Record<string, unknown>, askNative?: TakeoverAsk) => {
        const reply = await ask(command, payload, askNative)
        if ((reply.kind === 'done' || reply.kind === 'committed') && reply.end?.regexTimedOut) regexTimedOut = true
        return reply
    }
    const halt = (how: 'stop' | 'leave') => retryNativeEnd(() => invoke(STATUS, { operation, halt: how, waitMs: 0 })).catch(() => {})
    const store = async (step: () => object): Promise<NativeInteractionReply> => {
        // Beside a native send the step is stored on what the send stored last.
        if (await runtime.adoptNativeTargetCommits(selection) === 'fenced') throw new ConversationSessionInactiveError()
        requireCurrent()
        let expectedRevision: number | null = null
        let result
        try {
            result = await runNativeScriptCommand<NativeInteractionReply>(runtime, selection, async (call, askNative) => {
                requireCurrent()
                const request = { operation, characterId, conversationId, expectedRevision: call.expectedRevision,
                    libraryIdentity: call.libraryIdentity, bindingAuthority: call.bindingAuthority, step: step() }
                expectedRevision = call.expectedRevision
                return exchange(COMMAND, { request }, askNative)
            })
        } catch (error) {
            if (expectedRevision === null) throw error
            // Whether the part was stored is unknown, so a refresh loads what the store holds.
            runtime.markCommittedWorkingSetRefreshRequired(expectedRevision, error)
            throw failure(error)
        }
        // A refresh loads a commit that was not adopted, and the user starts again from there.
        if (result.adoption && result.adoption.kind !== 'adopted') throw new ConversationSessionInactiveError()
        return result.reply
    }

    await waitForPluginStart(signal)
    requireCurrent()
    if (interaction.kind === 'trigger') CurrentTriggerIdStore.set(interaction.id || null)
    const host = captureHost()
    // The stored names and texts hold no lone surrogate either.
    const action = prepareNativePersistenceValue(interaction.kind === 'form'
        ? { ...interaction, meta: JSON.stringify(interaction.meta) } : interaction, 'interaction')
    if (getModuleMcps().length) serveNativeMcpPage()
    const page = startNativeInteractionHost(operation, {
        target: { characterId, conversationId },
        avatarTarget: { characterId, assertCurrent: requireCurrent },
        preparingProviders: capturePreparingProviders(host.plugins),
    })
    // A pump that fails ends the run's calls lost, so the run still ends.
    page.finished.catch(() => endNativeInputHost(operation, 'close')).catch(() => {})
    const stop = () => { void halt('stop') }
    let open = true
    try {
        let reply = await store(() => {
            // Stop may have come while the run waited for its turn or for a commit.
            if (signal?.aborted) throw new ConversationSessionInactiveError()
            return { kind: 'start', action, effectivePresetId, userAgent: navigator.userAgent, host }
        })
        if (reply.kind === 'declined' || reply.kind === 'stale') {
            open = false
            return reply
        }
        signal?.addEventListener('abort', stop, { once: true })
        if (signal?.aborted) stop()
        for (let refused = 0; ;) {
            const end = reply.kind === 'done' || reply.kind === 'committed' ? reply.end : undefined
            if (end) {
                open = false
                return finish(end, isCurrent)
            }
            if (reply.kind === 'ready') {
                const { segment, reason } = reply
                refused = reason === undefined ? 0 : refused + 1
                if (refused === ATTEMPTS) throw new Error(language.chatConversationActionFailed, { cause: reason })
                // The other writer needs a moment to finish.
                if (refused) await new Promise(resolve => setTimeout(resolve, refused * 50))
                if (reason === 'revision') await adoptNewerRevision(runtime)
                reply = await store(() => ({ kind: 'commit', segment }))
            } else if (reply.kind === 'pending' || reply.kind === 'committed') {
                reply = await exchange(STATUS, { operation, halt: null, waitMs: NATIVE_GENERATION_STATUS_WAIT_CAP_MS })
                requireCurrent()
            } else throw failure(reply)
        }
    } finally {
        signal?.removeEventListener('abort', stop)
        // Native tells this once, so it is shown also when the chat was left meanwhile.
        if (regexTimedOut) noticeRegexTimeout()
        if (open) await halt('leave')
        page.stop()
    }
}

/** Shows what the end of a run leaves to the page, and throws what TypeScript throws unless something is left to send. */
function finish(end: InteractionEnd, isCurrent: () => boolean): Ended {
    if (isCurrent()) {
        applyScriptRedraws(end.redraw ?? [])
        showScriptErrors(language.risuNest.luaInputError, end.listenerNotice)
        if (end.timedOut) noticeScriptTimeout(false)
    }
    const failed = end.error !== undefined ? new Error(end.error) : end.failed !== undefined ? failure(end.failed) : undefined
    if (failed && !(end.sends?.length && isCurrent())) throw failed
    if (end.stopped || !isCurrent()) throw new ConversationSessionInactiveError()
    return { kind: 'ended', end, failed }
}

type Generation = Pick<CommandGeneration, 'signal' | 'reservation'>

/** Sends what the `/multisend` commands of a run left, one after another. A press reserves the generation for all of them. */
async function sendLeft(runtime: PersistentDataRuntime, selection: Selection, sends: readonly string[], generation: Generation | undefined): Promise<void> {
    if (!generation) {
        await nativeSendReleased(selection.characterId, selection.conversationId)
        // A reservation would end the opening of the chat that was asked for meanwhile.
        if (!isSelected(runtime, selection)) throw new ConversationSessionInactiveError()
        const controller = new AbortController()
        const reservation = await reserveUserGeneration(() => reserveGeneration(() => controller.abort()))
        if (!reservation) throw new Error(language.chatConversationActionFailed)
        try { return await sendLeft(runtime, selection, sends, { signal: controller.signal, reservation }) }
        finally { reservation.release() }
    }
    const { multiSend } = await import('./multiSend')
    for (const [index, text] of sends.entries()) {
        const target = runtime.captureSelectedConversationTarget()
        if (!target || generation.signal.aborted || !isSelected(runtime, selection)) throw new ConversationSessionInactiveError()
        let complete
        try { complete = await runtime.acquireCompleteConversation('chat-multisend', target) }
        catch (error) { throw error instanceof SelectedConversationPromotionStaleError ? new ConversationSessionInactiveError() : error }
        const releaseRest = index < sends.length - 1 ? holdFollowUp('multisend') : undefined
        try { if (await multiSend(text, generation, true) !== 'sent') throw new ConversationSessionInactiveError() }
        finally {
            releaseRest?.()
            complete.release()
        }
    }
}

interface InteractionOptions { readonly generation?: Generation; readonly effectivePresetId?: string }

/** Runs `interaction` natively in the selected conversation, or `declined` in its place where the native engine does not run it. */
async function perform<T>(interaction: ChatInteraction | InputInteraction, options: InteractionOptions,
    ended: (end: InteractionEnd) => T, declined: (name: string) => Promise<T>): Promise<T> {
    const runtime = getPersistentDataRuntime()
    const selection = runtime.captureSelectedConversationTarget()
    if (!selection) return declined('unavailable')
    const key = selectionKey(selection)
    if (usesTypeScript()) return declined('unavailable')
    const run = async (): Promise<Ended | { readonly kind: 'declined'; readonly value: T }> => {
        const decline = async (name: string) => ({ kind: 'declined' as const, value: await declined(name) })
        for (let attempt = 1; ; attempt++) {
            if (!isSelected(runtime, selection)) throw new ConversationSessionInactiveError()
            const effectivePresetId = options.effectivePresetId ?? getEffectivePresetId(getDatabase())
            if (!effectivePresetId) return decline('capture')
            const outcome = await runNative(runtime, selection, interaction, effectivePresetId, options.generation?.signal)
            if (outcome.kind === 'ended') return outcome
            if (outcome.kind === 'declined') {
                console.info('Native interaction declined', outcome.name)
                return decline(outcome.name)
            }
            if (outcome.reason === 'missing-character' || outcome.reason === 'missing-conversation') throw new ConversationSessionInactiveError()
            if (attempt === ATTEMPTS) throw new Error(language.chatConversationActionFailed, { cause: outcome.reason })
            if (outcome.reason === 'revision') await adoptNewerRevision(runtime)
        }
    }
    // The scripts of a composer send run at once, since they may wait for what a press writes.
    const result = await (interaction.kind === 'input' ? run() : inTurn(key, run))
    if (result.kind === 'declined') return result.value
    // The triggers of these sends take their own turn.
    if (result.end.sends?.length) await sendLeft(runtime, selection, result.end.sends, options.generation)
    if (result.failed) throw result.failed
    return ended(result.end)
}

const interact = (interaction: ChatInteraction, inTypeScript: (declined: string) => Promise<boolean>, options: InteractionOptions = {}) =>
    perform(interaction, options, end => end.ran, inTypeScript)

/**
 * Runs a trigger button, a Lua button or a Lua form of the message at `index`, and draws the message again where it
 * then is when something ran. Leaving or changing the conversation ends it without an error.
 */
export async function runChatInteraction(interaction: ChatInteraction, index: () => number,
    operations: SelectedConversationOperations | undefined): Promise<void> {
    try {
        const ran = await holdScriptRun(() => interact(interaction, declined => runInteractionInTypeScript(interaction, operations, declined)))
        if (ran) rebuildScriptDisplayRow(index())
    } catch (error) {
        if (!isConversationStop(error)) throw error
    }
}

/** Runs the manual triggers named `name`, for `/trigger` in the composer, which holds the generation reservation. */
export async function runTriggerCommand(name: string, generation: CommandGeneration | undefined): Promise<void> {
    await interact({ kind: 'trigger', name }, async declined => {
        const run = async () => {
            await runTriggerCommandInTypeScript(name, { generation }, declined)
            return true
        }
        // The app only says what was declined, for which it loads nothing.
        if (isTauri || !generation?.withCompleteConversation) return run()
        if (await generation.withCompleteConversation(run) === null) throw new ConversationSessionInactiveError()
        return true
    }, { generation })
}

/** The text the scripts of a composer send leave, or `declined` when nothing ran. */
export type InputInteractionOutcome = { readonly kind: 'ended'; readonly text: string } | { readonly kind: 'declined'; readonly name: string }

/** Runs the input trigger and the `editInput` listeners of a composer send, which holds the generation reservation, and sends what they ask for. */
export function runInputInteraction(text: string, generation: Generation | undefined, effectivePresetId?: string): Promise<InputInteractionOutcome> {
    return perform<InputInteractionOutcome>({ kind: 'input', text }, { generation, effectivePresetId },
        end => ({ kind: 'ended', text: end.text ?? text }), async name => ({ kind: 'declined', name }))
}
