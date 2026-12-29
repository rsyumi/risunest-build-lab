import { SelectedConversationPromotionStaleError } from '../storage/activeWorkingSet.svelte'
import { ConversationSessionInactiveError } from '../storage/activeConversationSession'
import { getCurrentCharacter, getCurrentChat, setCurrentChat, type character, type Chat } from '../storage/database.svelte'
import type { SelectedConversationOperations } from '../selectedConversationOperations'
import type { CommandGeneration, CommandWindowChat } from './command'
import type { ConversationOperationContext } from './conversationOperationContext'
import type { ChatInteraction } from './nativeInteraction'
import type { OutputScriptConversation } from './outputScriptConversation'
import { runTrigger } from './triggers'

// The run of a chat interaction in the web build.

export function usesTypeScript(): boolean {
    return true
}

/** Runs over the complete selected conversation. Returns whether something ran. `_declined` names what the app core declined. */
export async function runInteractionInTypeScript(interaction: ChatInteraction,
    operations: SelectedConversationOperations | undefined, _declined?: string): Promise<boolean> {
    const run = async (char: character, chat: Chat): Promise<{ chat: Chat } | null | undefined> => {
        if (interaction.kind === 'trigger') {
            return runTrigger(char, 'manual', { chat, manualName: interaction.name, triggerId: interaction.id })
        }
        const { runLuaInteractionTrigger } = await import('./scriptings')
        return interaction.kind === 'button' ? runLuaInteractionTrigger('button', char, interaction.data)
            : runLuaInteractionTrigger('form', char, interaction.data, interaction.meta)
    }
    if (!operations) {
        const char = getCurrentCharacter()
        if (!char) return false
        const result = await run(char as character, getCurrentChat())
        if (result) setCurrentChat(result.chat)
        return !!result
    }
    try {
        return !!await operations.withCompleteSelectedConversation('manual-chat-trigger', async context => {
            const { character: char, conversation } = context.requireCurrent()
            const result = await run(char as character, conversation)
            context.requireCurrent()
            if (result) setCurrentChat(result.chat)
            return !!result
        })
    } catch (error) {
        if (error instanceof SelectedConversationPromotionStaleError) return false
        throw error
    }
}

interface TriggerCommandContext {
    readonly conversationOperation?: ConversationOperationContext
    readonly outputConversation?: OutputScriptConversation
    readonly windowChat?: CommandWindowChat
    readonly generation?: CommandGeneration
}

/** `/trigger`, over the conversation a running script holds, or else the selected one. */
export async function runTriggerCommandInTypeScript(name: string,
    { conversationOperation, outputConversation, windowChat, generation }: TriggerCommandContext, _declined?: string): Promise<void> {
    const char = getCurrentCharacter()
    if (conversationOperation && (char.chaId !== conversationOperation.characterId
        || getCurrentChat()?.id !== conversationOperation.conversationId)) throw new ConversationSessionInactiveError()
    const result = await runTrigger(char, 'manual', {
        chat: outputConversation?.window?.read() ?? outputConversation?.access?.currentChat() ?? conversationOperation?.chat ?? windowChat?.read()
            ?? getCurrentChat(),
        manualName: name,
        conversationOperation: outputConversation ? undefined : conversationOperation,
        outputConversation,
        window: windowChat?.window,
        generation,
    })
    if (generation?.signal.aborted || !result || conversationOperation || outputConversation) return
    if (windowChat) windowChat.adopt(result.chat)
    else setCurrentChat(result.chat)
}
