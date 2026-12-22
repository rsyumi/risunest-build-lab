import { isTauri } from '../platform'
import { SelectedConversationPromotionStaleError } from '../storage/activeWorkingSet.svelte'
import { ConversationSessionInactiveError } from '../storage/activeConversationSession'
import { getCurrentCharacter, getCurrentChat, setCurrentChat, type character, type Chat } from '../storage/database.svelte'
import { getNativeOllamaGeneration } from '../storage/deviceSettings'
import type { NativeScriptTarget } from '../storage/nativeScriptCommit'
import type { PersistentDataRuntime } from '../storage/persistentDataRuntime'
import type { SelectedConversationOperations } from '../selectedConversationOperations'
import { isGenerationReserved } from './generationState'
import type { CommandGeneration, CommandWindowChat } from './command'
import type { ConversationOperationContext } from './conversationOperationContext'
import type { ChatInteraction } from './nativeInteraction'
import type { OutputScriptConversation } from './outputScriptConversation'
import { runTrigger } from './triggers'

// The TypeScript run of a chat interaction. The native app uses it with the native send off, beside a TypeScript send
// and for what the native engine declines.

/** `reserved` is set when the generation reservation is the interaction's own. */
export function usesTypeScript(runtime: PersistentDataRuntime, target: NativeScriptTarget, reserved: boolean): boolean {
    if (!isTauri || !getNativeOllamaGeneration()) return true
    // A TypeScript send keeps its reply in the page, so an interaction beside it does too.
    return !reserved && isGenerationReserved() && !runtime.getNativeGenerationGuards().some(entry =>
        entry.characterId === target.characterId && entry.conversationId === target.conversationId)
}

/** Runs over the complete selected conversation. Returns whether something ran. */
export async function runInteractionInTypeScript(interaction: ChatInteraction,
    operations: SelectedConversationOperations | undefined): Promise<boolean> {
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
    { conversationOperation, outputConversation, windowChat, generation }: TriggerCommandContext): Promise<void> {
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
