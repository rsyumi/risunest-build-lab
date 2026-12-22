import { get } from 'svelte/store'
import { displayRecoveryTarget, isDisplayRecoveryMarked } from '../displayRecovery.svelte'
import { Mutex } from '../mutex'
import type { NativeDisplayRunner, NativeDisplayVariable } from '../parser/nativeDisplayRender'
import { setChatVarOnConversation } from '../parser/chatVar.svelte'
import type { simpleCharacterArgument } from '../parser/parser.svelte'
import { pluginV2 } from '../plugins/plugins.svelte'
import { ConversationSessionInactiveError, type ActiveConversationPin } from '../storage/activeConversationSession'
import { getCurrentCharacter, getDatabase, type character, type Chat, type Message } from '../storage/database.svelte'
import { getStartupExclusions } from '../storage/deviceSettings'
import { getPersistentDataRuntime } from '../storage/persistentDataRuntime.svelte'
import { isStartupExcluded } from '../storage/recoveryMode.svelte'
import { isMetadataOnlySelectedConversation } from '../storage/selectedConversationLifecycle'
import { CurrentTriggerIdStore, selectedCharID } from '../stores.svelte'
import { getUserIcon } from '../util'
import { matchDynamicAssets } from './dynamicAssets'
import { findActiveHistoryWindow, getHistoryMessage } from './historyWindowIndex'
import { writeHistoryWindowMessage } from './historyWindowWrite'
import { getModuleAssets } from './modules'
import { findCharacterById } from './scriptCharacterLookup'
import { captureScriptConversationOwner, type ScriptConversationOwner } from './scriptConversationOwner'
import { createScriptConversationAccess } from './scriptConversationAccess'
import { recordScriptEmotion } from './scriptEmotion'
import { noticeScriptTimeout } from './scriptTimeoutNotice'
import type { ProcessScriptOptions } from './scripts'

// Native display passes of the open conversation that can change it run one at a time, so that each reads what the last one wrote.
let displayTurns: { conversation: string, mutex: Mutex } | undefined

/** The display scripts in the app core. It reads the conversation itself, so a pass it cannot run never moves here. */
export async function processNativeDisplay(
    char: character | simpleCharacterArgument,
    data: string,
    options: ProcessScriptOptions,
    run: NativeDisplayRunner,
) {
    if (run.history.pass !== 'ordered') return runNativeDisplay(char, data, options, run)
    const conversation = JSON.stringify([run.characterId, run.conversationId])
    if (displayTurns?.conversation !== conversation) displayTurns = { conversation, mutex: new Mutex() }
    return displayTurns.mutex.runExclusive(() => runNativeDisplay(char, data, options, run))
}

async function runNativeDisplay(
    char: character | simpleCharacterArgument,
    data: string,
    options: ProcessScriptOptions,
    run: NativeDisplayRunner,
) {
    const live = run.history.pass !== 'detached'
    // The conversation can change between complete and partly loaded while the pass waits.
    const current = () => {
        options.signal?.throwIfAborted()
        const owner = captureScriptConversationOwner(char)
        const { chat } = owner
        if (owner.selectedCharacterId !== run.characterId || chat?.id !== run.conversationId) throw new ConversationSessionInactiveError()
        return { ...owner, chat }
    }
    options.signal?.throwIfAborted()
    const owner = live ? current() : undefined
    const displayRecovery = isDisplayRecoveryMarked(displayRecoveryTarget(() => getCurrentCharacter(), char.chaId))
    const plugins = live && !displayRecovery ? [...pluginV2.editdisplay] : []
    let pluginIndex = 0
    let compatibilityPin: ActiveConversationPin | undefined
    const commit = (variables: NativeDisplayVariable[] = []) => {
        if (live && variables.length) setDisplayVariables(current(), variables)
    }
    try {
        const result = await run({
            live,
            scripts: {
                regexExcluded: isStartupExcluded('regex', getStartupExclusions()),
                displayRecovery,
                pluginEditDisplay: plugins.length,
            },
            previousId: live ? get(CurrentTriggerIdStore) : options.captureContext?.parserContext.triggerId,
            scriptstate: owner && { ...owner.chat.scriptstate },
            requestedAt: options.displayRequestOrder,
            commit,
            avatar: (kind) => displayAvatar(kind, run.characterId),
            plugin: async (text) => {
                const plugin = plugins[pluginIndex++]
                if (!plugin) throw new Error('Unexpected display plugin')
                const { chat, session } = current()
                compatibilityPin ??= session?.acquirePin('compatibility')
                // A plugin hook can read chat variables without notice.
                options.variableReads?.markUntracked()
                const before = { ...chat.scriptstate }
                const answer = await plugin(text) ?? text
                const after = { ...current().chat.scriptstate }
                const variables: [string, string | null][] = []
                for (const key of new Set([...Object.keys(before), ...Object.keys(after)])) {
                    if (!key.startsWith('$') || after[key] === before[key]) continue
                    variables.push([key.slice(1), after[key] == null ? null : String(after[key])])
                }
                return { text: answer, variables }
            },
        })
        options.signal?.throwIfAborted()
        if (!result) return { data, emoChanged: false }
        for (const key of result.reads) options.variableReads?.note(key)
        if (result.untracked) options.variableReads?.markUntracked()
        if (result.skipped?.length) console.warn('Display steps left out:', result.skipped)
        if (result.timedOut) noticeScriptTimeout(true)
        commit(result.variables)
        // Each @@inject targets this same row. Its final value is one edit.
        const injected = result.edits.at(-1)
        if (live && injected) await editDisplayRow(current(), run, injected.data, options)
        for (const [name, image] of result.emotions) recordScriptEmotion(char.chaId, [name, image, Date.now()])
        const text = result.dynamicAssets
            ? await matchDynamicAssets(char, result.text, options.captureContext?.moduleAssets ?? getModuleAssets(), new Map(), options.signal)
            : result.text
        return { data: text, emoChanged: result.emotions.length > 0 }
    } finally {
        compatibilityPin?.release()
    }
}

type DisplayOwner = ScriptConversationOwner & { chat: Chat }

/** Display writes neither end a send nor render the rows again. */
function setDisplayVariables({ chat, session }: DisplayOwner, variables: NativeDisplayVariable[]) {
    if (session && !session.isTransactionActive) {
        session.updateChatVariables(new Map(variables.map(({ name, value }) => [name, value as string])), { origin: 'display' })
        return
    }
    for (const { name, value } of variables) setChatVarOnConversation(chat, name, value as string)
}

/** Writes the `@@inject` text of a row, unless the row has changed since the view asked for its display. */
async function editDisplayRow({ chat, database, session, selectedCharacterId }: DisplayOwner, run: NativeDisplayRunner, data: string, options: ProcessScriptOptions) {
    const { index, message } = run
    const shown = (row: Readonly<Message> | undefined) =>
        !!row && (!message || (row.chatId === message.chatId && row.data === message.data))
    if (session) {
        if (!shown(getHistoryMessage(chat, index))) return
        const access = createScriptConversationAccess(chat, database, { origin: 'display', onCommitted: options.onConversationCommit })
        if (!access) throw new ConversationSessionInactiveError()
        access.editMessage(index, (row) => { row.data = data })
        access.commit()
        return
    }
    const window = findActiveHistoryWindow(selectedCharacterId, chat.id)
    if (window && index >= window.absoluteStartIndex) {
        if (!writeHistoryWindowMessage(window, index, (row) => shown(row) ? { ...row, data } : row)) throw new ConversationSessionInactiveError()
        return
    }
    if (!isMetadataOnlySelectedConversation(chat)) {
        const row = getHistoryMessage(chat, index)
        if (shown(row)) row!.data = data
        return
    }
    const runtime = getPersistentDataRuntime()
    const target = runtime.captureSelectedConversationTarget()
    const row = runtime.getActiveConversationViewportSource()?.snapshot().rowAt(index)?.message ?? message
    if (!target || !shown(row)) return
    const controller = await runtime.captureWindowedMessageMutation(target, index, row!)
    try {
        if (!options.signal?.aborted) controller?.bindTarget?.(0)?.replace({ ...row!, data })
    } finally {
        controller?.release()
    }
}

/** The inlay a listener shows for `getCharacterImage` and `getPersonaImage`, or no text without an image. */
async function displayAvatar(kind: 'character' | 'persona', characterId: string): Promise<string> {
    const name = kind === 'persona' ? getUserIcon() : findCharacterById(getDatabase().characters, characterId, get(selectedCharID))?.image
    if (!name) return ''
    const [{ readImage }, { writeInlayImage }] = await Promise.all([import('../globalApi.svelte'), import('./files/inlays')])
    return `{{inlayed::${await writeInlayImage(new Image(), { name, id: name, data: await readImage(name) })}}}`
}
