import { invoke } from '@tauri-apps/api/core'
import { get } from 'svelte/store'
import { language } from '../../lang'
import { isTauri } from '../platform'
import { capturePluginParticipation, pluginV2 } from '../plugins/plugins.svelte'
import { localTimeZone } from '../process/nativeHostCapture'
import { endNativeInputHost, startNativeInputHost } from '../process/nativePluginHost'
import { CharEmotion, DBState } from '../stores.svelte'
import { getDeviceSettings, getNativeOllamaGeneration, getStartupExclusions } from './deviceSettings'
import { getEffectivePresetId } from './effectiveIdentityState'
import { runNativeScriptCommand, type NativeScriptTarget } from './nativeScriptCommit'
import type { PersistentDataRuntime } from './persistentDataRuntime'
import { isStartupExcluded } from './recoveryMode.svelte'

/** The WebView state the native input stage reads. */
export interface NativeInputHost {
    readonly timeZone: { readonly transitions: readonly (readonly [number, number])[]; readonly end: number }
    /** A recovery start keeps regex off. */
    readonly regexExcluded: boolean
    readonly plugins: { readonly settled: boolean; readonly editInput: number }
}

/** `native_script_input`'s reply. */
export type NativeInputReply =
    | { readonly kind: 'committed'; readonly revision: number; readonly affectedUnitKeys: readonly string[];
        readonly emotions: readonly (readonly [string, string])[] }
    | { readonly kind: 'unchanged'; readonly revision: number }
    | { readonly kind: 'declined'; readonly name: string }
    | { readonly kind: 'stale'; readonly reason: string }
    /** `message` is the text TypeScript shows, in place of the name. */
    | { readonly kind: 'failed'; readonly name: string; readonly message?: string }
    /** The `handlers` call's reply: the text the `editinput` plugin handlers returned. */
    | { readonly kind: 'chained'; readonly text: string }
    /** The send stopped and nothing was written; `emotions` as in `committed`. */
    | { readonly kind: 'cancelled'; readonly emotions: readonly (readonly [string, string])[] }

export interface NativeInputSubmit {
    readonly target: NativeScriptTarget
    /** The character the input is for, whose emotions a matched `@@emo` rule sets. */
    readonly character: { readonly chaId: string; readonly type?: string }
    /** The composer text with its `{{inlayed::<file>}}` suffixes. */
    readonly text: string
    readonly effectivePresetId: string
    /** The send's history window; null reads the whole conversation. */
    readonly historyWindow: { readonly multiplier: number } | null
    readonly host: NativeInputHost
    /** The send's Stop, which withdraws a plugin handler call no handler has received yet. */
    readonly signal?: AbortSignal
    /** Whether the send stopped or left the conversation, which ends it once the plugin handlers ran. */
    readonly stopped?: () => boolean
}

export type NativeInputOutcome =
    /** The input is in the conversation, or a blank input added nothing: send without the TypeScript input stage. */
    | { readonly kind: 'stored' }
    /** Nothing ran: the TypeScript input stage runs. */
    | { readonly kind: 'declined'; readonly name: string }
    /**
     * The submit ends. `stored` says the input reached the conversation, so the composer is cleared;
     * otherwise it keeps its text. `message` is shown when set.
     */
    | { readonly kind: 'ended'; readonly stored: boolean; readonly message: string | null }

const COMMAND = 'native_script_input'

function failureMessage(name: string): string {
    return `Native generation input: ${name}`
}

function errorName(error: unknown): string {
    if (typeof error === 'string') {
        try { error = JSON.parse(error) } catch { return error as string }
    }
    if (error && typeof error === 'object' && 'message' in error && typeof error.message === 'string') return error.message
    return 'unknown'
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

/**
 * Runs the input stage of a submit natively and adopts its commit before the send reserves. A lost
 * reply is asked for again under the same request ID, which returns the first call's reply.
 */
export async function runNativeInput(runtime: PersistentDataRuntime, submit: NativeInputSubmit): Promise<NativeInputOutcome> {
    const { characterId, conversationId } = submit.target
    // The TypeScript stage waits for a native generation that still holds the target.
    if (runtime.getNativeGenerationGuards().some(entry => entry.characterId === characterId && entry.conversationId === conversationId)) {
        return { kind: 'declined', name: 'generation-guard' }
    }
    // `processScript` calls the `editinput` plugin handlers for an input that is not blank.
    if (submit.host.plugins.editInput > 0 && submit.text !== '') return runWithHandlers(runtime, submit)
    return runStage(runtime, submit, submit.text)
}

const ended = (message: string | null): NativeInputOutcome => ({ kind: 'ended', stored: false, message })

/**
 * The stage over `text`: the whole stage, or after the plugin handlers ran, the rest over their text (`chained`), or
 * for a stopped send only its `@@emo` matches (`stopped`).
 */
async function runStage(runtime: PersistentDataRuntime, submit: NativeInputSubmit, text: string,
    phase?: 'chained' | 'stopped'): Promise<NativeInputOutcome> {
    const { characterId, conversationId } = submit.target
    for (let attempt = 1; ; attempt++) {
        const requestId = crypto.randomUUID()
        let expectedRevision: number | null = null
        let result
        try {
            result = await runNativeScriptCommand<NativeInputReply>(runtime, submit.target, async (call) => {
                expectedRevision = call.expectedRevision
                const request = {
                    requestId, characterId, conversationId, expectedRevision: call.expectedRevision,
                    libraryIdentity: call.libraryIdentity, bindingAuthority: call.bindingAuthority,
                    effectivePresetId: submit.effectivePresetId, text, historyWindow: submit.historyWindow,
                    host: submit.host, ...(phase && { phase }),
                }
                try {
                    return await invoke<NativeInputReply>(COMMAND, { request })
                } catch {
                    return await invoke<NativeInputReply>(COMMAND, { request })
                }
            })
        } catch (error) {
            if (expectedRevision === null) throw error
            // Whether the request committed is unknown, so a refresh loads what the store holds.
            if (phase !== 'stopped') runtime.markCommittedWorkingSetRefreshRequired(expectedRevision, error)
            return ended(failureMessage(errorName(error)))
        }
        const { reply, adoption } = result
        switch (reply.kind) {
            case 'committed':
                // The commit went into a library this WebView no longer shows.
                if (!adoption || adoption.kind === 'stale') return ended(null)
                recordEmotions(submit.character, reply.emotions)
                // A refresh loads the commit; the send waits for the user.
                return adoption.kind === 'adopted' ? { kind: 'stored' } : { kind: 'ended', stored: true, message: null }
            case 'unchanged':
                return { kind: 'stored' }
            case 'declined':
                // Once the plugin handlers ran, the TypeScript stage would run them again.
                return phase ? ended(failureMessage(reply.name)) : { kind: 'declined', name: reply.name }
            case 'stale':
                // A history window is read again once after another revision landed first.
                if (reply.reason === 'revision' && attempt === 1) continue
                return ended(language.chatConversationActionFailed)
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

/** Serves the `handlers` call until it answers. Stop withdraws it while no handler has received it. */
async function serveHandlers(operation: string, reply: Promise<NativeInputReply>, signal?: AbortSignal): Promise<NativeInputReply> {
    const host = startNativeInputHost(operation)
    const withdraw = () => { endNativeInputHost(operation, 'withdraw').catch(() => {}) }
    signal?.addEventListener('abort', withdraw, { once: true })
    if (signal?.aborted) withdraw()
    // A pump that fails ends the call lost, so the reply still comes.
    host.finished.catch(() => endNativeInputHost(operation, 'close')).catch(() => {})
    try {
        return await reply
    } finally {
        signal?.removeEventListener('abort', withdraw)
        host.stop()
    }
}

/**
 * The stage with `editinput` plugin handlers, which run in this WebView: the `handlers` call decides the declines and
 * then calls them through the native host port, served after the paused writes end, so a handler that saves is not
 * held behind them. The rest of the stage runs over their text in a second call, under its own pause.
 */
async function runWithHandlers(runtime: PersistentDataRuntime, submit: NativeInputSubmit): Promise<NativeInputOutcome> {
    const { characterId, conversationId } = submit.target
    for (let attempt = 1; ; attempt++) {
        if (submit.stopped?.()) return ended(null)
        const operation = crypto.randomUUID()
        let handlers: Promise<NativeInputReply> | undefined
        await runNativeScriptCommand<{ readonly kind: 'started' }>(runtime, submit.target, async (call) => {
            handlers = invoke<NativeInputReply>(COMMAND, { request: {
                requestId: operation, characterId, conversationId, expectedRevision: call.expectedRevision,
                libraryIdentity: call.libraryIdentity, bindingAuthority: call.bindingAuthority,
                effectivePresetId: submit.effectivePresetId, text: submit.text, historyWindow: submit.historyWindow,
                host: submit.host, phase: 'handlers',
            } })
            // Awaited once the pause ends.
            handlers.catch(() => {})
            return { kind: 'started' }
        })
        let reply: NativeInputReply
        try {
            reply = await serveHandlers(operation, handlers!, submit.signal)
        } catch (error) {
            // The `handlers` call writes nothing.
            return ended(failureMessage(errorName(error)))
        }
        switch (reply.kind) {
            case 'chained':
                // `processScript` runs every handler and regex after Stop, and the send then ends without appending.
                if (submit.stopped?.()) {
                    await runStage(runtime, submit, reply.text, 'stopped').catch(() => undefined)
                    return ended(null)
                }
                return runStage(runtime, submit, reply.text, 'chained')
            case 'declined':
                return { kind: 'declined', name: reply.name }
            case 'stale':
                if (reply.reason === 'revision' && attempt === 1) continue
                return ended(language.chatConversationActionFailed)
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
    return {
        timeZone: localTimeZone(now),
        regexExcluded: isStartupExcluded('regex', getStartupExclusions()),
        plugins: { settled: capturePluginParticipation().settled, editInput: pluginV2.editinput.size },
    }
}

/** Whether the input stage runs natively here: where the native send runs. */
export function nativeInputAvailable(): boolean {
    return isTauri && getNativeOllamaGeneration()
}

/**
 * The input stage of a chat-screen submit, run natively where the native send runs. Anywhere else,
 * and for a slash command, it is `declined` and the TypeScript stage runs.
 */
export async function submitNativeInput(runtime: PersistentDataRuntime,
    submit: Pick<NativeInputSubmit, 'target' | 'character' | 'text' | 'signal' | 'stopped'> & { readonly historyWindow: boolean }): Promise<NativeInputOutcome> {
    if (!nativeInputAvailable()) return { kind: 'declined', name: 'unavailable' }
    if (submit.text.startsWith('/')) return { kind: 'declined', name: 'command' }
    const effectivePresetId = getEffectivePresetId(DBState.db)
    if (!effectivePresetId) return { kind: 'declined', name: 'preset' }
    return runNativeInput(runtime, {
        ...submit, effectivePresetId, host: captureNativeInputHost(),
        historyWindow: submit.historyWindow ? { multiplier: getDeviceSettings().generationHistoryLimitMultiplier } : null,
    })
}
