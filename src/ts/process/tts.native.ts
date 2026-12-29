import type * as Page from './tts'
import { getDatabase } from '../storage/database.svelte'
import { nativeSpeech, nativeVoiceList, stopWaitingSpeech } from './nativeSpeech'
import { playAudio, sayTTSWith, stopTTS as stopPlayback } from './ttsShared'

export { oaiVoices, getWebSpeechTTSVoices, getNovelAIVoices, FixNAITTS } from './ttsShared'

/** Every speech service is asked by the app core. A failure ends here with its message. */
export const sayTTS: typeof Page.sayTTS = (character, text) =>
    sayTTSWith((speaker, db, prepared) => nativeSpeech(speaker, db, prepared, playAudio), character, text)

export function stopTTS() {
    stopWaitingSpeech()
    stopPlayback()
}

export const getElevenTTSVoices: typeof Page.getElevenTTSVoices = () => nativeVoiceList('elevenlab', getDatabase())

export const getVOICEVOXVoices: typeof Page.getVOICEVOXVoices = () => nativeVoiceList('voicevox', getDatabase())

export const getFishSpeechModels: typeof Page.getFishSpeechModels = async () => {
    try {
        return await nativeVoiceList('fishspeech', getDatabase())
    } catch (error) {
        console.error('Error fetching fish speech models:', error)
        return []
    }
}
