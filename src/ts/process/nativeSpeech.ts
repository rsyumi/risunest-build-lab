import { invoke } from '@tauri-apps/api/core'
import { language } from 'src/lang'
import { alertError } from '../alert'
import { nativeTurns } from '../nativeTurns'
import { read, resumeWithAnswer, takeKept, wire, type ServiceResponse, type WireText } from '../nativeServices'
import { getDatabase, type character, type Database } from '../storage/database.svelte'
import { cacheState, thrown, webViewTranslator, wireSettings } from '../translator/nativeTranslation'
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
const turn = nativeTurns(3)
let stopping = new AbortController()
let latestList = new AbortController()

/** Drops the speeches that have not reached their service yet. */
export function stopWaitingSpeech(): void {
    stopping.abort()
    stopping = new AbortController()
}

/** A failed IPC may leave a pending need or unclaimed audio in the app core. */
async function inSession<T>(session: number, operation: Promise<T>): Promise<T> {
    try {
        return await operation
    } catch {
        void invoke('speech_cancel', { session }).catch(() => {})
        throw new Error('Speech request failed')
    }
}

async function speechCommand<T>(request: object, signal?: AbortSignal): Promise<T> {
    let response: ServiceResponse<T>
    try {
        response = await invoke<ServiceResponse<T>>('speech_start', { request })
    } catch {
        throw new Error('Speech request failed')
    }
    while ('need' in response) {
        const { session, need } = response
        response = await inSession(session, resumeWithAnswer<T>(commands, session, need, signal))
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

export async function nativeSpeech(char: character, db: Database, text: string, play: Play): Promise<void> {
    const fields = speechSettings(char, db)
    if (!fields) return
    const stop = stopping.signal
    const ttsMode = char.ttsMode
    const translates = ttsMode === 'VOICEVOX' || ttsMode === 'huggingface' && char.hfTTS.language !== 'en'
    const translation = wireSettings(db, translates)
    const target = ttsMode === 'VOICEVOX' ? 'ja' : char.hfTTS?.language
    const settings = wire(JSON.stringify({ ttsMode, ...fields }))
    if (typeof text !== 'string') text = typeof text === 'object' ? '' : String(text)
    let translated: string | undefined
    if (translates && webViewTranslator(db)) {
        translated = await (ttsMode === 'VOICEVOX' ? translateVox(text) : runTranslator(text, false, 'en', target))
    }
    let end: () => void
    try {
        end = await turn(stop)
    } catch {
        return
    }
    const cache = cacheState()
    let outcome: Speech
    let audio: Uint8Array | undefined
    let audioError: unknown
    try {
        outcome = await speechCommand<Speech>({
            kind: 'say', settings, text: wire(text), translated: translated === undefined ? undefined : wire(translated),
            httpError: wire(language.errors.httpError), translation, cache,
        })
        // The app core counts the session until the page has its audio.
        const kept = outcome.playback?.audio
        if (kept) await inSession(kept.session, takeKept('speech_take', kept.session)).then(bytes => { audio = bytes }, error => { audioError = error })
    } finally {
        end()
    }
    // Speech may finish long after translation, when the page is already using another translator.
    if (outcome.translations.length && cache.generation === cacheState().generation
        && JSON.stringify(translation) === JSON.stringify(wireSettings(getDatabase(), translates))) {
        for (const pair of outcome.translations) {
            rememberLiveTranslation(read(pair.text), read(pair.result), ttsMode === 'VOICEVOX', 'en', target)
        }
    }
    for (const message of outcome.alerts) alertError(read(message))
    const playback = outcome.playback
    if (playback) {
        try {
            if (!audio) throw audioError
            const gain = playback.gain === 'nonfinite' ? NaN : playback.gain ?? undefined
            await play(asBuffer(audio.buffer), read(playback.mime), { ttsMode, characterId: char.chaId }, gain)
        } catch (error) {
            alertError(read(playback.failurePrefix) + String(error))
        }
    }
}

export async function nativeVoiceList(list: 'elevenlab' | 'voicevox' | 'fishspeech', db: Database) {
    // Read before awaiting so the settings screen tracks key and URL edits.
    const settings = wire(JSON.stringify(voiceSettings(list, db)))
    // The settings screen shows one list. A newer one ends the older, whose session a speech may need.
    latestList.abort()
    latestList = new AbortController()
    const outcome = await speechCommand<Voices>({ kind: 'voices', list, settings }, latestList.signal)
    if ('threw' in outcome) throw thrown(read(outcome.threw))
    // ElevenLabs may successfully return a document with no voices member.
    return outcome.returned === null ? undefined : JSON.parse(read(outcome.returned))
}
