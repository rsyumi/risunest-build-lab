import { get } from 'svelte/store'
import { untilAborted } from '../abortSignals'
import { displayRecoveryTarget, isDisplayRecoveryMarked } from '../displayRecovery.svelte'
import { Mutex } from '../mutex'
import type { NativeDisplayRunner, NativeDisplayVariable } from '../parser/nativeDisplayRender'
import { setChatVarOnConversation } from '../parser/chatVar.svelte'
import type { simpleCharacterArgument } from '../parser/parser.svelte'
import { pluginV2 } from '../plugins/plugins.svelte'
import type { ActiveConversationPin } from '../storage/activeConversationSession'
import { getCurrentCharacter, getDatabase, type character } from '../storage/database.svelte'
import { getStartupExclusions } from '../storage/deviceSettings'
import { isStartupExcluded } from '../storage/recoveryMode.svelte'
import { CurrentTriggerIdStore, selectedCharID } from '../stores.svelte'
import { getUserIcon } from '../util'
import { editDisplayRow, type DisplayOwner } from './displayRowEdits'
import { matchDynamicAssets } from './dynamicAssets'
import { getModuleAssets, getModuleRegexScripts, getModuleTriggers } from './modules'
import { findCharacterById } from './scriptCharacterLookup'
import { captureDisplayOwner } from './scriptConversationOwner'
import { recordDisplayEmotions } from './scriptEmotion'
import { noticeDisplayRegexTimeout, noticeDisplayScriptsLeftOut, noticeScriptTimeout } from './scriptTimeoutNotice'
import type { ProcessScriptCaptureContext, ProcessScriptOptions } from './scripts'

// Native display passes of the open conversation that can change it run one at a time, so that each reads what the last one wrote.
let displayTurns: { conversation: string, mutex: Mutex } | undefined

/** Whether a script, trigger, listener or plugin of the character, its modules or the preset can run on a displayed text. */
export function hasDisplayScripts(char: character | simpleCharacterArgument, context?: ProcessScriptCaptureContext): boolean {
    if (pluginV2.editdisplay.size > 0) return true
    const regex = [context?.presetRegex ?? getDatabase().presetRegex, char.customscript, context?.moduleRegexScripts ?? getModuleRegexScripts()]
    if (regex.some((scripts) => scripts?.some((script) => script?.type === 'editdisplay'))) return true
    return hasDisplayTriggers(char, context)
}

function hasDisplayTriggers(char: character | simpleCharacterArgument, context?: ProcessScriptCaptureContext): boolean {
    const triggers = [char.triggerscript, ...(context ? context.parserContext.modules.map((module) => module?.trigger) : [getModuleTriggers()])]
    return triggers.some((list) => list?.some((trigger) => {
        const first = trigger?.effect?.[0]?.type
        return trigger?.type === 'display' || first === 'triggerlua' || first === 'triggercode'
    }))
}

/** Only plain replacements can produce the same image independently of the conversation. */
export function staticImageRules(char: character | simpleCharacterArgument, context: ProcessScriptCaptureContext) {
    if (context.parserContext.displayHistory?.pass !== 'live' || context.transientReply
        || pluginV2.editdisplay.size > 0 || hasDisplayTriggers(char, context) || char.emotionImages?.length
        || (context.dynamicAssets && context.dynamicAssetsEditDisplay)
        || isStartupExcluded('regex', getStartupExclusions())
        || isDisplayRecoveryMarked(displayRecoveryTarget(() => getCurrentCharacter(), char.chaId))) return
    const rules: (string | boolean | undefined)[] = []
    for (const list of [context.presetRegex, char.customscript, context.moduleRegexScripts]) {
        for (const script of list ?? []) {
            if (script?.type !== 'editdisplay') continue
            if (typeof script.in !== 'string' || typeof script.out !== 'string'
                || script.ableFlag && /[^gimsuyd]/.test(script.flag ?? '')
                || script.out.startsWith('@@')) return
            rules.push(script.in, script.out, script.ableFlag, script.flag)
        }
    }
    return rules
}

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
    // The conversation does not hold a streaming reply yet.
    const streaming = options.captureContext?.transientReply === true
    const selected = () => captureDisplayOwner(char, run.characterId, run.conversationId)
    // The conversation can change between complete and partly loaded while the pass waits.
    const current = () => {
        options.signal?.throwIfAborted()
        return selected()
    }
    options.signal?.throwIfAborted()
    const owner = live ? current() : undefined
    const displayRecovery = isDisplayRecoveryMarked(displayRecoveryTarget(() => getCurrentCharacter(), char.chaId))
    const plugins = live && !displayRecovery ? [...pluginV2.editdisplay] : []
    let pluginIndex = 0
    let compatibilityPin: ActiveConversationPin | undefined
    let runningHook: Promise<string | null | undefined> | undefined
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
                runningHook = Promise.resolve(plugin(text))
                // A hook that does not answer must not keep the finished reply from its own display.
                const answer = await (streaming && options.signal ? untilAborted(runningHook, options.signal) : runningHook) ?? text
                runningHook = undefined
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
        if (result.regexTimedOut) noticeDisplayRegexTimeout(run.characterId, run.conversationId)
        if (result.skipped?.some((step) => step !== 'regex')) noticeDisplayScriptsLeftOut(run.characterId, run.conversationId)
        commit(result.variables)
        // Each @@inject targets this same row. Its final value is one edit.
        const injected = result.edits.at(-1)
        if (live && injected && !streaming) await editDisplayRow(selected, run, injected.data, options)
        if (result.emotions.length > 0 || char.emotionImages?.length) {
            const emotions = result.emotions.map(([name, image]): [string, string, number] => [name, image, Date.now()])
            recordDisplayEmotions(char.chaId, run.conversationId, run.index, data, emotions, options.rowPart, run.history.capture()?.history.totalMessages)
        }
        const text = result.dynamicAssets
            ? await matchDynamicAssets(char, result.text, options.captureContext?.moduleAssets ?? getModuleAssets(), new Map(), options.signal)
            : result.text
        return { data: text, emoChanged: result.emotions.length > 0 }
    } finally {
        const release = () => compatibilityPin?.release()
        // The hook may still read the whole conversation.
        if (runningHook) void runningHook.then(release, release)
        else release()
    }
}

/** Display writes neither end a send nor render the rows again. */
function setDisplayVariables({ chat, session }: DisplayOwner, variables: NativeDisplayVariable[]) {
    if (session && !session.isTransactionActive) {
        session.updateChatVariables(new Map(variables.map(({ name, value }) => [name, value as string])), { origin: 'display' })
        return
    }
    for (const { name, value } of variables) setChatVarOnConversation(chat, name, value as string)
}

/** The inlay a listener shows for `getCharacterImage` and `getPersonaImage`, or no text without an image. */
async function displayAvatar(kind: 'character' | 'persona', characterId: string): Promise<string> {
    const name = kind === 'persona' ? getUserIcon() : findCharacterById(getDatabase().characters, characterId, get(selectedCharID))?.image
    if (!name) return ''
    const [{ readImage }, { writeInlayImage }] = await Promise.all([import('../globalApi.svelte'), import('./files/inlays')])
    return `{{inlayed::${await writeInlayImage(new Image(), { name, id: name, data: await readImage(name) })}}}`
}
