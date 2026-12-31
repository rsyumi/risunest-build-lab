import { language } from 'src/lang'
import { characterSetNames, characterSets } from '../characterSets'

// The sizes of a request that nothing was sent for. The core names a limit it meets while it prepares one with the prefix.
const requestSizes = new Set([
    'limit:json-bytes', 'limit:json-values', 'limit:owned-bytes', 'limit:text-units', 'limit:request-size-limit',
    'request-bytes', 'request-body-bytes', 'limit:request-bytes', 'limit:request-body-bytes',
])
// The same of a request that a plugin, a page step or a Lua script has to read.
const readRequestSizes = new Set(['limit:page-request', 'lua-request-limit'])

// The files that fit in a request, in MB, and in one that something has to read.
const requestFiles = '90'
const readRequestFiles = '45'

// The sizes only a reply can pass.
const replySizes = new Set([
    'encoded-bytes', 'layer-decoded-bytes', 'total-decoded-bytes', 'buffered-body-bytes', 'decoded-text-bytes', 'line-bytes',
    'ndjson-line-bytes', 'stream-line-bytes', 'stream-event-units', 'stream-output-units', 'output-value-units',
    'formatted-output-bytes', 'image-bytes',
].map(name => `limit:${name}`))

// The names of a chat whose messages do not fit in one read.
const longChat = new Set(['limit:history', 'history-limit'])

/** What the app core names in a refusal, as the setting or content the user knows. */
function part(name: string | null | undefined): string {
    const [, kind] = /^(?:limit:)?([A-Za-z]+)/.exec(name ?? '') ?? []
    switch (kind) {
        case 'lua': return 'Lua'
        case 'cbs': return 'CBS'
        case 'tools': return 'MCP'
        case 'tokenizer': return language.tokenizer
        case 'memory': return language.longTermMemory
        case 'modules': return language.modules
        // A script rule or a lorebook key past a regex limit is left out, so a regex can only stop a trigger.
        case 'trigger': case 'effect': case 'message': case 'regex': return language.triggerScript
        case 'banCharacterset': return language.banCharacterset
        case 'novelAiFormat': return 'NovelAI'
        case 'oobaFormat': return 'Ooba'
        case 'localStopStrings': return language.customStopWords
        case 'jsonSchema': return language.jsonSchema
        case 'plugins': return language.plugin
        default: return language.risuNest.nativeGeneration.anyPart
    }
}

function message(form: 'unsupported' | 'interaction', name: string | null | undefined): string {
    const texts = language.risuNest.nativeGeneration
    // Nothing the user wrote is at fault here: a later version of the app stored data this one cannot read.
    if (name === 'generationJournalVersion') return texts.newerData
    if (name && longChat.has(name)) return texts.longChat
    return texts[form].replace('{0}', () => part(name))
}

/** Whether a refusal named `name` is about the size of a request. */
export function isRequestTooLarge(name?: string | null): boolean {
    return !!name && (requestSizes.has(name) || readRequestSizes.has(name))
}

/** What the user reads when a request is too large to be given to a plugin. */
export function pluginRequestTooLargeMessage(): string {
    return language.errors.requestTooLarge.replace('{0}', readRequestFiles)
}

/** What the user reads when the app cannot generate a reply for the reason `name`. */
export function unsupportedReplyMessage(name?: string | null): string {
    if (name && isRequestTooLarge(name)) {
        return language.errors.requestTooLarge.replace('{0}', readRequestSizes.has(name) ? readRequestFiles : requestFiles)
    }
    if (name === 'preview-limit') return language.errors.previewTooLarge
    if (name && replySizes.has(name)) return language.risuNest.nativeGeneration.replyLimit
    return message('unsupported', name)
}

/** What a request ends with when its replies have characters of the excluded `set`. */
export function bannedReplyMessage(set: string): string {
    return language.bannedCharacterset(characterSetNames([set])[set])
}

/** The same for the app core, which finds the set by itself. `stored` can name one that the settings do not offer. */
export function bannedReplyText(stored?: readonly string[]): { text: string; names: Record<string, string> } {
    return { text: language.bannedCharacterset('{0}'), names: characterSetNames([...characterSets, ...(stored ?? [])]) }
}

/** What the user reads when an error without a text of its own ended the work. A report needs its `detail`. */
export function interruptedMessage(detail: string): string {
    return language.risuNest.nativeGeneration.interrupted.replace('{0}', () => detail)
}

/** What the user reads when the exchange between this page and the app core failed with `error` and ended the work. */
export function lostExchangeMessage(error: unknown): string {
    const detail = error && typeof error === 'object' && 'message' in error ? error.message : error
    return interruptedMessage(String(detail))
}

/** What the user reads when the app cannot run a trigger, a button or a form for the reason `name`. */
export function unsupportedInteractionMessage(name?: string | null): string {
    return message('interaction', name)
}
