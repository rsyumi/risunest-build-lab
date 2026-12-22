import { language } from 'src/lang'

/** What the app core names in a refusal, as the setting or content the user knows. */
function part(name: string | null | undefined): string {
    const [kind] = /^[A-Za-z]+/.exec(name ?? '') ?? []
    switch (kind) {
        case 'lua': return 'Lua'
        case 'cbs': return 'CBS'
        // `regex.` is a script. The other regular expressions belong to the lorebook.
        case 'regex': return name.startsWith('regex.') ? language.regexScript : language.loreBook
        case 'unicode': return language.loreBook
        case 'tools': return 'MCP'
        case 'tokenizer': case 'tokenizerModel': return language.tokenizer
        case 'memory': return language.longTermMemory
        case 'model': return language.model
        case 'modules': return language.modules
        case 'triggers': case 'triggerEffect': case 'effect': case 'message': return language.triggerScript
        case 'additional': case 'header': case 'max': return language.additionalParams
        case 'jsonSchema': return language.jsonSchema
        case 'banCharacterset': return language.banCharacterset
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
