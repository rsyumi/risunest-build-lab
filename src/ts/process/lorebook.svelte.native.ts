import { get } from 'svelte/store'
import { v4 } from 'uuid'
import { alertError } from '../alert'
import { isConversationSummaryStub } from '../storage/conversationResidency'
import type { loreBook } from '../storage/database.svelte'
import { DBState, selectedCharID } from '../stores.svelte'
import { activateLore } from '../text/textService'
import { exportLorebookEntries } from './editorJsonExport'
import type { CCLorebook } from './lorebook.svelte'

export { exportLorebookEntries }

/** The lore a send of the selected conversation would activate now. */
export const loadLoreBookV3PromptFromCompatibilitySnapshot = () => activateLore()

export function addLorebook(type:number) {
    const selectedID = get(selectedCharID)
    if(type === 0){
        DBState.db.characters[selectedID].globalLore.push({
            key: '',
            comment: `New Lore ${DBState.db.characters[selectedID].globalLore.length + 1}`,
            content: '',
            mode: 'normal',
            insertorder: 100,
            alwaysActive: false,
            secondkey: "",
            selective: false
        })
    }
    else{
        const page = DBState.db.characters[selectedID].chatPage
        DBState.db.characters[selectedID].chats[page].localLore.push({
            key: '',
            comment: `New Lore ${DBState.db.characters[selectedID].chats[page].localLore.length + 1}`,
            content: '',
            mode: 'normal',
            insertorder: 100,
            alwaysActive: false,
            secondkey: "",
            selective: false
        })
    }
}

export function addLorebookFolder(type:number) {
    const selectedID = get(selectedCharID)
    const id = v4()
    if(type === 0){
        DBState.db.characters[selectedID].globalLore.push({
            key: '\uf000folder:' + id,
            comment: `New Folder`,
            content: '',
            mode: 'folder',
            insertorder: 100,
            alwaysActive: false,
            secondkey: "",
            selective: false,
        })
    }
    else{
        const page = DBState.db.characters[selectedID].chatPage
        DBState.db.characters[selectedID].chats[page].localLore.push({
            key: '\uf000folder:' + id,
            comment: `New Folder`,
            content: '',
            mode: 'folder',
            insertorder: 100,
            alwaysActive: false,
            secondkey: "",
            selective: false,
        })
    }
}

export async function importLoreBook(mode:'global'|'local'|'sglobal'){
    const character = DBState.db.characters[get(selectedCharID)]
    const characterId = character?.chaId
    const conversationId = mode === 'local' ? character?.chats[character.chatPage]?.id : undefined
    if (!characterId || (mode !== 'global' && !conversationId)) return
    await importFromPicker(async (entries, signal) => {
        signal?.throwIfAborted()
        if (!entries.length) return
        if (mode === 'global') {
            await appendCharacterLorebook(characterId, entries, signal)
            return
        }
        const { editSelectedChatList } = await import('../characters')
        await editSelectedChatList(characterId, 'import-chat-lore', (character) => {
            signal?.throwIfAborted()
            // The windowed draft omits the non-enumerable summary marker.
            const live = DBState.db.characters[get(selectedCharID)]?.chats.find(chat => chat.id === conversationId)
            if (!live || isConversationSummaryStub(live)) return false
            const chat = character.chats.find(chat => chat.id === conversationId)
            if (!chat) return false
            chat.localLore = [...chat.localLore, ...entries]
            return null
        })
    })
}

export async function importModuleLorebook(moduleId: string) {
    const database = DBState.db
    await importFromPicker(async (entries, signal) => {
        signal?.throwIfAborted()
        if (!entries.length || database !== DBState.db) return
        const module = database.modules.find(module => module.id === moduleId)
        if (!module) return
        module.lorebook ??= []
        for (const entry of entries) module.lorebook.push(entry)
    }, true)
}

async function importFromPicker(append: (entries: loreBook[], signal?: AbortSignal) => Promise<void>, multiple = false) {
    try {
        const { importNativeLorebookFromPicker } = await import('../storage/nativeLorebookImportRoute')
        await importNativeLorebookFromPicker(append, parseLorebookFile, multiple)
    } catch (error) {
        if (error instanceof DOMException && error.name === 'AbortError') return
        alertError(error)
    }
}

function parseLorebookFile(data: Uint8Array): loreBook[] {
    return lorebookFileEntries(JSON.parse(Buffer.from(data.buffer, data.byteOffset, data.byteLength).toString('utf-8')))
}

/** The entries a lorebook file holds: RisuAI lorebook data, or converted external entries. */
export function lorebookFileEntries(imported: any): loreBook[] {
    return imported.type === 'risu' && Array.isArray(imported.data)
        ? imported.data
        : imported.entries ? convertExternalLorebook(imported.entries) : []
}

/** Appends entries to a character's own lorebook; false when the character no longer exists. */
export async function appendCharacterLorebook(characterId: string, entries: loreBook[], signal?: AbortSignal): Promise<boolean> {
    const { mutateCharacterDetailFields } = await import('../storage/persistentDataRuntime.svelte')
    return await mutateCharacterDetailFields(characterId, 'import-character-lore', ({ character }) => {
        signal?.throwIfAborted()
        character.globalLore = [...character.globalLore, ...entries]
    })
}

export function convertExternalLorebook(entries:{[key:string]:CCLorebook}){
    let lore:loreBook[] = []
    for(const key in entries){
        const currentLore = entries[key]
        lore.push({
            key: currentLore.key ? currentLore.key.join(', ') :
                currentLore.keys ? currentLore.keys.join(', ') :
                currentLore.keywords ? currentLore.keywords.join(', ') : '',
            insertorder: currentLore.order ?? currentLore.priority ?? currentLore?.contextConfig?.budgetPriority ?? 0,
            comment: currentLore.comment || currentLore.name || currentLore.displayName || '',
            content: currentLore.content || currentLore.entry || currentLore.text || '',
            mode: "normal",
            alwaysActive: currentLore.constant ?? currentLore.forceActivation ?? false,
            secondkey: currentLore.secondary_keys ? currentLore.secondary_keys.join(', ') : "",
            selective: currentLore.selective ?? false
        })
    }
    return lore
}

export async function exportLoreBook(mode:'global'|'local'|'sglobal'){
    const db = DBState.db
    const character = db.characters[get(selectedCharID)]
    const entries = mode === 'sglobal' ? db.loreBook[db.loreBookPage]?.data
        : mode === 'global' ? character?.globalLore : character?.chats[character.chatPage]?.localLore
    if (entries) await exportLorebookEntries(entries)
}
