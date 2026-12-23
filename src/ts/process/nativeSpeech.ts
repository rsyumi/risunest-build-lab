import { invoke } from '@tauri-apps/api/core'
import { language } from 'src/lang'
import { alertError } from '../alert'
import { read, resumeWithAnswer, takeKept, wire, type ServiceResponse, type WireText } from '../nativeServices'
import { getDatabase, type character, type Database } from '../storage/database.svelte'
import { cacheState, nativeTranslationRoute, thrown, webViewTranslator, wireSettings } from '../translator/nativeTranslation'
import { rememberLiveTranslation, runTranslator, translateVox } from '../translator/translator'
import { asBuffer } from '../util'

type Playback = {
    audio: { session: number, bytes: number }
    mime: WireText
    gain: number | 'nonfinite' | null
    failurePrefix: WireText
}
type Speech = { alerts: WireText[], playback: Playback | null, translations: { text: WireText, result: WireText }[] }
type Voices = { returned: WireText | null } | { threw: WireText }
const commands = { resume: 'speech_resume', resumeRaw: 'speech_resume_raw' }

/** A failed IPC may leave a pending need or unclaimed audio in the app core. */
async function inSession<T>(session: number, operation: Promise<T>): Promise<T> {
    try {
        return await operation
    } catch {
        void invoke('speech_cancel', { session }).catch(() => {})
        throw new Error('Speech request failed')
    }
}

/** Only a start that ran no request can hand the operation back to the page. */
async function speechCommand<T>(request: object): Promise<T | undefined> {
    let response: ServiceResponse<T>
    try {
        response = await invoke<ServiceResponse<T>>('speech_start', { request })
    } catch {
        return undefined
    }
    if ('declined' in response) return undefined
    while ('need' in response) {
        const { session, need } = response
        response = await inSession(session, resumeWithAnswer<T>(commands, session, need))
    }
    if (!('done' in response)) throw new Error('Speech request failed')
    return response.done
}

function voiceSettings(list: 'elevenlab' | 'voicevox' | 'fishspeech', db: Database) {
    switch (list) {
        case 'elevenlab': return { elevenLabKey: db.elevenLabKey }
        case 'voicevox': return { voicevoxUrl: db.voicevoxUrl }
        case 'fishspeech': return { fishSpeechKey: db.fishSpeechKey }
    }
}

function speechSettings(char: character, db: Database) {
    switch (char.ttsMode) {
        case 'elevenlab': return { ttsSpeech: char.ttsSpeech, ...voiceSettings('elevenlab', db) }
        case 'VOICEVOX': return { ttsSpeech: char.ttsSpeech, voicevoxConfig: char.voicevoxConfig, ...voiceSettings('voicevox', db) }
        case 'fishspeech': return { fishSpeechConfig: char.fishSpeechConfig, ...voiceSettings('fishspeech', db) }
        case 'openai': return { oaiTTSConfig: char.oaiTTSConfig, oaiVoice: char.oaiVoice, openAIKey: db.openAIKey }
        case 'novelai': return { naittsConfig: char.naittsConfig, NAIApiKey: db.NAIApiKey }
        case 'huggingface': return { hfTTS: char.hfTTS, huggingfaceKey: db.huggingfaceKey }
        case 'gptsovits': {
            const config = char.gptSoVitsConfig
            const volume = config?.volume
            // JSON would turn a non-finite gain into null, which plays at zero volume.
            return { gptSoVitsConfig: typeof volume === 'number' && !Number.isFinite(volume)
                ? { ...config, volume: String(volume) } : config }
        }
    }
}

type Play = (audio: ArrayBuffer, mimeType: string, ctx: { ttsMode: string, characterId: string }, gain?: number) => Promise<void>

export async function nativeSpeech(
    char: character, db: Database, text: string, play: Play,
): Promise<{ handled: boolean, translated?: string }> {
    if (!nativeTranslationRoute()) return { handled: false }
    const fields = speechSettings(char, db)
    if (!fields) return { handled: false }
    const translation = wireSettings(db)
    if (!translation) return { handled: false }

    const ttsMode = char.ttsMode
    const target = ttsMode === 'VOICEVOX' ? 'ja' : char.hfTTS?.language
    const settings = wire(JSON.stringify({ ttsMode, ...fields }))
    if (typeof text !== 'string') text = typeof text === 'object' ? '' : String(text)
    let translated: string | undefined
    if (webViewTranslator(db)) {
        if (ttsMode === 'VOICEVOX') translated = await translateVox(text)
        if (ttsMode === 'huggingface' && char.hfTTS.language !== 'en') {
            translated = await runTranslator(text, false, 'en', char.hfTTS.language)
        }
    }
    const cache = cacheState()
    const outcome = await speechCommand<Speech>({
        kind: 'say', settings, text: wire(text), translated: translated === undefined ? undefined : wire(translated),
        httpError: wire(language.errors.httpError), translation, cache,
    })
    if (!outcome) return { handled: false, translated }
    // Speech may finish long after translation, when the page is already using another translator.
    if (outcome.translations.length && cache.generation === cacheState().generation
        && JSON.stringify(translation) === JSON.stringify(wireSettings(getDatabase()))) {
        for (const pair of outcome.translations) {
            rememberLiveTranslation(read(pair.text), read(pair.result), ttsMode === 'VOICEVOX', 'en', target)
        }
    }
    for (const message of outcome.alerts) alertError(read(message))
    const playback = outcome.playback
    if (playback) {
        try {
            const { session } = playback.audio
            const audio = await inSession(session, takeKept('speech_take', session))
            const gain = playback.gain === 'nonfinite' ? NaN : playback.gain ?? undefined
            await play(asBuffer(audio.buffer), read(playback.mime), { ttsMode, characterId: char.chaId }, gain)
        } catch (error) {
            alertError(read(playback.failurePrefix) + String(error))
        }
    }
    return { handled: true }
}

export async function nativeVoiceList(list: 'elevenlab' | 'voicevox' | 'fishspeech', db: Database) {
    // Read before awaiting even on the page route so the settings screen tracks key and URL edits.
    const fields = voiceSettings(list, db)
    if (!nativeTranslationRoute()) return undefined
    const settings = wire(JSON.stringify(fields))
    const outcome = await speechCommand<Voices>({ kind: 'voices', list, settings })
    if (!outcome) return undefined
    if ('threw' in outcome) throw thrown(read(outcome.threw))
    // ElevenLabs may successfully return a document with no voices member.
    return { value: outcome.returned === null ? undefined : JSON.parse(read(outcome.returned)) }
}
