// Writes the case files the speech oracle (services-speech.oracle.test.ts) reads under
// tests/fixtures/rust-core/services/speech: `say`, calls of `sayTTS` in every network mode, and `voices`, the voice lists
// the character settings read. The cases are deterministic and use synthetic values only.
//
// A `say` case calls `sayTTS(character, text)` once on a freshly loaded module, with the case's character fields over
// `baseCharacter` and its database fields over `baseDb`. `replies` answers every request in order, whichever transport
// sends it, translation requests included; a request `new Request` or `fetch` refuses throws instead and takes no reply,
// and the reply to a `data:` URL is what the data URL processor gives for it. A reply is `{ status, headers, json | text | bytes (base64) | throws }`. `hook` is what the one registered TTS
// preprocessor returns, `assets` the stored assets by id (base64), `unset` the character fields the call's character
// lacks, and `decode: 'fail'` makes audio decoding reject.
// A case's `engine` names the part of its last alert that the TypeScript code writes; what follows it is text of the
// JavaScript engine or of the platform (a `SyntaxError` or `TypeError` message), which the Rust replay compares by
// error name only.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const out = process.argv[2] ?? resolve(dirname(fileURLToPath(import.meta.url)), '../../tests/fixtures/rust-core/services/speech')
mkdirSync(out, { recursive: true })

// What `language.errors.httpError` reads in the default language.
const httpError = 'Error: error in request:'

const baseDb = {
    translatorType: 'google',
    translator: 'ko',
    translatorInputLanguage: 'auto',
    aiModel: 'gpt-4o',
    usePlainFetch: false,
    deeplOptions: { key: 'synthetic-deepl-key', freeApi: false },
    deeplXOptions: { url: 'http://localhost:1188', token: '' },
    useExperimentalGoogleTranslator: false,
    noWaitForTranslate: true,
    elevenLabKey: 'synthetic-eleven-key',
    voicevoxUrl: 'http://localhost:50021',
    openAIKey: 'sk-synthetic',
    NAIApiKey: 'synthetic-nai-key',
    huggingfaceKey: 'hf_synthetic',
    fishSpeechKey: 'synthetic-fish-key',
}

const baseCharacter = {
    chaId: 'synthetic-character',
    ttsMode: 'elevenlab',
    ttsSpeech: 'synthetic-voice',
    ttsReadOnlyQuoted: false,
    voicevoxConfig: { SPEED_SCALE: 1, PITCH_SCALE: 0, INTONATION_SCALE: 1, VOLUME_SCALE: 1 },
    hfTTS: { model: 'synthetic/tts-model', language: 'en' },
    oaiVoice: '',
}

// What `navigator.userAgent` reads while the cases run.
const userAgent = 'SyntheticAgent/1.0 (synthetic)'

function write(name, cases, extra = {}) {
    writeFileSync(`${out}/${name}.cases.json`, JSON.stringify({ schema: 1, ...extra, cases }, null, 2) + '\n')
}

const b64 = bytes => Buffer.from(bytes).toString('base64')
const sound = label => b64(Buffer.from(`RIFF${label}WAVE`, 'latin1'))
const audio = (label, type, status = 200) => ({ status, headers: type === undefined ? [] : [['content-type', type]], bytes: sound(label) })
const json = (value, status = 200, headers = [['content-type', 'application/json']]) => ({ status, headers, json: value })
const text = (value, status = 200, headers = []) => ({ status, headers, text: value })
const bytes = (values, status = 200, headers = []) => ({ status, headers, bytes: b64(values) })
const fetchFailed = { throws: 'fetch failed' }
const google = (...texts) => ({ json: [texts.map(value => [value, 'source', null, null, 10]), null, 'en'] })

// Bytes that are not UTF-8: a lone continuation byte, a truncated three-byte sequence, an overlong form, a surrogate
// encoding, a byte order mark in the middle and one at the start of a second run.
const badUtf8 = [0x45, 0x80, 0x72, 0xe2, 0x82, 0x41, 0xc0, 0xaf, 0xed, 0xa0, 0x80, 0xef, 0xbb, 0xbf, 0x5a, 0xf0, 0x9f, 0x98]

const naiConfig = { customvoice: false, voice: 'Aini', version: 'v2' }
const oaiConfig = { enabled: false, format: 'mp3' }
const gptConfig = {
    url: 'http://127.0.0.1:9880',
    use_auto_path: false,
    ref_audio_path: 'C:/GPT-SoVITS',
    use_long_audio: false,
    ref_audio_data: { fileName: 'reference.wav', assetId: 'assets/reference-voice.wav' },
    volume: 1.0,
    text_lang: 'auto',
    text: 'en',
    use_prompt: false,
    prompt_lang: 'en',
    top_p: 1,
    temperature: 0.7,
    speed: 1,
    top_k: 5,
    text_split_method: 'cut0',
}
const gptAssets = { 'assets/reference-voice.wav': b64([0x52, 0x49, 0x46, 0x46, 0x00, 0xff, 0x10, 0x80, 0x7f, 0x3f]) }
const fishConfig = { model: { _id: 'synthetic-model-id', title: 'Synthetic', description: '' }, chunk_length: 200, normalize: false }
const voxQuery = {
    accent_phrases: [{ moras: [{ text: 'コ', vowel: 'o', vowel_length: 0.1 }], accent: 1, pause_mora: null, is_interrogative: false }],
    speedScale: 1, pitchScale: 0, intonationScale: 1, volumeScale: 1,
    prePhonemeLength: 0.1, postPhonemeLength: 0.1, outputSamplingRate: 24000, outputStereo: false, kana: "コ'",
}

function writeSay() {
    const cases = []
    // A character field given as `undefined` is removed from the character, `baseCharacter` included.
    const add = (id, mode, entry) => {
        const fields = { ttsMode: mode, ...entry.character }
        const unset = Object.keys(fields).filter(key => fields[key] === undefined)
        cases.push({ id, ...entry, character: fields, ...(unset.length === 0 ? {} : { unset }) })
    }

    // The text `sayTTS` hands to the preprocessors, and what the modes start from.
    add('prepare-empty-text', 'elevenlab', { text: '', replies: [] })
    add('prepare-stars-removed', 'elevenlab', { text: '*Hello* there **friend**', replies: [audio('a', 'audio/mpeg')] })
    add('prepare-only-stars', 'elevenlab', { text: '***', replies: [audio('a', 'audio/mpeg')] })
    add('prepare-quoted', 'elevenlab', { text: 'He said "Hello" and 「こんにちは」 then "bye」 *end*', character: { ttsReadOnlyQuoted: true }, replies: [audio('a', 'audio/mpeg')] })
    add('prepare-quoted-none', 'elevenlab', { text: 'No quotes here', character: { ttsReadOnlyQuoted: true }, replies: [audio('a', 'audio/mpeg')] })
    add('prepare-quoted-line-break', 'elevenlab', { text: '"broken\nline" then "ok" and 「a\u2028b」 「」""', character: { ttsReadOnlyQuoted: true }, replies: [audio('a', 'audio/mpeg')] })
    add('prepare-quoted-nested', 'elevenlab', { text: '「outer "inner" tail」 "x「y」z"', character: { ttsReadOnlyQuoted: true }, replies: [audio('a', 'audio/mpeg')] })
    add('prepare-quoted-truthy-string', 'elevenlab', { text: 'say "this" only', character: { ttsReadOnlyQuoted: 'yes' }, replies: [audio('a', 'audio/mpeg')] })
    add('hook-replaces-text', 'elevenlab', { text: 'Original', hook: { text: 'Replaced by hook' }, replies: [audio('a', 'audio/mpeg')] })
    add('hook-skips', 'elevenlab', { text: 'Skipped', hook: { skip: true }, replies: [] })
    add('mode-unknown', 'synthetic-mode', { text: 'Nothing', replies: [] })
    add('mode-empty', '', { text: 'Nothing', replies: [] })

    // ElevenLabs.
    add('eleven-basic', 'elevenlab', { text: 'Hello there', replies: [audio('eleven', 'audio/mpeg')] })
    add('eleven-content-type-missing', 'elevenlab', { text: 'Default type', replies: [audio('eleven')] })
    add('eleven-content-type-other', 'elevenlab', { text: 'Ogg type', replies: [audio('eleven', 'audio/ogg; codecs=opus')] })
    add('eleven-content-type-empty', 'elevenlab', { text: 'Empty type', replies: [audio('eleven', '')] })
    add('eleven-status-201', 'elevenlab', { text: 'Created', replies: [audio('eleven', 'audio/mpeg', 201)] })
    add('eleven-empty-key', 'elevenlab', { text: 'No key', db: { elevenLabKey: '' }, replies: [audio('eleven', 'audio/mpeg')] })
    add('eleven-voice-in-url', 'elevenlab', { text: 'Voice path', character: { ttsSpeech: 'voice id/목소리?x=1' }, replies: [audio('eleven', 'audio/mpeg')] })
    add('eleven-non-ascii-text', 'elevenlab', { text: '안녕 😀 "quote" \\ back\ttab \u0001', replies: [audio('eleven', 'audio/mpeg')] })
    add('eleven-status-401', 'elevenlab', { text: 'Denied', replies: [json({ detail: { status: 'invalid_api_key', message: 'Invalid API key' } }, 401)] })
    add('eleven-status-500-empty', 'elevenlab', { text: 'Empty error', replies: [text('', 500)] })
    add('eleven-error-bom', 'elevenlab', { text: 'Bom error', replies: [bytes([0xef, 0xbb, 0xbf, ...badUtf8], 400)] })
    add('eleven-transport', 'elevenlab', { text: 'Offline', replies: [fetchFailed] })
    add('eleven-key-above-latin1', 'elevenlab', { text: 'Wide key', db: { elevenLabKey: 'synthetic키' }, replies: [], engine: 'TTS Error: ' })
    add('eleven-key-padded', 'elevenlab', { text: 'Padded key', db: { elevenLabKey: ' synthetic-pad \t' }, replies: [audio('eleven', 'audio/mpeg')] })
    add('eleven-decode-fails', 'elevenlab', { text: 'Bad audio', decode: 'fail', replies: [audio('eleven', 'audio/mpeg')] })

    // VOICEVOX: a translation to Japanese, the audio query, then the synthesis.
    const vox = { character: { ttsSpeech: '3' } }
    add('vox-basic', 'VOICEVOX', { ...vox, text: 'Hello', replies: [google('こんにちは'), json(voxQuery), audio('vox', 'audio/wav')] })
    add('vox-query-status', 'VOICEVOX', { ...vox, text: 'Query fails', replies: [google('失敗'), json({ detail: 'x' }, 422)] })
    add('vox-synthesis-status', 'VOICEVOX', { ...vox, text: 'Synthesis fails', replies: [google('失敗'), json(voxQuery), text('Internal Server Error', 500)] })
    add('vox-synthesis-type', 'VOICEVOX', { ...vox, text: 'Wrong type', replies: [google('型'), json(voxQuery), audio('vox', 'audio/mpeg')] })
    add('vox-synthesis-type-missing', 'VOICEVOX', { ...vox, text: 'No type', replies: [google('型'), json(voxQuery), audio('vox')] })
    add('vox-url-empty', 'VOICEVOX', { ...vox, text: 'Default url', db: { voicevoxUrl: '' }, replies: [google('既定'), json(voxQuery), audio('vox', 'audio/wav')] })
    add('vox-config-values', 'VOICEVOX', {
        text: 'Config', character: { ttsSpeech: 8, voicevoxConfig: { SPEED_SCALE: 1.25, PITCH_SCALE: -0.05, INTONATION_SCALE: 1e21, VOLUME_SCALE: '2' } },
        replies: [google('設定'), json({ accent_phrases: [], kana: null, outputStereo: true, extra: 1 }), audio('vox', 'audio/wav')],
    })
    add('vox-query-text-characters', 'VOICEVOX', { ...vox, text: 'Characters', replies: [google('a b&c=d#e/f?g "h" 한 😀'), json(voxQuery), audio('vox', 'audio/wav')] })
    add('vox-query-lone-surrogate', 'VOICEVOX', { ...vox, text: 'Half a pair', replies: [google('half \ud800 pair')], engine: 'TTS Error: ' })
    add('vox-query-not-json', 'VOICEVOX', { ...vox, text: 'Garbage', replies: [google('ごみ'), text('not json'), ], engine: 'TTS Error: ' })
    add('vox-query-null', 'VOICEVOX', { ...vox, text: 'Null', replies: [google('ヌル'), json(null)] })
    add('vox-translation-alert', 'VOICEVOX', { ...vox, text: 'Untranslated', replies: [text('Server Error', 500), json(voxQuery), audio('vox', 'audio/wav')] })
    add('vox-translation-throws', 'VOICEVOX', { ...vox, text: 'Offline', replies: [fetchFailed, fetchFailed, fetchFailed, fetchFailed, fetchFailed, fetchFailed] })
    add('vox-query-transport', 'VOICEVOX', { ...vox, text: 'Offline query', replies: [google('オフライン'), fetchFailed] })
    add('vox-config-missing', 'VOICEVOX', { text: 'No config', character: { ttsSpeech: '1', voicevoxConfig: undefined }, replies: [google('なし'), json(voxQuery)] })
    add('vox-two-lines', 'VOICEVOX', { ...vox, text: 'First line\n\nSecond line', replies: [google('一行目'), google('二行目'), json(voxQuery), audio('vox', 'audio/wav')] })
    add('vox-empty-after-prepare', 'VOICEVOX', { ...vox, text: '**', replies: [json(voxQuery), audio('vox', 'audio/wav')] })

    // OpenAI through `globalFetch`.
    const oai = config => ({ character: { oaiTTSConfig: config, oaiVoice: 'nova' } })
    const custom = { enabled: true, baseURL: 'https://tts.example.test/v1///', apiKey: 'sk-custom', model: 'gpt-4o-mini-tts', voice: 'coral', format: 'wav' }
    add('openai-default', 'openai', { ...oai(oaiConfig), text: 'Hello OpenAI', replies: [audio('oai', 'audio/mpeg')] })
    add('openai-custom', 'openai', { ...oai(custom), text: 'Custom endpoint', replies: [audio('oai', 'audio/wav')] })
    add('openai-custom-blank-base', 'openai', { ...oai({ ...custom, baseURL: '   ', apiKey: '', voice: '' }), text: 'Blank base', replies: [audio('oai')] })
    add('openai-disabled-ignores-config', 'openai', { ...oai({ ...custom, enabled: false }), text: 'Disabled', replies: [audio('oai')] })
    add('openai-config-missing', 'openai', { character: { oaiTTSConfig: undefined, oaiVoice: '' }, text: 'No config', replies: [audio('oai')] })
    add('openai-no-key', 'openai', { ...oai(oaiConfig), db: { openAIKey: '' }, text: 'No key', replies: [audio('oai')] })
    add('openai-key-trimmed', 'openai', { ...oai({ ...custom, apiKey: '  sk-padded  ' }), text: 'Padded', replies: [audio('oai')] })
    add('openai-plain-fetch', 'openai', { ...oai(oaiConfig), db: { usePlainFetch: true }, text: 'Plain', replies: [audio('oai')] })
    add('openai-non-ascii-text', 'openai', { ...oai(oaiConfig), text: '한국어 😀 "q" \\', replies: [audio('oai')] })
    add('openai-status-400', 'openai', { ...oai(oaiConfig), text: 'Bad', replies: [json({ error: { message: 'Invalid voice', type: 'invalid_request_error' } }, 400)] })
    add('openai-status-invalid-utf8', 'openai', { ...oai(oaiConfig), text: 'Bytes', replies: [bytes(badUtf8, 500)] })
    add('openai-transport', 'openai', { ...oai(oaiConfig), text: 'Offline', replies: [fetchFailed] })
    add('openai-invalid-url', 'openai', { ...oai({ ...custom, baseURL: 'not a url' }), text: 'Invalid', replies: [], engine: httpError })
    add('openai-decode-fails', 'openai', { ...oai(oaiConfig), text: 'Bad audio', decode: 'fail', replies: [audio('oai')] })
    add('openai-header-above-latin1', 'openai', { ...oai({ ...custom, apiKey: 'sk-키' }), text: 'Wide key', replies: [], engine: httpError })
    add('openai-empty-after-prepare', 'openai', { ...oai(oaiConfig), text: '*', replies: [audio('oai')] })

    // NovelAI.
    const nai = { character: { naittsConfig: naiConfig } }
    add('novelai-basic', 'novelai', { ...nai, text: 'Hello NovelAI', replies: [audio('nai', 'audio/wav')] })
    add('novelai-empty-after-prepare', 'novelai', { ...nai, text: '**', replies: [] })
    add('novelai-encoded-text', 'novelai', { ...nai, text: "a b&c=d+e?f#g/h%i 'j' 한글 😀", replies: [audio('nai')] })
    add('novelai-custom-voice', 'novelai', { character: { naittsConfig: { customvoice: true, voice: 'my seed/1 한', version: 'v1' } }, text: 'Seed', replies: [audio('nai')] })
    add('novelai-version-odd', 'novelai', { character: { naittsConfig: { ...naiConfig, version: 'v2 "x"#frag' } }, text: 'Version', replies: [audio('nai')] })
    add('novelai-version-missing', 'novelai', { character: { naittsConfig: { voice: 'Aini' } }, text: 'No version', replies: [audio('nai')] })
    add('novelai-status-500', 'novelai', { ...nai, text: 'Fails', replies: [text('error', 500)] })
    add('novelai-transport', 'novelai', { ...nai, text: 'Offline', replies: [fetchFailed] })
    add('novelai-lone-surrogate', 'novelai', { ...nai, text: 'half \ud800 pair', replies: [], engine: 'TTS Error: ' })
    add('novelai-config-missing', 'novelai', { character: { naittsConfig: undefined }, text: 'No config', replies: [] })
    add('novelai-plain-fetch', 'novelai', { ...nai, db: { usePlainFetch: true }, text: 'Plain', replies: [audio('nai')] })
    add('novelai-key-empty', 'novelai', { ...nai, db: { NAIApiKey: '' }, text: 'No key', replies: [audio('nai')] })
    add('novelai-decode-fails', 'novelai', { ...nai, text: 'Bad audio', decode: 'fail', replies: [audio('nai')] })

    // Hugging Face inference.
    const hf = language => ({ character: { hfTTS: { model: 'synthetic/tts-model', language } } })
    add('hf-basic', 'huggingface', { ...hf('en'), text: 'Hello HF', replies: [audio('hf', 'audio/flac')] })
    add('hf-type-missing', 'huggingface', { ...hf('en'), text: 'No type', replies: [audio('hf')] })
    add('hf-translates', 'huggingface', { ...hf('ko'), text: 'Translate me', replies: [google('Translated'), audio('hf', 'audio/wav')] })
    add('hf-wait-then-audio', 'huggingface', { ...hf('en'), text: 'Loading', replies: [json({ error: 'loading', estimated_time: 1.5 }, 503), audio('hf', 'audio/wav')] })
    add('hf-wait-translates-again', 'huggingface', { ...hf('ja'), text: 'Again', replies: [google('一回'), json({ estimated_time: 0.25 }, 503), google('二回'), audio('hf', 'audio/wav')] })
    add('hf-wait-string-estimate', 'huggingface', { ...hf('en'), text: 'String', replies: [json({ estimated_time: '2' }, 503), audio('hf')] })
    add('hf-503-no-estimate', 'huggingface', { ...hf('en'), text: 'No estimate', replies: [json({ error: 'loading' }, 503)] })
    add('hf-503-text', 'huggingface', { ...hf('en'), text: 'Text 503', replies: [text('Service Unavailable', 503, [['content-type', 'text/plain']])] })
    add('hf-503-json-charset', 'huggingface', { ...hf('en'), text: 'Charset', replies: [json({ estimated_time: 1 }, 503, [['content-type', 'application/json; charset=utf-8']])] })
    add('hf-503-not-json', 'huggingface', { ...hf('en'), text: 'Garbage', replies: [text('{"estimated_time":', 503, [['content-type', 'application/json']])], engine: 'TTS Error: ' })
    add('hf-404', 'huggingface', { ...hf('en'), text: 'Missing', replies: [json({ error: 'Model not found' }, 404)] })
    add('hf-201', 'huggingface', { ...hf('en'), text: 'Created', replies: [audio('hf', 'audio/wav', 201)] })
    add('hf-transport', 'huggingface', { ...hf('en'), text: 'Offline', replies: [fetchFailed] })
    add('hf-config-missing', 'huggingface', { character: { hfTTS: undefined }, text: 'No config', replies: [] })
    add('hf-key-empty', 'huggingface', { ...hf('en'), db: { huggingfaceKey: '' }, text: 'No key', replies: [audio('hf')] })
    add('hf-translation-alert', 'huggingface', { ...hf('de'), text: 'Untranslated', replies: [text('Bad', 500), audio('hf')] })
    add('hf-empty-after-prepare', 'huggingface', { ...hf('ja'), text: '***', replies: [audio('hf')] })

    // GPT-SoVITS: the reference voice asset, the optional path request, then the synthesis.
    const gpt = (config = {}) => ({ character: { gptSoVitsConfig: { ...gptConfig, ...config } }, assets: gptAssets })
    add('gpt-basic', 'gptsovits', { ...gpt(), text: 'Hello GPT', replies: [audio('gpt')] })
    add('gpt-volume', 'gptsovits', { ...gpt({ volume: 0.5 }), text: 'Quiet', replies: [audio('gpt')] })
    add('gpt-volume-missing', 'gptsovits', { ...gpt({ volume: undefined }), text: 'Default volume', replies: [audio('gpt')] })
    add('gpt-prompt', 'gptsovits', { ...gpt({ use_prompt: true, prompt: 'Reference words 한' }), text: 'Prompted', replies: [audio('gpt')] })
    add('gpt-long-audio', 'gptsovits', { ...gpt({ use_long_audio: true, use_prompt: true, prompt: 'unused' }), text: 'Long', replies: [audio('gpt')] })
    add('gpt-auto-path', 'gptsovits', { ...gpt({ use_auto_path: true }), text: 'Auto', replies: [json({ message: 'D:/GPT-SoVITS-auto' }), audio('gpt')] })
    add('gpt-auto-path-status', 'gptsovits', { ...gpt({ use_auto_path: true }), text: 'Auto fails', replies: [json({ message: 'x' }, 500)] })
    add('gpt-auto-path-not-json', 'gptsovits', { ...gpt({ use_auto_path: true }), text: 'Auto garbage', replies: [text('oops')] })
    add('gpt-auto-path-transport', 'gptsovits', { ...gpt({ use_auto_path: true }), text: 'Auto offline', replies: [fetchFailed] })
    add('gpt-auto-path-message-missing', 'gptsovits', { ...gpt({ use_auto_path: true }), text: 'Auto missing', replies: [json({ path: 'x' }), audio('gpt')] })
    add('gpt-status-500', 'gptsovits', { ...gpt(), text: 'Fails', replies: [text('{"detail":"tts failed 한"}', 500)] })
    add('gpt-status-empty', 'gptsovits', { ...gpt(), text: 'Empty error', replies: [text('', 502)] })
    add('gpt-status-invalid-utf8', 'gptsovits', { ...gpt(), text: 'Bytes', replies: [bytes(badUtf8, 400)] })
    add('gpt-transport', 'gptsovits', { ...gpt(), text: 'Offline', replies: [fetchFailed] })
    add('gpt-asset-missing', 'gptsovits', { ...gpt({ ref_audio_data: { fileName: 'gone.wav', assetId: 'assets/gone.wav' } }), text: 'Gone', replies: [] })
    add('gpt-config-missing', 'gptsovits', { character: { gptSoVitsConfig: undefined }, text: 'No config', replies: [] })
    add('gpt-plain-fetch', 'gptsovits', { ...gpt({ use_auto_path: true }), db: { usePlainFetch: true }, text: 'Plain', replies: [json({ message: '/srv' }), audio('gpt')] })
    add('gpt-url-empty', 'gptsovits', { ...gpt({ url: '' }), text: 'No url', replies: [] })
    add('gpt-non-ascii-text', 'gptsovits', { ...gpt({ text_lang: 'ko' }), text: '한국어 "따옴표" 😀', replies: [audio('gpt')] })
    add('gpt-empty-after-prepare', 'gptsovits', { ...gpt(), text: '*', replies: [audio('gpt')] })

    // Fish Audio.
    const fish = (config = fishConfig) => ({ character: { fishSpeechConfig: config } })
    add('fish-basic', 'fishspeech', { ...fish(), text: 'Hello Fish', replies: [audio('fish', 'audio/mpeg')] })
    add('fish-model-unselected', 'fishspeech', { ...fish({ ...fishConfig, model: { _id: '', title: '', description: '' } }), text: 'No model', replies: [] })
    add('fish-model-missing', 'fishspeech', { ...fish({ chunk_length: 200, normalize: false }), text: 'Missing model', replies: [] })
    add('fish-config-missing', 'fishspeech', { character: { fishSpeechConfig: undefined }, text: 'No config', replies: [] })
    add('fish-options', 'fishspeech', { ...fish({ ...fishConfig, chunk_length: 100, normalize: true }), text: 'Options', replies: [audio('fish')] })
    add('fish-status-402', 'fishspeech', { ...fish(), text: 'Payment', replies: [json({ status: 402, message: 'No credit' }, 402)] })
    add('fish-status-empty', 'fishspeech', { ...fish(), text: 'Empty error', replies: [text('', 401)] })
    add('fish-status-invalid-utf8', 'fishspeech', { ...fish(), text: 'Bytes', replies: [bytes(badUtf8, 500)] })
    add('fish-transport', 'fishspeech', { ...fish(), text: 'Offline', replies: [fetchFailed] })
    add('fish-plain-fetch', 'fishspeech', { ...fish(), db: { usePlainFetch: true }, text: 'Plain', replies: [audio('fish')] })
    add('fish-key-empty', 'fishspeech', { ...fish(), db: { fishSpeechKey: '' }, text: 'No key', replies: [audio('fish')] })
    add('fish-key-above-latin1', 'fishspeech', { ...fish(), db: { fishSpeechKey: 'key키' }, text: 'Wide key', replies: [] })
    add('fish-non-ascii-text', 'fishspeech', { ...fish(), text: 'こんにちは 😀 "q"', replies: [audio('fish')] })
    add('fish-decode-fails', 'fishspeech', { ...fish(), text: 'Bad audio', decode: 'fail', replies: [audio('fish')] })
    add('fish-empty-after-prepare', 'fishspeech', { ...fish(), text: '**', replies: [audio('fish')] })

    // Base URLs in forms `new URL` accepts and serializes, and ones it refuses.
    const base = baseURL => oai({ ...custom, baseURL })
    add('openai-url-ipv6', 'openai', { ...base('http://[::1]:8000/v1'), text: 'IPv6', replies: [audio('oai', 'audio/wav')] })
    add('openai-url-dot-segments', 'openai', { ...base('https://tts.example.test/a/../v1/./'), text: 'Dots', replies: [audio('oai', 'audio/wav')] })
    add('openai-url-numeric-host', 'openai', { ...base('http://0x7f.1:8000/v1'), text: 'Numeric', replies: [audio('oai', 'audio/wav')] })
    add('openai-url-missing-slashes', 'openai', { ...base('https:tts.example.test/v1'), text: 'Slashes', replies: [audio('oai', 'audio/wav')] })
    add('openai-url-empty-user-info', 'openai', { ...base('https://@tts.example.test/v1'), text: 'User info', replies: [audio('oai', 'audio/wav')] })
    add('openai-url-punycode-invalid', 'openai', { ...base('https://xn--a.example.test/v1'), text: 'Label', replies: [], engine: httpError })
    add('openai-url-host-space', 'openai', { ...base('https://tts example.test/v1'), text: 'Space', replies: [], engine: httpError })
    add('openai-url-relative', 'openai', { ...base('/v1'), text: 'Relative', replies: [], engine: httpError })
    add('openai-url-refused-scheme', 'openai', { ...base('localhost:8000/v1'), text: 'Scheme', replies: [], engine: httpError })
    // The plugin reads a `data:` URL itself; the fragment keeps `/audio/speech` out of the body.
    add('openai-url-data', 'openai', { ...base(`data:audio/mpeg;base64,${sound('data')}#`), text: 'Data', replies: [audio('data', 'audio/mpeg')] })
    add('gpt-url-ipv6', 'gptsovits', { ...gpt({ url: 'http://[::1]:9880' }), text: 'IPv6', replies: [audio('gpt')] })
    add('gpt-url-ipv6-auto-path', 'gptsovits', { ...gpt({ url: 'http://[::1]:9880', use_auto_path: 'yes' }), text: 'IPv6 auto', replies: [json({ message: '/srv' }), audio('gpt')] })

    write('say', cases, { userAgent, httpError, baseDb, baseCharacter })
    return cases.length
}

function writeVoices() {
    const cases = []
    const add = (id, list, entry) => cases.push({ id, list, ...entry })
    const speakers = [
        { name: '四国めたん', speaker_uuid: 'x', styles: [{ name: 'ノーマル', id: 2 }, { name: 'あまあま', id: 0, type: 'talk' }] },
        { name: 'Synthetic', styles: [{ name: 'Plain', id: '7' }] },
    ]
    add('eleven-list', 'elevenlabs', { replies: [json({ voices: [{ voice_id: 'v1', name: 'Rachel' }, { voice_id: 'v2', name: '한' }] })] })
    add('eleven-list-missing', 'elevenlabs', { replies: [json({ detail: 'none' })] })
    add('eleven-list-status-ignored', 'elevenlabs', { replies: [json({ voices: [] }, 401)] })
    add('eleven-list-key-empty', 'elevenlabs', { db: { elevenLabKey: '' }, replies: [json({ voices: [1, null, 'x'] })] })
    add('eleven-list-not-json', 'elevenlabs', { replies: [text('<html>')], engine: '' })
    add('eleven-list-null', 'elevenlabs', { replies: [json(null)], engine: '' })
    add('eleven-list-transport', 'elevenlabs', { replies: [fetchFailed] })
    add('eleven-list-key-above-latin1', 'elevenlabs', { db: { elevenLabKey: '키' }, replies: [], engine: '' })
    add('eleven-list-key-null', 'elevenlabs', { db: { elevenLabKey: null }, replies: [json({ voices: [{ voice_id: 'v1' }] })] })
    add('eleven-list-key-number', 'elevenlabs', { db: { elevenLabKey: 7 }, replies: [json({ voices: [] })] })
    add('eleven-list-string', 'elevenlabs', { replies: [json('voices')] })
    add('vox-list', 'voicevox', { replies: [json(speakers)] })
    add('vox-list-empty', 'voicevox', { replies: [json([])] })
    add('vox-list-url-empty', 'voicevox', { db: { voicevoxUrl: '' }, replies: [json(speakers)] })
    add('vox-list-odd-styles', 'voicevox', { replies: [json([{ styles: [{ id: null }, { name: null, id: [1, 2] }, { name: { a: 1 }, id: 1.5 }] }])] })
    add('vox-list-not-array', 'voicevox', { replies: [json({ speakers })], engine: '' })
    add('vox-list-null', 'voicevox', { replies: [json(null)], engine: '' })
    add('vox-list-styles-missing', 'voicevox', { replies: [json([{ name: 'x' }])], engine: '' })
    add('vox-list-style-null', 'voicevox', { replies: [json([{ name: 'x', styles: [null] }])], engine: '' })
    add('vox-list-not-json', 'voicevox', { replies: [text('nope', 404)], engine: '' })
    add('vox-list-transport', 'voicevox', { replies: [fetchFailed] })
    add('novelai-list', 'novelai', { replies: [] })
    add('openai-list', 'openai', { replies: [] })
    write('voices', cases, { baseDb })
    return cases.length
}

console.log(`say ${writeSay()}, voices ${writeVoices()}`)
