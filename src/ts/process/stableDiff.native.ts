import type * as Page from './stableDiff'
import { getDatabase } from '../storage/database.svelte'
import { nativeGenerateImage } from './nativeImage'

/** Every image of the app is requested by the app core. A failure ends here with its message. */
export const generateAIImage: typeof Page.generateAIImage = async (genPrompt, currentChar, neg, returnSdData, options, signal, view) => {
    const db = getDatabase()
    // Restored before the request goes out, because a later login must survive a slow generation.
    let fallbackToken: string | null = null
    if (db.sdProvider === 'kei' && !db.account?.token) {
        fallbackToken = localStorage.getItem('fallbackRisuToken')
        db.account = JSON.parse(fallbackToken)
        view?.onAccountRestored()
    }
    const result = await nativeGenerateImage(db, genPrompt, currentChar, neg, returnSdData, options?.orientation, fallbackToken, signal, view?.ownsReply)
    signal?.throwIfAborted()
    return result
}
