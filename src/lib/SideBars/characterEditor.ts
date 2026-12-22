import { createLiveChatParserIndirections, planChatParserHistory } from '../../ts/chatParserHistory'
import type { character, Database } from '../../ts/storage/database.svelte'
import { isMetadataOnlySelectedConversation } from '../../ts/storage/selectedConversationLifecycle'
import { missingCharacterTtsConfig } from '../../ts/storage/characterTtsConfig'

export function characterTtsConfigReady(chara: character | undefined): boolean {
    return !!chara && !missingCharacterTtsConfig(chara)
}

export function canUseWindowedCharacterEditor(chara: character | undefined, menu: number): boolean {
    if (!chara) return false
    const regular = chara.type === undefined || chara.type === 'character'
    if (menu === 0) return regular || characterTtsConfigReady(chara)
    if (menu === 1) return regular && Array.isArray(chara.emotionImages)
    if (menu === 4) return regular && Array.isArray(chara.customscript) && Array.isArray(chara.triggerscript)
    return menu === 3 && regular
        && Array.isArray(chara.globalLore)
        && Array.isArray(chara.chats[chara.chatPage]?.localLore)
}

// Accurate counts and previews both use the synchronous parser without a history reader.
export function windowedEditorNeedsHistory(
    db: Database,
    selected: number,
    source: string | readonly string[],
    personaPrompt: () => string,
    mode: 'editor-count' | 'editor-preview',
): boolean {
    const chara = db.characters[selected]
    const chat = chara?.chats[chara.chatPage]
    if (!chat || !isMetadataOnlySelectedConversation(chat)) return false
    const plan = planChatParserHistory({
        source,
        indirections: createLiveChatParserIndirections(db, chara, chat, personaPrompt()),
    }, mode)
    return plan.requiresFullHistory || plan.absoluteMessageIndices.length > 0 || plan.requirements.length > 0
}
