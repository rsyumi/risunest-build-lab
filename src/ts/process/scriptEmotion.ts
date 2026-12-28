import { get } from 'svelte/store'
import { getCurrentChat } from '../storage/database.svelte'
import { CharEmotion } from '../stores.svelte'
import { createScriptCache } from './scriptResultCache'

/** Shows the image an `@@emo` script matched. */
export function recordScriptEmotion(characterId: string, emotion: [string, string, number]) {
    // After the picture of another chat, the rows of the recorded one are new again.
    if (recordedDisplays?.conversation !== getCurrentChat()?.id) recordedDisplays = null
    showEmotion(characterId, emotion)
}

function showEmotion(characterId: string, emotion: [string, string, number]) {
    const emotions = get(CharEmotion)
    const history = emotions[characterId] ??= []
    if (history.length > 4) history.shift()
    history.push(emotion)
    CharEmotion.set(emotions)
}

/** What the rows up to `last` showed, while the same chat is open and its pictures are not cleared. */
let recordedDisplays: { pictures: object, conversation: string | undefined, rows: ReturnType<typeof createScriptCache>, last: number } | null = null

/**
 * Records the emotions of a display that can run again for the same text, once until its row shows another text.
 * Then the parts of the row are new too. `end` is the number of messages, and a row at or past it is new when it comes back.
 */
export function recordDisplayEmotions(
    characterId: string, conversation: string | undefined, index: number, text: string, emotions: [string, string, number][] = [], part = false, end?: number,
) {
    const pictures = get(CharEmotion)
    if (recordedDisplays?.pictures !== pictures || recordedDisplays.conversation !== conversation) {
        recordedDisplays = { pictures, conversation, rows: createScriptCache(), last: index }
    }
    const { rows } = recordedDisplays
    for (; end !== undefined && recordedDisplays.last >= end; recordedDisplays.last--) rows.delete(String(recordedDisplays.last))
    const shown = JSON.stringify([text, emotions.map(([name]) => name)]) + '\n'
    // The line of the row, empty until it is shown, and a line for each part.
    const known = rows.get(String(index)) ?? '\n'
    if (part ? emotions.length === 0 || known.includes('\n' + shown) : known.startsWith(shown)) return
    const first = known.startsWith('\n')
    rows.set(String(index), part ? known + shown : first ? shown + known.slice(1) : shown)
    recordedDisplays.last = Math.max(recordedDisplays.last, index)
    for (const emotion of emotions) showEmotion(characterId, emotion)
}
