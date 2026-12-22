import { invoke } from '@tauri-apps/api/core'
import { language } from '../../lang'
import { alertStore } from '../alert'
import type { SelectedConversationOperations } from '../selectedConversationOperations'
import { ConversationSessionInactiveError } from '../storage/activeConversationSession'
import { getDatabase } from '../storage/database.svelte'
import { getEffectivePresetId } from '../storage/effectiveIdentityState'
import { NATIVE_GENERATION_STATUS_WAIT_CAP_MS } from '../storage/nativeGeneration'
import { runNativeScriptCommand, type NativeScriptCommitted } from '../storage/nativeScriptCommit'
import type { PersistentDataRuntime } from '../storage/persistentDataRuntime'
import { getPersistentDataRuntime } from '../storage/persistentDataRuntime.svelte'
import { CurrentTriggerIdStore } from '../stores.svelte'
import { isConversationStop } from './conversationStop'
import { holdScriptRun } from './generationBackground'
import { runInteractionInTypeScript, runTriggerCommandInTypeScript, usesTypeScript } from './interactionFallback'
import { captureNativeHost, capturePreparingProviders, templateMonthNames } from './nativeHostCapture'
import { endNativeInputHost, startNativeInteractionHost } from './nativePluginHost'
import { unsupportedInteractionMessage } from './nativeRefusalMessage'
import { applyScriptRedraws, rebuildScriptDisplayRow } from './scriptDisplayRefresh'
import { noticeScriptTimeout } from './scriptTimeoutNotice'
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
    /** The text the script or trigger threw. */
    readonly error?: string
    /** The native name of a failure after the run already stored, showed or requested something. */
    readonly failed?: string
    /** The messages to draw again by the index the script gave, or `null` for every message. */
    readonly redraw?: readonly (number | string | null)[]
    /** The text of a composer send as its listeners left it. */
    readonly text?: string
    /** An `editInput` listener failed. */
    readonly listenerFailed?: boolean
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
type Outcome = { readonly kind: 'ended'; readonly end: InteractionEnd } | Extract<NativeInteractionReply, { kind: 'declined' | 'stale' }>

const COMMAND = 'native_script_interaction'
const STATUS = 'native_script_interaction_status'
/** Tries of a start or a segment, each on the revision another writer left. */
const ATTEMPTS = 8
const isolatedSurrogate = /[\uD800-\uDFFF]/u

const turns = new Map<string, Promise<void>>()

/** Runs a conversation's interactions one after another. Leaving the conversation starts a new line. */
async function inTurn<T>(selection: Selection, run: () => Promise<T>): Promise<T> {
    const key = JSON.stringify([selection.characterId, selection.conversationId, selection.navigationGeneration])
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
async function ask(command: string, payload: Record<string, unknown>): Promise<NativeInteractionReply> {
    try { return await invoke<NativeInteractionReply>(command, payload) }
    catch { return await invoke<NativeInteractionReply>(command, payload) }
}

function failure(name: unknown): Error {
    console.error('Native interaction', name)
    return new Error(unsupportedInteractionMessage(typeof name === 'string' ? name : undefined), { cause: name })
}

function captureHost() {
    return {
        ...captureNativeHost(undefined, 'send', true),
        monthNames: templateMonthNames(),
        httpErrorPrefix: language.errors.httpError,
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
    const status = (halt: 'stop' | 'leave' | null, waitMs = 0) => ask(STATUS, { operation, halt, waitMs })
    const store = async (step: () => object): Promise<NativeInteractionReply> => {
        // A native send holds the conversation until its reply is stored.
        if (await runtime.waitForNativeGenerationTarget(selection) === 'fenced') throw new ConversationSessionInactiveError()
        requireCurrent()
        let expectedRevision: number | null = null
        let result
        try {
            result = await runNativeScriptCommand<NativeInteractionReply>(runtime, selection, async call => {
                requireCurrent()
                const request = { operation, characterId, conversationId, expectedRevision: call.expectedRevision,
                    libraryIdentity: call.libraryIdentity, bindingAuthority: call.bindingAuthority, step: step() }
                expectedRevision = call.expectedRevision
                return ask(COMMAND, { request })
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

    if (interaction.kind === 'trigger') CurrentTriggerIdStore.set(interaction.id || null)
    const host = captureHost()
    const action = interaction.kind === 'form' ? { ...interaction, meta: JSON.stringify(interaction.meta) } : interaction
    const page = startNativeInteractionHost(operation, {
        target: { characterId, conversationId },
        avatarTarget: { characterId, assertCurrent: requireCurrent },
        preparingProviders: capturePreparingProviders(host.plugins),
    })
    // A pump that fails ends the run's calls lost, so the run still ends.
    page.finished.catch(() => endNativeInputHost(operation, 'close')).catch(() => {})
    const stop = () => { status('stop').catch(() => {}) }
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
                reply = await store(() => ({ kind: 'commit', segment }))
            } else if (reply.kind === 'pending' || reply.kind === 'committed') {
                reply = await status(null, NATIVE_GENERATION_STATUS_WAIT_CAP_MS)
                requireCurrent()
            } else throw failure(reply)
        }
    } finally {
        signal?.removeEventListener('abort', stop)
        if (open) await status('leave').catch(() => {})
        page.stop()
    }
}

/** Shows what the end of a run leaves to the page, and throws what TypeScript throws. */
function finish(end: InteractionEnd, isCurrent: () => boolean): Outcome {
    if (isCurrent()) {
        applyScriptRedraws(end.redraw ?? [])
        if (end.timedOut) noticeScriptTimeout(false)
        if (end.listenerFailed) alertStore.set({ type: 'error', msg: language.risuNest.luaInputError })
    }
    if (end.error !== undefined) throw new Error(end.error)
    if (end.failed !== undefined) throw failure(end.failed)
    if (end.stopped || !isCurrent()) throw new ConversationSessionInactiveError()
    return { kind: 'ended', end }
}

interface InteractionOptions { readonly reserved?: boolean; readonly signal?: AbortSignal }

/** Runs `interaction` natively in the selected conversation, or `declined` in its place where the native engine does not run it. */
async function perform<T>(interaction: ChatInteraction | InputInteraction, options: InteractionOptions,
    ended: (end: InteractionEnd) => T, declined: (name: string) => Promise<T>): Promise<T> {
    const runtime = getPersistentDataRuntime()
    const selection = runtime.captureSelectedConversationTarget()
    if (!selection || usesTypeScript(runtime, selection, !!options.reserved)) return declined('unavailable')
    return inTurn(selection, async () => {
        const text = interaction.kind === 'trigger' ? interaction.name + (interaction.id ?? '')
            : interaction.kind === 'input' ? interaction.text : interaction.data
        for (let attempt = 1; ; attempt++) {
            if (!isSelected(runtime, selection)) throw new ConversationSessionInactiveError()
            const effectivePresetId = getEffectivePresetId(getDatabase())
            // A command string cannot carry a lone surrogate.
            if (!effectivePresetId || isolatedSurrogate.test(text)) return declined('capture')
            const outcome = await runNative(runtime, selection, interaction, effectivePresetId, options.signal)
            if (outcome.kind === 'ended') return ended(outcome.end)
            if (outcome.kind === 'declined') {
                console.info('Native interaction declined', outcome.name)
                return declined(outcome.name)
            }
            if (outcome.reason === 'missing-character' || outcome.reason === 'missing-conversation') throw new ConversationSessionInactiveError()
            if (attempt === ATTEMPTS) throw new Error(language.chatConversationActionFailed, { cause: outcome.reason })
        }
    })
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
        if (!generation?.withCompleteConversation) return run()
        if (await generation.withCompleteConversation(run) === null) throw new ConversationSessionInactiveError()
        return true
    }, { reserved: true, signal: generation?.signal })
}

/** The text the scripts of a composer send leave, or `declined` when nothing ran. */
export type InputInteractionOutcome = { readonly kind: 'ended'; readonly text: string } | { readonly kind: 'declined'; readonly name: string }

/** Runs the input trigger and the `editInput` listeners of a composer send, which holds the generation reservation. */
export function runInputInteraction(text: string, signal?: AbortSignal): Promise<InputInteractionOutcome> {
    return perform<InputInteractionOutcome>({ kind: 'input', text }, { reserved: true, signal },
        end => ({ kind: 'ended', text: end.text ?? text }), async name => ({ kind: 'declined', name }))
}
