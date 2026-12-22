import { getDatabase } from 'src/ts/storage/database.svelte'
import type { HypaV3Preset, HypaV3Settings } from './hypav3'

export function getCurrentHypaV3Preset(): HypaV3Preset {
    const db = getDatabase()
    const preset = db.hypaV3Presets?.[db.hypaV3PresetId]
    if (!preset) {
        throw new Error('Preset not found. Please select a valid preset.')
    }
    return preset
}

export function createHypaV3Preset(name = 'New Preset', existingSettings = {}): HypaV3Preset {
    const settings: HypaV3Settings = {
        summarizationModel: 'subModel',
        summarizationPrompt: '',
        reSummarizationPrompt: '',
        memoryTokensRatio: 0.2,
        extraSummarizationRatio: 0,
        maxChatsPerSummary: 6,
        recentMemoryRatio: 0.4,
        similarMemoryRatio: 0.4,
        enableSimilarityCorrection: false,
        preserveOrphanedMemory: false,
        processRegexScript: false,
        doNotSummarizeUserMessage: false,
        summaryChunkSeparator: '\\n\\n',
        useExperimentalImpl: false,
        summarizationRequestsPerMinute: 20,
        summarizationMaxConcurrent: 1,
        embeddingRequestsPerMinute: 100,
        embeddingMaxConcurrent: 1,
        alwaysToggleOn: false,
        queryChatCount: 3,
    }
    if (existingSettings && typeof existingSettings === 'object' && !Array.isArray(existingSettings)) {
        for (const [key, value] of Object.entries(existingSettings)) {
            if (key in settings && typeof value === typeof settings[key]) settings[key] = value
        }
    }
    return { name, settings }
}
