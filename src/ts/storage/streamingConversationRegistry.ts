import type { Chat } from './database.svelte'

const streaming = new Map<string, Chat['activeStreamingDisplayOptimizationMode']>()
const nativeStreaming = new Map<string, number>()

export function setStreamingConversation(id: string, mode: Chat['activeStreamingDisplayOptimizationMode']): void {
    streaming.set(id, mode)
}

export function clearStreamingConversation(id: string): void {
    streaming.delete(id)
}

export function registerNativeStreamingConversation(id: string): () => void {
    nativeStreaming.set(id, (nativeStreaming.get(id) ?? 0) + 1)
    return () => {
        const count = nativeStreaming.get(id) ?? 0
        if (count <= 1) nativeStreaming.delete(id)
        else nativeStreaming.set(id, count - 1)
    }
}

export function isConversationStreaming(id?: string): boolean {
    return id !== undefined && (streaming.has(id) || nativeStreaming.has(id))
}

/** Takes a conversation's streaming state from this document's generations, never from a saved flag. */
export function restoreStreamingConversationState(chat: Chat): void {
    if (chat.id && streaming.has(chat.id)) {
        chat.isStreaming = true
        chat.activeStreamingDisplayOptimizationMode = streaming.get(chat.id)
    } else if (chat.isStreaming || chat.activeStreamingDisplayOptimizationMode !== undefined) {
        chat.isStreaming = false
        chat.activeStreamingDisplayOptimizationMode = undefined
    }
}
