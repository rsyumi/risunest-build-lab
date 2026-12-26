import { get, writable } from 'svelte/store'
import { doingChat } from '../../src/ts/process/generationState'
import type { commitPreparedUnitIntent as commit } from '../../src/ts/storage/persistentDataRuntime.svelte'
import type { character, Database } from '../../src/ts/storage/database.svelte'
export { languageEnglish as language } from '../../src/lang/en'
export { sortableOptions } from '../../src/ts/sortableOptions'

const chatCount = Number(new URLSearchParams(location.search).get('chats') ?? 3)
export const DBState = $state({ db: { characters: [{
    chaId: 'synthetic', name: 'Synthetic', chatPage: 0,
    chats: Array.from({ length: chatCount }, (_, i) => ({ id: `chat-${i + 1}`, name: `Chat ${i + 1}`, message: [], note: '', localLore: [] })),
    chatFolders: [{ id: 'first', name: 'First folder', folded: false }, { id: 'second', name: 'Second folder', folded: false }],
}, {
    chaId: 'other', name: 'Other', chatPage: 0, chats: [{ id: 'other-chat', name: 'Other chat', message: [], note: '', localLore: [] }],
    chatFolders: [{ id: 'third', name: 'Third folder', folded: false }],
}] } as unknown as Database })
/** The character whose list is on the screen. */
export const shown = $state({ character: 0 })
export const selectedCharID = writable(0)
export const bookmarkListOpen = writable(false)
export const isWorkingSetCharacterStub = () => false
// The app saves the edited list, which it refuses during a reply; the fixture only has to show it.
export const editSelectedChatList = async (_characterId: string, _reason: string, edit: (character: character) => string | null | false) =>
    !get(doingChat) && edit(DBState.db.characters[0] as character) !== false
/** Stores the chat order and folders of a character, whichever list is on the screen. */
export const commitPreparedUnitIntent: typeof commit = async (_reason, prepare) => {
    const find = (id: string) => DBState.db.characters.find(({ chaId }) => chaId === id)!
    const prepared = await prepare({
        readCharacter: async (id: string) => ({ revision: 1, value: $state.snapshot(find(id)) }),
        queryConversations: async ({ characterId }: { characterId: string }) => ({ revision: 1, items: find(characterId).chats }),
    } as unknown as Parameters<typeof prepare>[0])
    for (const mutation of prepared?.unitMutations ?? []) {
        const character = find(JSON.parse(mutation.key)[2])
        const { ids, folders } = (mutation as { value: { ids: string[], folders: character['chatFolders'] } }).value
        character.chats = ids.map(id => character.chats.find(chat => chat.id === id)!)
        character.chatFolders = folders
    }
    return prepared && 1
}
// What the user answers in the chat options and input dialogs, in order.
export const dialogAnswers: unknown[] = []
export const alertChatOptions = async () => dialogAnswers.shift() as number
export const alertInput = async () => dialogAnswers.shift() as string
export const changeChatTo = async (id: string) => {
    const selected = DBState.db.characters[0] as character
    selected.chatPage = selected.chats.findIndex(chat => chat.id === id)
}
