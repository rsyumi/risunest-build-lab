import type { CbsHistoryAccess } from './cbsHistoryAccess'
import { getModelInfo, LLMTokenizer } from './model/modellist'
import { hasCbsSyntax, unescapeBiasText } from './parser/cbsSyntax'
import { pluginV2 } from './plugins/plugins.svelte'
import { tokenizeTransformers } from './process/transformers'
import { type character, type Chat, type Database, getCurrentCharacter, getDatabase } from './storage/database.svelte'
import { expandTexts } from './text/expandTexts'
import { selectedTextTarget, TextServiceError, type TextOptions, type TextTarget } from './text/textService'
import { isNativeModelTokenizerId } from './tokenizer/nativeTokenizer'
import { nativeTokenizerCounts, nativeTokenizerIds } from './tokenizer/nativeTokenizerCoalescer'
import { resolveProductionNativeTokenizerId, type ProductionNativeTokenizerId } from './tokenizer/nativeTokenizerProduction'

export const tokenizerList = [
    ['tik', 'Tiktoken (OpenAI)'],
    ['mistral', 'Mistral'],
    ['novelai', 'NovelAI'],
    ['claude', 'Claude'],
    ['llama', 'Llama'],
    ['llama3', 'Llama3'],
    ['novellist', 'Novellist'],
    ['gemma', 'Gemma'],
    ['cohere', 'Cohere'],
    ['deepseek', 'DeepSeek'],
    ['deepseek-v4', 'DeepSeek V4'],
    ['glm4', 'GLM4'],
    ['glm5', 'GLM5'],
] as const

// The app ships no other tokenizer for a text the native one refuses.
async function refuse(): Promise<never> {
    throw new Error('The tokenizer could not read this text')
}

// The native tokenizers read well-formed text only.
const wellFormed = (texts: string[]) => texts.map(text => text.replace(/\p{Surrogate}/gu, '\ufffd'))

export async function encodeWithTokenizer(data: string, tokenizerType: string) {
    const tokenizerId = isNativeModelTokenizerId(tokenizerType) ? tokenizerType
        : tokenizerType === 'o200k_base' ? 'o200k_base' : 'cl100k_base'
    return (await nativeTokenizerIds(tokenizerId, wellFormed([data]), refuse))[0]
}

function modelTokenizerId(tokenizer: LLMTokenizer, googleClaudeTokenizing: boolean): ProductionNativeTokenizerId | null {
    switch (tokenizer) {
        case LLMTokenizer.tiktokenO200Base: return 'o200k_base'
        case LLMTokenizer.NovelList: return 'novellist'
        case LLMTokenizer.Claude: return 'claude'
        case LLMTokenizer.NovelAI: return 'novelai'
        case LLMTokenizer.Mistral: return 'mistral'
        case LLMTokenizer.Llama: return 'llama'
        case LLMTokenizer.GoogleCloud: return googleClaudeTokenizing ? null : 'gemma'
        case LLMTokenizer.Gemma: return 'gemma'
        case LLMTokenizer.DeepSeek: return 'deepseek'
        case LLMTokenizer.DeepSeekV4: return 'deepseek-v4'
        case LLMTokenizer.GLM4: return 'glm4'
        case LLMTokenizer.GLM5: return 'glm5'
        case LLMTokenizer.Cohere: return 'cohere'
        case LLMTokenizer.Local: return null
        default: return 'cl100k_base'
    }
}

// Null for a tokenizer that runs outside the native ones: a plugin's own, a Hugging Face model, or Google's count API.
function nativeTokenizerId(db: Database): ProductionNativeTokenizerId | null {
    return resolveProductionNativeTokenizerId({
        isTauri: true,
        aiModel: db.aiModel,
        customTokenizer: db.customTokenizer,
        modelTokenizerId: modelTokenizerId(getModelInfo(db.aiModel).tokenizer, db.googleClaudeTokenizing),
        pluginTokenizer: pluginV2.providerOptions.get(db.currentPluginProvider)?.tokenizer,
    })
}

async function counts(texts: string[], db: Database): Promise<number[]> {
    const tokenizerId = nativeTokenizerId(db)
    if (tokenizerId) return await nativeTokenizerCounts(tokenizerId, wellFormed(texts), refuse)
    const counted: number[] = []
    for (const text of texts) counted.push(await countOutsideNative(text, db))
    return counted
}

async function countOutsideNative(text: string, db: Database): Promise<number> {
    if (db.aiModel === 'custom') {
        return (await pluginV2.providerOptions.get(db.currentPluginProvider)?.tokenizerFunc?.(text) ?? [0]).length
    }
    if (getModelInfo(db.aiModel).tokenizer === LLMTokenizer.Local) {
        if (!db.aiModel.startsWith('hf:::')) {
            throw new Error('Local tokenization requires a Hugging Face model (hf:::).')
        }
        return (await tokenizeTransformers(text, db.aiModel.slice(5))).length
    }
    return await countWithGoogle(text, db) ?? (await nativeTokenizerCounts('gemma', wellFormed([text]), refuse))[0]
}

const googleCounts = new Map<string, number>()

async function countWithGoogle(text: string, db: Database): Promise<number | null> {
    const { internalID } = getModelInfo(db.aiModel)
    const key = text + internalID
    const counted = googleCounts.get(key)
    if (counted !== undefined) return counted
    const response = await fetch(`https://generativelanguage.googleapis.com/v1beta/models/${internalID}:countTokens?key=${db.google?.accessToken}`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ contents: [{ parts: [{ text }] }] }),
    })
    if (response.status !== 200) return null
    const count = (await response.json()).totalTokens as number
    googleCounts.set(key, count)
    return count
}

/** `db` picks the tokenizer; the settings window passes the preset it edits. */
export async function tokenize(data: string, db: Database = getDatabase()): Promise<number> {
    return (await counts([data], db))[0]
}

export async function tokenizeAccurate(data: string, consistantChar?: boolean, db?: Database, historyAccess?: CbsHistoryAccess): Promise<number> {
    return (await tokenizeAccurateList([data], consistantChar, db, historyAccess))[0]
}

/** Counts each text after its CBS. The core reads the messages itself, so a history the caller prepared is not used. */
export async function tokenizeAccurateList(texts: string[], consistantChar?: boolean, db: Database = getDatabase(), _historyAccess?: CbsHistoryAccess): Promise<number[]> {
    const sources = texts.map(text => text.replace('{{slot}}', ''))
    return await counts(await expandForCount(sources, selectedTextTarget(db), { tokenizeAccurate: true, consistantChar }), db)
}

/** The parser of the web build always answers, so a text the core cannot evaluate counts as it is written. */
async function expandForCount(texts: string[], target: TextTarget, options: TextOptions): Promise<string[]> {
    try {
        return await expandTexts(texts, target, options)
    } catch (error) {
        if (!(error instanceof TextServiceError) || error.code === 'failed') throw error
        if (texts.length === 1) return texts
        return (await Promise.all(texts.map(text => expandForCount([text], target, options)))).flat()
    }
}

/** Removes the result an earlier version stored for a ban. The core computes the tokens of a ban on every send. */
export function forgetStrongBan(text: string): void {
    const data = unescapeBiasText(text)
    if (!hasCbsSyntax(data)) localStorage.removeItem('strongBan_' + data)
}

/** Runs independent counts using the tokenizer selected by db. Native counts start together and go out in one request. */
export async function countTogether<T extends unknown[]>(db: Database, ...tasks: { [K in keyof T]: () => Promise<T[K]> }): Promise<T> {
    const runs = tasks as (() => Promise<unknown>)[]
    if (nativeTokenizerId(db)) return await Promise.all(runs.map(task => task())) as T
    const results: unknown[] = []
    for (const task of runs) results.push(await task())
    return results as T
}

export async function getCharToken(char?: character | null, db: Database = getDatabase()) {
    char ||= getCurrentCharacter()
    const lore = char.globalLore.map(entry =>
        entry.content.split('\n').filter(line => line !== '' && !line.startsWith('@@')).join('\n'))
    // The first three texts are the persistent ones.
    const texts = [char.desc, char.personality ?? '', char.scenario ?? '', ...lore]
        .map(text => text.replace(/{{char}}/g, char.name).replace(/<char>/g, char.name))
    const sum = (values: number[]) => values.reduce((total, value) => total + value, 0)
    const counted = await counts(texts, db)
    return { persistant: sum(counted.slice(0, 3)), dynamic: sum(counted.slice(3)) }
}

export async function getChatToken(chat: Chat): Promise<number> {
    const counted = await counts(chat.message.map(message => message.data), getDatabase())
    return counted.reduce((total, value) => total + value, 0)
}
