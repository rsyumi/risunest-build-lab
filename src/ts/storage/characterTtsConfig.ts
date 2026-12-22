import type { CharacterDetail } from './persistentDataStore'
import { canonicalValuesEqual } from './saveCoordinatorHelpers'

export function missingCharacterTtsConfig(chara: CharacterDetail, mode = chara.ttsMode) {
    switch (mode) {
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

// The character editor initializes an absent config when it mounts and when the speech provider changes.
export function windowedTtsDefault(before: CharacterDetail, live: CharacterDetail) {
    const config = missingCharacterTtsConfig(before, live.ttsMode)
    if (!config || live[config.field] === undefined) return null
    return canonicalValuesEqual(live[config.field], config.value) ? config : null
}
