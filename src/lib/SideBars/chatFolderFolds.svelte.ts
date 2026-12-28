import { get } from 'svelte/store'
import { alertError } from 'src/ts/alert'
import { doingChat } from 'src/ts/process/generationState'
import type { ChatFolder } from 'src/ts/storage/database.svelte'
import { commitPreparedUnitIntent } from 'src/ts/storage/persistentDataRuntime.svelte'

type Folds = Record<string, boolean>

/** Folders opened or closed during a reply, by character, until they are stored after it. */
let pending = $state.raw<Record<string, Folds>>({})
let storing = false

export const isFolded = (characterId: string, folder: ChatFolder) => pending[characterId]?.[folder.id] ?? folder.folded

export const hasPendingFolds = (characterId: string) => pending[characterId] !== undefined

/** Shows the folder as given at once and stores it when no reply runs, whichever character is on the screen then. */
export function foldAfterReply(characterId: string, folderId: string, folded: boolean) {
    pending = { ...pending, [characterId]: { ...pending[characterId], [folderId]: folded } }
    if (!storing) void storeAfterReply()
}

async function storeAfterReply() {
    storing = true
    for (let characterId: string; (characterId = Object.keys(pending)[0]) !== undefined;) {
        await replyEnded()
        const folds = pending[characterId]
        try {
            await storeFolds(characterId, folds)
        } catch (error) {
            // Another reply can begin first and close the store to edits.
            if (get(doingChat)) continue
            alertError(error)
        }
        const { [characterId]: current, ...others } = pending
        const later = Object.entries(current).filter(([id, folded]) => folded !== folds[id])
        pending = later.length ? { ...others, [characterId]: Object.fromEntries(later) } : others
    }
    storing = false
}

async function replyEnded() {
    while (get(doingChat)) {
        await new Promise<void>((resolve) => {
            const stop = doingChat.subscribe((busy) => {
                if (busy) return
                queueMicrotask(() => stop())
                resolve()
            })
        })
    }
}

function storeFolds(characterId: string, folds: Folds) {
    return commitPreparedUnitIntent('edit-chat-folder', async (reader) => {
        const folders = (await reader.readCharacter(characterId))?.value.chatFolders ?? []
        if (!folders.some(({ id, folded }) => (folds[id] ?? folded) !== folded)) return null
        // The store keeps the folders in one record with the order of the chats.
        const ids: string[] = []
        let cursor: string | undefined
        do {
            const page = await reader.queryConversations({ characterId, order: 'configured', limit: 128, cursor })
            ids.push(...page.items.map(({ id }) => id))
            cursor = page.nextCursor
        } while (cursor)
        return {
            unitMutations: [{
                key: JSON.stringify(['order', 'conversations', characterId]), type: 'set',
                value: { ids, folders: folders.map((folder) => ({ ...folder, folded: folds[folder.id] ?? folder.folded })) },
            }],
            conversations: [],
        }
    })
}
