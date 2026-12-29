import markdownit from 'markdown-it'
import { loadLoreBookV3PromptFromCompatibilitySnapshot } from '../process/lorebook.svelte'
import { processScriptFull } from '../process/scripts'
import { applyChatTemplate } from '../process/templates/chatTemplate'
import { getChatVar } from '../parser/chatVar.svelte'
import { postTranslationParse, renderMarkdownText, risuChatParser, type MarkdownRenderSettings, type simpleCharacterArgument } from '../parser/parser.svelte'
import type { OpenAIChat } from '../process/index.svelte'
import { recordChatVariableReads } from '../process/scriptVariableReads'
import type {
    EditProcessInput, EditProcessResult, EvaluatedText, LoreActivation, TextInput, TextOptions, TextTarget,
} from './textService'

/** The text service of the web build, on the TypeScript engine. No other module of this folder imports that engine. */

export function evaluateTexts(texts: TextInput[], { database, currentTime }: TextTarget, options: TextOptions): EvaluatedText[] {
    const written = new Map<string, string>()
    return texts.map(({ text, index, conditions, charaName, reads, web, ...input }) => {
        const writes: EvaluatedText['writes'] = []
        return {
            text: recordChatVariableReads(reads, () => risuChatParser(text, {
                db: database, chatID: index, chara: charaName, cbsConditions: conditions, currentTime,
                getChatVar: (key) => written.get(key) ?? getChatVar(key, database),
                setChatVar: (key, value) => {
                    written.set(key, value)
                    writes.push([key, value])
                },
                ...options, ...input, ...web,
            })),
            writes,
        }
    })
}

export async function runEditProcess({ text, index, conditions }: EditProcessInput, { database, characterId }: TextTarget): Promise<EditProcessResult> {
    const character = database.characters.find((candidate) => candidate.chaId === characterId)
    const result = await processScriptFull(character, text, 'editprocess', index, conditions)
    return { text: result.data, edits: [], emotions: [] }
}

/** The character of a text that belongs to no message. */
const noCharacter: simpleCharacterArgument = { type: 'simple', customscript: [], virtualscript: null, emotionImages: [], chaId: 'simple' }

export async function runEditDisplay(text: string, signal?: AbortSignal): Promise<string> {
    return (await processScriptFull(noCharacter, text, 'editdisplay', -1, {}, { signal })).data
}

export function renderChatTemplate(messages: readonly OpenAIChat[], template: { type: string, custom: string }): string {
    return applyChatTemplate([...messages], template)
}

export function activateLore(): Promise<LoreActivation> {
    return loadLoreBookV3PromptFromCompatibilitySnapshot()
}

export function renderMarkdownTexts(texts: string[], options: { inline?: boolean } = {}): string[] {
    return texts.map((text) => renderMarkdownText(text, options.inline))
}

export function renderPostTranslation(text: string, settings?: MarkdownRenderSettings): Promise<string> {
    return postTranslationParse(text, settings)
}

// The zero preset starts with paragraphs and plain text only; everything else stays literal unless enabled here.
// HTML and tables are intentionally absent.
const releaseNotes = markdownit('zero', { breaks: true }).enable([
    'heading',
    'list',
    'hr',
    'blockquote',
    'fence',
    'newline',
    'escape',
    'entity',
    'backticks',
    'emphasis',
    'link',
    'image',
])

export function renderReleaseNotes(markdown: string): string {
    return releaseNotes.render(markdown)
}
