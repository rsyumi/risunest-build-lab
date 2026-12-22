import { createLiveChatParserIndirections, planChatParserHistory, type CbsHistoryPlan } from '../../ts/chatParserHistory'
import type { character, Database } from '../../ts/storage/database.svelte'
import { isMetadataOnlySelectedConversation } from '../../ts/storage/selectedConversationLifecycle'
import { missingCharacterTtsConfig } from '../../ts/storage/characterTtsConfig'

export function characterTtsConfigReady(chara: character | undefined): boolean {
    return !!chara && !missingCharacterTtsConfig(chara)
}

export interface WindowedEditorHistory {
    readonly characterId: string
    readonly conversationId: string
    readonly plan: CbsHistoryPlan
}

/** The messages an editor text needs when the selected conversation is only partly in memory, or null when it needs none. */
export function windowedEditorHistory(
    db: Database,
    selected: number,
    source: string | readonly string[],
    personaPrompt: () => string,
    mode: 'editor-count' | 'editor-preview',
): WindowedEditorHistory | null {
    const chara = db.characters[selected]
    const chat = chara?.chats[chara.chatPage]
    if (!chat || !isMetadataOnlySelectedConversation(chat)) return null
    const plan = planChatParserHistory({
        source,
        indirections: createLiveChatParserIndirections(db, chara, chat, personaPrompt()),
    }, mode)
    if (!plan.requiresFullHistory && !plan.absoluteMessageIndices.length && !plan.requirements.length) return null
    return { characterId: chara.chaId, conversationId: chat.id!, plan }
}
