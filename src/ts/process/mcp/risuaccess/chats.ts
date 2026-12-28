import type { MCPTool, RPCToolCallContent } from '../mcplib'
import { PersistentConversationReadStaleError, readPinnedSelectedConversationWindow, type PersistentSelectedConversationWindowQuery } from 'src/ts/storage/persistentConversationRead'
import { getPersistentDataRuntime, readPersistentSelectedConversationWindow } from 'src/ts/storage/persistentDataRuntime.svelte'
import { RisuAccessHandler } from './handler'
import { resolveCharacterId } from './utils'

async function readOriginalHistory(query: PersistentSelectedConversationWindowQuery & { conversationId: string }) {
  const runtime = getPersistentDataRuntime()
  const epoch = runtime.getStorageAuthorityEpoch()
  const current = () => !query.signal?.aborted && runtime.getStorageAuthorityEpoch() === epoch

  // A selection change invalidates the lease read even though both IDs are pinned.
  for (let attempt = 0; attempt < 2; attempt++) {
    try {
      const selected = await readPinnedSelectedConversationWindow(runtime, query)
      if (current()) return selected
      break
    } catch (error) {
      if (!(error instanceof PersistentConversationReadStaleError) || !current()) break
    }
  }
  query.signal?.throwIfAborted()
  throw new Error('Original conversation is unavailable')
}

export class ChatHandler extends RisuAccessHandler {
  getTools(): MCPTool[] {
    return [
      {
        name: 'risu-get-chat-history',
        description: 'Get the chat history with user and a RisuNest character. ordered by time, newest first.',
        inputSchema: {
          type: 'object',
          properties: {
            id: {
              type: 'string',
              description:
                'The ID or name of the RisuNest character. This can be a character name or ID. if its blank string, it will use the current character.',
            },
            count: {
              type: 'integer',
              description: 'The number of chat history entries to retrieve. maximum and default is 20.',
              default: 20,
            },
            offset: {
              type: 'integer',
              description: 'The offset to start retrieving chat history entries from. This is useful for pagination.',
            },
          },
          required: ['id'],
        },
      },
    ]
  }

  async handle(toolName: string, args: any): Promise<RPCToolCallContent[] | null> {
    if (toolName === 'risu-get-chat-history') {
      return await this.getChatHistory(args.id, args.count, args.offset)
    }
    return null
  }

  async getChatHistory(id: string, count: number = 20, offset: number = 0): Promise<RPCToolCallContent[]> {
    const target = !id ? this.target : undefined
    const characterId = target ? target.characterId : resolveCharacterId(id)
    if (!characterId) {
      return [
        {
          type: 'text',
          text: `Error: Character with ID ${id} not found.`,
        },
      ]
    }

    if (count > 100) count = 100
    if (count < 1) count = 1
    if (offset < 0) offset = 0

    const reason = 'risuaccess-chat-history-read'
    const selected = target
      ? await readOriginalHistory({
          characterId, conversationId: target.conversationId, count, offset, reason, signal: this.signal,
        })
      : await readPersistentSelectedConversationWindow(characterId, count, offset, reason)
    if (!selected) {
      return [
        {
          type: 'text',
          text: `Error: Character with ID ${id} not found.`,
        },
      ]
    }

    const { character: char, conversation } = selected

    if (!conversation) {
      return [
        {
          type: 'text',
          text: JSON.stringify([]),
        },
      ]
    }

    const history = [...conversation.messages].reverse()

    const ordered = history.map((entry) => ({
      type: 'text',
      text: `${entry.role === 'char' ? char.name : 'User'}: ${entry.data}`,
    }))

    return [
      {
        type: 'text',
        text: JSON.stringify(ordered),
      },
    ]
  }
}
