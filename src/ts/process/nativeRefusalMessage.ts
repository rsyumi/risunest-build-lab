import { language } from 'src/lang'

/** What the app core names in a refusal, as the setting or content the user knows. */
function part(name: string | null | undefined): string {
    const [kind] = /^[A-Za-z]+/.exec(name ?? '') ?? []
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
    return texts[form].replace('{0}', () => part(name))
}

/** What the user reads when the app cannot generate a reply for the reason `name`. */
export function unsupportedReplyMessage(name?: string | null): string {
    return message('unsupported', name)
}

/** What the user reads when the app cannot run a trigger, a button or a form for the reason `name`. */
export function unsupportedInteractionMessage(name?: string | null): string {
    return message('interaction', name)
}
