import type { CharacterDetail } from './persistentDataStore'
import { canonicalFieldJson } from './saveCoordinatorHelpers'

export function missingCharacterTtsConfig(chara: CharacterDetail) {
    switch (chara.ttsMode) {
        case 'novelai':
            if (chara.naittsConfig === undefined) return {
                field: 'naittsConfig', value: { customvoice: false, voice: 'Aini', version: 'v2' },
            } as const
            break
        case 'gptsovits':
            if (chara.gptSoVitsConfig === undefined) return {
                field: 'gptSoVitsConfig',
                value: {
                    url: '', use_auto_path: false, ref_audio_path: '', use_long_audio: false,
                    ref_audio_data: { fileName: '', assetId: '' }, volume: 1.0,
                    text_lang: 'auto', text: 'en', use_prompt: false, prompt_lang: 'en',
                    top_p: 1, temperature: 0.7, speed: 1, top_k: 5, text_split_method: 'cut0',
                },
            } as const
            break
        case 'fishspeech':
            if (chara.fishSpeechConfig === undefined) return {
                field: 'fishSpeechConfig',
                value: { model: { _id: '', title: '', description: '' }, chunk_length: 200, normalize: false },
            } as const
            break
        case 'openai':
            if (chara.oaiTTSConfig === undefined) return {
                field: 'oaiTTSConfig', value: { enabled: false, format: 'mp3' },
            } as const
            break
    }
    return null
}

// The basic and lore editors initialize an absent config on mount. Editing it still requires the speech tab.
export function windowedTtsDefault(before: CharacterDetail, live: CharacterDetail) {
    if (before.ttsMode !== live.ttsMode || (live.type !== undefined && live.type !== 'character') ||
        (before.type !== undefined && before.type !== 'character')) return null
    const config = missingCharacterTtsConfig(before)
    if (!config || live[config.field] === undefined) return null
    return canonicalFieldJson(live[config.field]) === canonicalFieldJson(config.value) ? config : null
}
