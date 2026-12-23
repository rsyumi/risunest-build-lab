import { get } from 'svelte/store'
import { CharEmotion } from '../stores.svelte'
import { createScriptCache } from './scriptResultCache'

/** Shows the image an `@@emo` script matched. */
export function recordScriptEmotion(characterId: string, emotion: [string, string, number]) {
    const emotions = get(CharEmotion)
    const history = emotions[characterId] ??= []
    if (history.length > 4) history.shift()
    history.push(emotion)
    CharEmotion.set(emotions)
}

/** The displays that recorded their emotions, while the same chat is open and its pictures are not cleared. */
let recordedDisplays: { pictures: object, conversation: string | undefined, rows: ReturnType<typeof createScriptCache> } | null = null

/** Records the emotions of a display that can run again for the same text, once for that text and place. */
export function recordDisplayEmotions(
    characterId: string, conversation: string | undefined, display: [index: number, text: string], emotions: [string, string, number][],
) {
    const pictures = get(CharEmotion)
    if (recordedDisplays?.pictures !== pictures || recordedDisplays.conversation !== conversation) {
        recordedDisplays = { pictures, conversation, rows: createScriptCache() }
    }
    const row = JSON.stringify([...display, emotions.map(([name]) => name)])
    if (recordedDisplays.rows.get(row) !== undefined) return
    recordedDisplays.rows.set(row, null)
    for (const emotion of emotions) recordScriptEmotion(characterId, emotion)
}
