import rfdc from 'rfdc'
import { getChatVarFromConversation } from '../parser/chatVar.svelte'
import { risuChatParser } from '../parser/parser.svelte'
import { getModuleRegexScripts } from '../process/modules'
import { processScriptFull } from '../process/scripts'
import type { character, Chat, Database, Message } from '../storage/database.svelte'
import { readCurrentRevision, type PersistentDataStore } from '../storage/persistentDataStore'
import type { MessageEdit } from './textService'

const clone = rfdc()

/**
 * Answers `text_cbs` and `text_scripts` for suites that check what a caller sends and does with the answer. It runs the
 * TypeScript engine over the stored messages and the unsaved values of the request, as the app core does over its own.
 */
export async function answerTextCommand(
    command: string, request: Record<string, any>, database: Database, store: Pick<PersistentDataStore, 'readRevision' | 'acquireRevision'>,
) {
    const { characterId, conversationId, revision } = request.target
    const unsaved = JSON.parse(request.target.unsaved)
    const db = { ...clone({ ...database, characters: [] }), ...unsaved.settings } as Database
    const live = database.characters.find(({ chaId }) => chaId === characterId)!
    const chat = { ...clone(live.chats.find(({ id }) => id === conversationId)!), ...unsaved.conversation, message: [] as Message[] } as Chat
    const owner = { ...clone({ ...live, chats: [] }), ...unsaved.character, chats: [chat], chatPage: 0 } as character
    db.characters = [owner]
    const acquire = async () => {
        for (;;) {
            try {
                return await store.acquireRevision(revision ?? await readCurrentRevision(store))
            } catch (error) {
                if ((error as Error).name !== 'RevisionConflictError') throw error
                // The core reads the revision it finds. A request that names one gets the core's own answer.
                if (revision != null) throw { code: 'stale' }
            }
        }
    }
    const lease = await acquire()
    try {
        const total = (await lease.readConversationMetadata(characterId, conversationId))!.value.totalMessages
        for (let start = 0; start < total; start = chat.message.length) {
            chat.message.push(...(await lease.readConversationWindow({ characterId, conversationId, startIndex: start, limit: 1_000 }))!.value.messages)
        }
    } finally {
        await lease.release()
    }
    for (const { start, deleteCount, messages } of (unsaved.messages ?? []) as MessageEdit[]) {
        chat.message.splice(start, deleteCount ?? chat.message.length, ...messages)
    }
    const writes: [string, string][] = []
    const parser = (input: Record<string, any>) => ({
        db, chara: owner, chatID: input.index ?? -1, role: input.role ?? undefined, selectedCharID: 0, selectedCharacterId: characterId,
        cbsConditions: { ...input.firstMessage == null ? {} : { firstmsg: input.firstMessage }, ...input.chatRole ? { chatRole: input.chatRole } : {} },
        runVar: input.runVar, rmVar: input.rmVar, userName: unsaved.userName, personaPrompt: unsaved.personaPrompt,
        getChatVar: (key: string) => getChatVarFromConversation(db, characterId, chat, key),
        setChatVar: (key: string, value: string) => {
            writes.push([key, value])
            chat.scriptstate = { ...chat.scriptstate, ['$' + key]: value }
        },
    })
    if (command === 'text_cbs') {
        return { revision: lease.revision, texts: request.texts.map((input: Record<string, any>) => {
            const text = risuChatParser(input.text, parser(input))
            return { text, writes: writes.splice(0), reads: [], untracked: false }
        }) }
    }
    const edits: [number, string][] = []
    const { data } = await processScriptFull(owner, request.text, 'editprocess', request.index ?? -1, parser(request).cbsConditions, {
        cache: 'bypass',
        invocationContext: {
            database: db, character: owner, chat, parser: parser(request), moduleRegexScripts: getModuleRegexScripts(),
            inject(index, data) {
                chat.message[index].data = data
                edits.push([index, data])
            },
        },
    })
    return { revision: lease.revision, text: data, edits, emotions: [], skipped: false }
}
