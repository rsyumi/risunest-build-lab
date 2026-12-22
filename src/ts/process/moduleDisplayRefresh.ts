import { get } from 'svelte/store'
import { peekDisplayRecordRevision } from '../storage/persistentDataRuntime.svelte'
import { subscribeLocalPersistentRevision } from '../storage/persistentRevisionEvents'
import { DBState, selectedCharID } from '../stores.svelte'
import { requestScriptDisplayRefresh } from './scriptDisplayRefresh'

let unsubscribe: (() => void) | undefined

/** Whether the store holds everything the open chat is displayed from. */
function isSaved(): boolean {
    const character = DBState.db?.characters?.[get(selectedCharID)]
    const chat = character?.chats?.[character.chatPage]
    return !chat || peekDisplayRecordRevision(character.chaId, chat.id) !== null
}

/** The app core displays chats with the stored modules, so an edit of one shows once its save has landed. */
export function refreshDisplayAfterModuleSave(): void {
    unsubscribe ??= subscribeLocalPersistentRevision(() => {
        // The save announces its revision before it is done.
        setTimeout(() => {
            if (!unsubscribe || !isSaved()) return
            unsubscribe()
            unsubscribe = undefined
            requestScriptDisplayRefresh({ data: true })
        })
    })
}
