import 'highlight.js/styles/atom-one-dark.min.css'
import { DisplayReadRecord } from '../process/scriptVariableReads'
import { DBState } from '../stores.svelte'
import { evaluateText, renderHighlightedMarkdown, selectedTextTarget } from '../text/textService'
import { prepareDisplaySource, prepareLiveDisplay, renderDisplayMarkdown, renderOnboardingHTML, type DisplayEngine } from './displayMarkdown.svelte'
import { trimMarkup, trimNativeMarkup, type DecodeStyle, type DisplayStyleResult } from './displaySink'
import { nativeDisplayStyles } from './nativeDisplayRender'
import type * as engine from './parser.svelte'

// Text is rendered natively. The page prepares its assets, sanitizes the HTML and puts the scoped styles in.

export { getAssetDistance as getDistance } from './assetLookup'
export { assetRegex, resetAssetsCache } from './displayAssets.svelte'
export { addMetadataToElement, sanitizeSafeMarkdown } from './displaySink'
export { hasher, risuEscape, risuUnescape } from './parserText'

/** Texts whose variable names change with every evaluation are shown after this many. */
const VARIABLE_ROUNDS = 8

/**
 * Evaluates a text over the chat variables `getChatVar` gives, such as answers that are not in the chat yet. The core
 * tells which variables a text read, so it is asked again until it had the value of each.
 */
async function evaluateOverVariables(
    text: string, getChatVar: ((key: string) => string) | undefined, { target = selectedTextTarget(), ...options }: Parameters<typeof evaluateText>[1] = {},
) {
    if (!getChatVar) return evaluateText(text, { ...options, target })
    const scriptstate: Record<string, string> = {}
    for (let round = 1; ; round++) {
        const reads = new DisplayReadRecord()
        const evaluated = await evaluateText(text, { ...options, target: { ...target, overrides: { ...target.overrides, scriptstate } }, reads })
        const missing = [...reads.keys].filter((key) => !Object.hasOwn(scriptstate, '$' + key))
        if (!missing.length || round === VARIABLE_ROUNDS) return evaluated
        for (const key of missing) scriptstate['$' + key] = getChatVar(key)
    }
}

/** Runs the CBS of a style that belongs to no display session. A style the app core does not answer is left out. */
const decodeStyle: DecodeStyle<Promise<DisplayStyleResult>> = async (_payload, context, decoded, reads) => {
    if (decoded === undefined) return { fallback: '' }
    const returnCssError = context.returnCSSError ?? DBState.db.returnCSSError ?? false
    try {
        const css = await evaluateOverVariables(decoded, context.getChatVar, { index: context.chatID, conditions: context.cbsConditions, reads })
        const [style] = await nativeDisplayStyles([Buffer.from(css).toString('hex')], returnCssError) ?? []
        return style && !('decoded' in style) ? style : { fallback: '' }
    } catch (error) {
        return { fallback: returnCssError ? `CSS ERROR: ${error}` : '' }
    }
}

export const trimNativeMarkdown: typeof engine.trimNativeMarkdown = (data, context, reads, signal, styles) =>
    trimNativeMarkup(data, context, decodeStyle, reads, signal, styles)

/** Shows only the styles in `preparedStyles`. */
export const trimMarkdown: typeof engine.trimMarkdown = (data, options = {}) => trimMarkup(data, options, () => ({ fallback: '' }))

const displayEngine: DisplayEngine = {
    trimNativeMarkdown,
    async renderMarkdown(data, settings, context) {
        try {
            return await renderHighlightedMarkdown(data, settings)
        } catch (error) {
            // The text still shows, without its formatting.
            console.error(error)
            if (context) {
                const { noticeDisplayMarkdownLeftOut } = await import('../process/scriptTimeoutNotice')
                noticeDisplayMarkdownLeftOut(context.characterId, context.conversationId)
            }
            return data
        }
    },
}

export const ParseMarkdown: typeof engine.ParseMarkdown = (
    data, charArg = null, mode = 'normal', chatID = -1, cbsConditions = {}, renderContext = {},
) => renderDisplayMarkdown(displayEngine, data, charArg, mode, chatID, cbsConditions, renderContext)

export const prepareNativeDisplaySource: typeof engine.prepareNativeDisplaySource = (projection, source, markup, signal) =>
    prepareDisplaySource(projection, source, markup, signal, () => source)

export const prepareNativeLiveDisplay: typeof engine.prepareNativeLiveDisplay = (projection, signal) =>
    prepareLiveDisplay(projection, prepareNativeDisplaySource, signal)

export const parseOnboardingHTML: typeof engine.parseOnboardingHTML = (
    data, char, deferredInlays, getChatVar,
) => renderOnboardingHTML(data, char, deferredInlays,
    (text) => evaluateOverVariables(text, getChatVar, { target: { ...selectedTextTarget(), characterId: char.chaId } }), trimNativeMarkdown, getChatVar)
