import { get } from 'svelte/store'
import { createLiveChatParserIndirections, planChatParserHistory } from '../chatParserHistory'
import { hasCbsSyntax } from '../parser/cbsSyntax'
import type { Database } from '../storage/database.svelte'
import { isMetadataOnlySelectedConversation } from '../storage/selectedConversationLifecycle'
import { selectedCharID } from '../stores.svelte'
import { trackToggleValues } from '../toggleDefinitions'
import { getPersonaPrompt, getUserName } from '../util'
import { evaluateTexts, selectedTextTarget, type TextOptions } from './textService'

/**
 * `risuChatParser` for each text that has CBS; the others come back as they are. An effect or a template that calls this
 * runs again when a record the texts can show changes, although another engine reads the records.
 */
export async function expandTexts(texts: string[], target = selectedTextTarget(), options?: TextOptions): Promise<string[]> {
    const positions = [...texts.keys()].filter((position) => hasCbsSyntax(texts[position]))
    if (!positions.length) return texts
    const sources = positions.map((position) => texts[position])
    trackInputs(sources, target.database)
    const evaluated = await evaluateTexts(sources.map((text) => ({ text })), target, options)
    const expanded = [...texts]
    evaluated.forEach(({ text }, index) => { expanded[positions[index]] = text })
    return expanded
}

const readAll = (values?: object) => { for (const name in values) void (values as Record<string, unknown>)[name] }

/** Reads the settings, the character, the variables and the messages that CBS in `sources` can show, not each asset and lore entry. */
function trackInputs(sources: string[], database: Database): void {
    const persona = getPersonaPrompt()
    void [getUserName(), database.mainPrompt, database.jailbreak, database.globalNote, database.jailbreakToggle, database.aiModel,
        database.subModel, database.maxContext, database.templateDefaultVariables, database.moduleIntergration]
    trackToggleValues(database)
    readAll(database.enabledModules)
    const character = database.characters?.[get(selectedCharID)]
    const chat = character?.chats?.[character.chatPage]
    if (!chat) return
    void [character.name, character.nickname, character.defaultVariables, character.firstMessage, character.alternateGreetings?.[chat.fmIndex],
        character.globalLore?.length, character.emotionImages?.length, character.additionalAssets?.length, chat.localLore?.length]
    readAll(character.modules)
    readAll(chat.modules)
    readAll(chat.scriptstate)
    const plan = planChatParserHistory({ source: sources, indirections: createLiveChatParserIndirections(database, character, chat, persona) }, 'editor-count')
    // A window over the conversation has a reader of its own, which gives the caller another history when a row changes.
    if (isMetadataOnlySelectedConversation(chat)) return
    if (!plan.requiresFullHistory && !plan.absoluteMessageIndices.length && !plan.requirements.length) return
    const { message } = chat
    const rows = plan.requiresFullHistory ? message
        : [...plan.absoluteMessageIndices.map((index) => message[index]), message.at(-1), message.findLast(({ role }) => role === 'char')]
    for (const row of rows) void [row?.role, row?.data]
}
