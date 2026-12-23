// The TypeScript engine for callers whose web path calls it in place. In the app they call `textService` instead.
export { parseChatML } from '../parser/chatML'
export { applyMarkdownToNode, parseMarkdownSafe, postTranslationParse, risuChatParser } from '../parser/parser.svelte'

export const processScriptFull: typeof import('../process/scripts').processScriptFull = async (...input) =>
    (await import('../process/scripts')).processScriptFull(...input)
