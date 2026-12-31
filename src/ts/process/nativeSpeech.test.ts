import { afterEach, beforeEach, expect, it, vi } from 'vitest'

const events = vi.hoisted(() => [] as unknown[])
// No mounted app to own the startup effects in the parser and stores.
vi.mock('svelte/internal/client', async original => ({
    ...await original<typeof import('svelte/internal/client')>(), effect_root: () => () => {},
}))
const runtime = vi.hoisted(() => ({ current: 'tauri' as 'tauri' | 'web' }))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() => ({ runtime: runtime.current, os: 'windows' })))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), ...(await import('../globalApi.testSupport')).tauriCoreModule(),
}))
vi.mock('@tauri-apps/plugin-http', async () => (await import('../globalApi.testSupport')).tauriHttpModule())
vi.mock('@tauri-apps/api/webviewWindow', async () => (await import('../globalApi.testSupport')).webviewWindowModule())
vi.mock('../alert', async original => ({
    ...await original<typeof import('../alert')>(), alertError: (message: string | Error) => { events.push(String(message)) },
}))
vi.mock('localforage', async () => (await import('../plugins/localforage.testSupport')).localforageModule(new Map()))
vi.mock('@browsermt/bergamot-translator', () => ({
    TranslatorBacking: class {},
    LatencyOptimisedTranslator: class {
        async translate(input: { text: string, from: string, to: string }) {
            events.push(input)
            return { target: { text: '  こんにちは  ' } }
        }
    },
}))
// The app build answers this module with its sibling.
vi.mock('../translator/webTranslator', () => import('../translator/webTranslator.native'))
vi.mock('@huggingface/transformers', () => ({
    env: {}, pipeline: async () => async (text: string) => {
        events.push(text)
        return { sampling_rate: 8000, audio: new Float32Array(8) }
    },
}))

import { invoke } from '@tauri-apps/api/core'
import { getDatabase, setDatabaseLite, type character, type Database } from '../storage/database.svelte'
import { getElevenTTSVoices, getFishSpeechModels, getVOICEVOXVoices, sayTTS, stopTTS } from './tts.native'
import { translate } from '../translator/translator'
import {
    getTTSPostprocessors, getTTSPreprocessors, registerTTSPostprocessor, registerTTSPreprocessor,
    unregisterTTSPostprocessor, unregisterTTSPreprocessor,
} from './ttsHooks'

function core(answer: (command: string, args: Record<string, any>) => unknown) {
    vi.mocked(invoke).mockImplementation((async (command: string, args: Record<string, any>) => answer(command, args)) as typeof invoke)
}

const char = (ttsMode: string, fields: Partial<character> = {}) => ({ chaId: 'speaker', ttsMode, ...fields }) as character
const playback = { mime: 'audio/wav', gain: 0.4, failurePrefix: 'TTS Error: ', audio: { session: 9, bytes: 3 } }

beforeEach(() => {
    setDatabaseLite({
        characters: [], translatorType: 'google', translator: 'ko', translatorInputLanguage: 'en', aiModel: 'gpt',
        elevenLabKey: 'synthetic', voicevoxUrl: 'https://voice.example', fishSpeechKey: 'synthetic-fish',
    } as unknown as Database)
    runtime.current = 'tauri'
    events.length = 0
    core(command => {
        events.push(command)
        return { done: { alerts: ['unexpected speech'], playback: null, translations: [] } }
    })
    vi.stubGlobal('fetch', async (url: string) => {
        events.push(url)
        return new Response(new Uint8Array([4, 5]))
    })
    vi.stubGlobal('AudioContext', class {
        async decodeAudioData(bytes: ArrayBuffer) { events.push([...new Uint8Array(bytes)]) }
        createBufferSource() { return { connect() {}, start() { events.push('started') }, stop() {} } }
        createGain() {
            return { connect() {}, gain: { set value(value: number) {
                if (!Number.isFinite(value)) throw new TypeError('Invalid gain')
                events.push(value)
            } } }
        }
    })
})

afterEach(() => {
    getTTSPreprocessors().forEach(unregisterTTSPreprocessor)
    getTTSPostprocessors().forEach(unregisterTTSPostprocessor)
    vi.unstubAllGlobals()
})

it('sends the prepared hook text and current settings, then alerts, postprocesses and plays with gain', async () => {
    const speaker = char('gptsovits', { ttsReadOnlyQuoted: true, gptSoVitsConfig: { volume: 1 } })
    registerTTSPreprocessor(({ text }) => ({ text: text + '!' }))
    registerTTSPreprocessor(({ text }) => ({ text: text.toUpperCase() }))
    registerTTSPostprocessor(({ audio, mimeType, characterId, ttsMode }) => {
        events.push([mimeType, characterId, ttsMode, ...new Uint8Array(audio)])
        return { audio: new Uint8Array([8, 9]).buffer }
    })
    core((command, args) => {
        if (command === 'speech_take' && args.session === 9) return new Uint8Array([1, 2, 3]).buffer
        events.push([command, args.request.kind, args.request.text, JSON.parse(args.request.settings), args.request.translation.experimentalGoogle])
        return { done: { alerts: ['first', 'second'], playback, translations: [] } }
    })
    getDatabase().useExperimentalGoogleTranslator = true
    speaker.gptSoVitsConfig.volume = 0.4
    await sayTTS(speaker, 'outside 「*hello*」')
    expect(events).toEqual([
        ['speech_start', 'say', 'HELLO!', { ttsMode: 'gptsovits', gptSoVitsConfig: { volume: 0.4 } }, true],
        'first', 'second', ['audio/wav', 'speaker', 'gptsovits', 1, 2, 3], [8, 9], 0.4, 'started',
    ])
})

it('stops before translation and speech when a preprocessor skips', async () => {
    registerTTSPreprocessor(() => ({ skip: true }))
    await sayTTS(char('VOICEVOX'), 'skipped')
    expect(events).toEqual([])
})

it('uses the stored-value rule for hook text and reports an invalid gain only after decoding', async () => {
    registerTTSPreprocessor(() => ({ text: 42 as unknown as string }))
    core((command, args) => {
        if (command === 'speech_take') return [1, 2, 3]
        events.push([args.request.text, JSON.parse(args.request.settings).gptSoVitsConfig.volume])
        return { done: { alerts: [], playback: { ...playback, gain: 'nonfinite' }, translations: [] } }
    })
    await sayTTS(char('gptsovits', { gptSoVitsConfig: { volume: Infinity } }), 'hello')
    expect(events).toEqual([['42', 'Infinity'], [1, 2, 3], 'TTS Error: TypeError: Invalid gain'])
})

it.each(['declined', 'lost'])('reports a %s start with the page translation without asking the service from the page', async start => {
    getDatabase().translatorType = 'bergamot'
    core((command, args) => {
        events.push([command, args.request.translated ?? args.request.list])
        if (start === 'lost') throw new Error('IPC unavailable')
        return { declined: 'services-budget' }
    })
    await sayTTS(char('VOICEVOX', { ttsSpeech: '1' }), 'hello')
    await expect(getVOICEVOXVoices()).rejects.toThrow('Speech request failed')
    expect(events).toEqual([
        { text: 'hello', from: 'en', to: 'ja', html: false }, ['speech_start', 'こんにちは'],
        'TTS Error: Error: Speech request failed', ['speech_start', 'voicevox'],
    ])
})

it('speaks with malformed translator settings when nothing is translated', async () => {
    Object.assign(getDatabase(), { translatorType: 'deepl', deeplOptions: undefined, translator: 7 })
    core((command, { request }) => {
        events.push([command, request.translation.translator])
        return { done: { alerts: [], playback: null, translations: [] } }
    })
    await sayTTS(char('elevenlab'), 'hello')
    await sayTTS(char('VOICEVOX'), 'hello')
    expect(events).toEqual([['speech_start', '7'], expect.stringContaining('TTS Error: TypeError')])
})

it('lets a fourth speech wait until the page has the audio of one of three, and Stop drops the waiting ones', async () => {
    vi.stubGlobal('speechSynthesis', { cancel() {} })
    vi.stubGlobal('SpeechSynthesisUtterance', class {})
    const ends = new Map<string, () => void>()
    core((command, { request, session }) => {
        if (command === 'speech_take') return new Promise(resolve => ends.set(`take ${session}`, () => resolve([1])))
        events.push(request.text)
        return new Promise(resolve => ends.set(request.text, () => resolve({ done: { alerts: [], translations: [],
            playback: request.text === 'b' ? playback : null } })))
    })
    const speak = (text: string) => sayTTS(char('elevenlab'), text)
    const running = ['a', 'b', 'c'].map(speak)
    const waiting = ['d', 'e'].map(speak)
    await vi.waitFor(() => expect(events).toEqual(['a', 'b', 'c']))
    ends.get('b')!()
    await vi.waitFor(() => expect(ends.has('take 9')).toBe(true))
    expect(events).toEqual(['a', 'b', 'c'])
    ends.get('take 9')!()
    await vi.waitFor(() => expect(events).toContain('d'))
    stopTTS()
    for (const text of ['a', 'c', 'd']) ends.get(text)!()
    await Promise.all([...running, ...waiting])
    expect(events.filter(event => typeof event === 'string').sort()).toEqual(['a', 'b', 'c', 'd', 'started'])
    const later = speak('f')
    await vi.waitFor(() => expect(events).toContain('f'))
    ends.get('f')!()
    await later
})

it('passes a WebView translation to Hugging Face with the translator language direction', async () => {
    getDatabase().translatorType = 'bergamot'
    core((command, args) => {
        events.push([command, args.request.translated])
        return { done: { alerts: [], playback: null, translations: [] } }
    })
    await sayTTS(char('huggingface', { hfTTS: { model: 'synthetic', language: 'ja' } }), 'source')
    expect(events).toEqual([{ text: 'source', from: 'ja', to: 'en', html: false }, ['speech_start', 'こんにちは']])
})

it('shares successful speech translations with the chat and leaves failed translations retryable', async () => {
    getDatabase().translator = 'en'
    getDatabase().aiModel = 'novellist'
    core((command, { request }) => {
        if (command === 'translation_start') return { done: { returned: 'fresh translation', alert: null } }
        const ok = request.text === 'おはよう'
        return { done: {
            alerts: ok ? [] : ['translation failed'], playback: null,
            translations: ok ? [{ text: request.text, result: 'morning' }] : [],
        } }
    })
    const speaker = char('huggingface', { hfTTS: { model: 'synthetic', language: 'ja' } })
    await sayTTS(speaker, 'おはよう')
    expect(await translate('おはよう', false)).toBe('morning')
    expect(await translate('morning', true)).toBe('おはよう')
    await sayTTS(speaker, 'こんにちは')
    expect(await translate('こんにちは', false)).toBe('fresh translation')
    core((command, { request }) => {
        if (command === 'translation_start') return { done: { returned: 'new provider', alert: null } }
        getDatabase().translatorType = 'deeplX'
        getDatabase().deeplXOptions = { url: 'https://translate.example', token: '' }
        return { done: {
            alerts: [], playback: null, translations: [{ text: request.text, result: 'old provider' }],
        } }
    })
    await sayTTS(speaker, 'こんばんは')
    expect(await translate('こんばんは', false)).toBe('new provider')
    expect(events).toEqual(['translation failed'])
})

it('cancels a stopped session without repeating a page request', async () => {
    core((command, args) => {
        if (command === 'speech_start') return { session: 12, need: {
            kind: 'fetch', url: 'https://voice.example/say', method: 'POST', body: null, headers: [], maxResponseBytes: 10,
        } }
        if (command === 'native_asset_bytes_probe') return false
        if (command === 'speech_cancel') events.push(['cancelled', args.session])
        else throw new Error('IPC unavailable')
    })
    await sayTTS(char('elevenlab'), 'hello')
    expect(events).toEqual(['https://voice.example/say', ['cancelled', 12], 'TTS Error: Error: Speech request failed'])
})

it('releases unclaimed audio if the page cannot receive it', async () => {
    core((command, args) => {
        if (command === 'speech_start') return { done: { alerts: [], playback, translations: [] } }
        if (command === 'speech_cancel') events.push(['cancelled', args.session])
        else throw new Error('IPC unavailable')
    })
    await sayTTS(char('openai'), 'hello')
    expect(events).toEqual([['cancelled', 9], 'TTS Error: Error: Speech request failed'])
})

it('asks the service and the voice list from the page in the web build', async () => {
    const web = await vi.importActual<typeof import('./tts')>('./tts')
    await web.sayTTS(char('elevenlab', { ttsSpeech: 'voice' }), 'test')
    vi.stubGlobal('fetch', async () => Response.json({ items: [{ _id: 'fish' }] }))
    expect(await web.getFishSpeechModels()).toEqual([{ _id: 'fish', title: '', description: '' }])
    expect(events).toEqual(['https://api.elevenlabs.io/v1/text-to-speech/voice', [4, 5], 'started'])
})

it('keeps WebSpeech and VITS on the device', async () => {
    vi.stubGlobal('SpeechSynthesisUtterance', class { constructor(public text: string) {} })
    vi.stubGlobal('speechSynthesis', {
        getVoices: () => [{ name: 'one' }, { name: 'two' }],
        speak: (speech: SpeechSynthesisUtterance) => { events.push([speech.text, speech.voice.name]) },
    })
    vi.stubGlobal('caches', { open: async () => ({}) })
    await sayTTS(char('webspeech', { ttsSpeech: 'two' }), 'page')
    await sayTTS(char('vits'), 'local')
    expect(events).toEqual([['page', 'two'], 'local', expect.arrayContaining([82, 73, 70]), 'started'])
})

it('returns the voice and model choices with the settings for the selected list', async () => {
    const choices = {
        elevenlab: [{ voice_id: '1', name: 'First' }],
        voicevox: [{ name: 'None', list: null }, { name: '音声', list: '[{"name":"A","id":"1"}]' }],
        fishspeech: [{ _id: '2', title: 'Second', description: 'sample' }],
    }
    core((command, { request }) => {
        events.push([command, request.kind, JSON.parse(request.settings)])
        return { done: { returned: JSON.stringify(choices[request.list as keyof typeof choices]) } }
    })
    expect(await getElevenTTSVoices()).toEqual(choices.elevenlab)
    expect(await getVOICEVOXVoices()).toEqual(choices.voicevox)
    getDatabase().fishSpeechKey = 'edited'
    expect(await getFishSpeechModels()).toEqual(choices.fishspeech)
    expect(events).toEqual([
        ['speech_start', 'voices', { elevenLabKey: 'synthetic' }],
        ['speech_start', 'voices', { voicevoxUrl: 'https://voice.example' }],
        ['speech_start', 'voices', { fishSpeechKey: 'edited' }],
    ])
})

it('ends a voice list that a newer one replaces, so a server that never answers keeps no speech waiting', async () => {
    const open = new Set<number>()
    let last = 0
    core((command, args) => {
        if (command === 'speech_cancel') open.delete(args.session)
        if (command === 'speech_resume') {
            open.delete(args.session)
            return { done: { returned: '[{"name":"A","list":null}]' } }
        }
        if (command !== 'speech_start') return
        if (args.request.kind === 'say') events.push('spoken')
        // The app core keeps five sessions of speeches and lists together.
        if (open.size === 5) return { declined: 'services-sessions' }
        if (args.request.kind === 'say') return { done: { alerts: [], playback: null, translations: [] } }
        open.add(++last)
        return { session: last, need: { kind: 'fetch', method: 'GET', url: JSON.parse(args.request.settings).voicevoxUrl,
            headers: [], body: null, readBody: 'always', maxResponseBytes: 1024 } }
    })
    vi.stubGlobal('fetch', async (url: string, { signal }: RequestInit) => {
        if (url.endsWith('/6')) return new Response('[]')
        return new Promise((_, reject) => {
            const end = () => { reject(signal!.reason) }
            if (signal?.aborted) end()
            signal?.addEventListener('abort', end)
        })
    })
    const replaced: Promise<unknown>[] = []
    for (let edit = 1; edit <= 5; edit++) {
        getDatabase().voicevoxUrl = `https://voice.example/${edit}`
        replaced.push(getVOICEVOXVoices().catch(error => error))
        // Some lists are replaced while they start, the others while the server is silent.
        if (edit % 2) await vi.waitFor(() => expect(last).toBe(edit))
    }
    await vi.waitFor(() => expect([...open]).toEqual([5]))
    await sayTTS(char('elevenlab'), 'hello')
    expect(events).toEqual(['spoken'])
    getDatabase().voicevoxUrl = 'https://voice.example/6'
    await expect(getVOICEVOXVoices()).resolves.toEqual([{ name: 'A', list: null }])
    await expect(Promise.all(replaced)).resolves.toEqual(Array(5).fill(expect.any(Error)))
    expect([...open]).toEqual([])
})

it('preserves missing ElevenLabs voices and a rejected VOICEVOX list without a second fetch', async () => {
    core((_, { request }) => ({ done: request.list === 'elevenlab' ? { returned: null } : { threw: 'TypeError: Bad voice list' } }))
    expect(await getElevenTTSVoices()).toBeUndefined()
    await expect(getVOICEVOXVoices()).rejects.toThrow(TypeError)
    expect(events).toEqual([])
})
