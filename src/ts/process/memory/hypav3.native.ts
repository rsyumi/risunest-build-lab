import { getDatabase } from 'src/ts/storage/database.svelte'
import { replaceThoughtBlocks } from 'src/ts/parser/thoughts'
import { parseChatMLText } from 'src/ts/text/chatML'
import { inlayTokenRegex } from 'src/ts/util/inlayTokens'
import type { OpenAIChat } from '../index.svelte'
import { requestChatData } from '../request/request'
import { chatCompletion } from '../webllm'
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

/** Summarizes for the memory screens. A send writes its own summaries in the core. */
export async function summarize(oaiMessages: OpenAIChat[], isResummarize = false, signal?: AbortSignal, _nativeAux = false): Promise<string> {
    signal?.throwIfAborted()
    const { settings } = getCurrentHypaV3Preset()
    const messages = oaiMessages.map(({ role, content }) => `${role}: ${content.replace(inlayTokenRegex, '[Image]')}`).join('\n')
    const stored = isResummarize ? settings.reSummarizationPrompt : settings.summarizationPrompt
    const prompt = stored.trim() !== '' ? stored : isResummarize ? 'Re-summarize this summaries.'
        : '[Summarize the ongoing role story, It must also remove redundancy and unnecessary text and content from the output.]'
    const formated: OpenAIChat[] = await parseChatMLText(prompt.replaceAll('{{slot}}', messages))
        ?? [{ role: 'user', content: messages }, { role: 'system', content: prompt }]
    signal?.throwIfAborted()

    if (settings.summarizationModel === 'subModel') {
        const response = await requestChatData({ nativeAux: true, toolUse: 'memory', formated, bias: {}, useStreaming: false, noMultiGen: true }, 'memory', signal)
        signal?.throwIfAborted()
        if (response.type === 'streaming' || response.type === 'multiline') throw new Error('Unexpected response type')
        if (response.type === 'fail') throw new Error(response.result)
        return withoutThoughts(response.result, (text) => replaceThoughtBlocks(text, () => ''), 'thoughts')
    }

    // A WebLLM model takes the system message first.
    const system = formated.findIndex(({ role }) => role === 'system')
    if (system > 0) formated.unshift(...formated.splice(system, 1))
    const content = await chatCompletion(formated, settings.summarizationModel, {
        max_tokens: 8192, temperature: 0, extra_body: { enable_thinking: false },
    })
    signal?.throwIfAborted()
    return withoutThoughts(content, (text) => text.replace(/<think>[\s\S]*?<\/think>/g, ''), 'think')
}

function withoutThoughts(summary: string, strip: (text: string) => string, name: string): string {
    if (!summary || summary.trim().length === 0) throw new Error('Empty summary returned')
    const result = strip(summary).trim()
    if (result.length === 0) throw new Error(`Empty summary after removing ${name} content`)
    return result
}
