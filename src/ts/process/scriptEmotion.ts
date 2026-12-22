import { get } from 'svelte/store'
import { CharEmotion } from '../stores.svelte'

/** Shows the image an `@@emo` script matched. */
export function recordScriptEmotion(characterId: string, emotion: [string, string, number]) {
    const emotions = get(CharEmotion)
    const history = emotions[characterId] ??= []
    if (history.length > 4) history.shift()
    history.push(emotion)
    CharEmotion.set(emotions)
}
