import { get } from 'svelte/store'
import type { simpleCharacterArgument } from '../parser/parser.svelte'
import { ConversationSessionInactiveError, type ActiveConversationSession } from '../storage/activeConversationSession'
import { getCurrentChat, getDatabase, type character, type Chat, type Database } from '../storage/database.svelte'
import { peekActiveConversationSession } from '../storage/persistentDataRuntime.svelte'
import { selectedCharID } from '../stores.svelte'
import type { DisplayOwner } from './displayRowEdits'

export interface ScriptConversationOwner {
    database: Database
    character: character | null
    session: ActiveConversationSession | null
    chat: Chat | null
    version: number | null
    selectedCharacterId: string
    /** Set when a send builds from a history window, whose writes go through the window. */
    historyWindowConversationId?: string
}

export function captureScriptConversationOwner(
    char: character | simpleCharacterArgument,
    requirePromptOwnerMatch = false,
): ScriptConversationOwner {
    const db = getDatabase()
    const selectedCharacter = db.characters[get(selectedCharID)] ?? null
    if (requirePromptOwnerMatch && selectedCharacter !== char) {
        throw new ConversationSessionInactiveError()
    }
    const selectedCharacterId = selectedCharacter?.chaId ?? char.chaId
    const session = peekActiveConversationSession()
    let chat: Chat | null = null
    try {
        chat = getCurrentChat() ?? null
    } catch {
        chat = null
    }
    if (
        session?.isActive &&
        chat &&
        session.matchesConversation(selectedCharacterId, chat)
    ) {
        return {
            database: db,
            character: selectedCharacter,
            session,
            chat,
            version: session.version,
            selectedCharacterId: session.characterId,
        }
    }
    if (requirePromptOwnerMatch && session) {
        throw new ConversationSessionInactiveError()
    }
    return {
        database: db,
        character: selectedCharacter,
        session: null,
        chat,
        version: null,
        selectedCharacterId,
    }
}

/** The conversation a display pass runs in. Throws once another one is open. */
export function captureDisplayOwner(
    char: character | simpleCharacterArgument, characterId: string, conversationId: string | undefined,
): ScriptConversationOwner & DisplayOwner {
    const owner = captureScriptConversationOwner(char)
    const { chat } = owner
    if (!chat || owner.selectedCharacterId !== characterId || chat.id !== conversationId) throw new ConversationSessionInactiveError()
    return { ...owner, chat }
}
