import { parseArray, makeArray } from '../cbsPure';
import { hasCbsSyntax } from './cbsSyntax';
import { hideStyleRuleImages } from './hideImages';
import { CbsHistoryAccessError, type CbsHistoryAccess } from '../cbsHistoryAccess';
import type { SharedHistory } from '../process/sharedHistory';
import markdownit from 'markdown-it'
import { appVer, getDatabase, type Database, type character, type loreBook } from '../storage/database.svelte';
import { DBState } from '../stores.svelte';
import { isTauri } from "src/ts/platform"
import { getChatVar, setChatVar, getGlobalChatVar } from './chatVar.svelte';
import { DisplayReadRecord, noteChatVariableRead, noteUntrackedVariableRead } from '../process/scriptVariableReads';
import type { ProcessScriptCaptureContext } from '../process/scripts';
import { get } from 'svelte/store';
import css, { type CssAtRuleAST, type CssDeclarationAST } from '@adobe/css-tools'
import { selectedCharID } from '../stores.svelte';
import { calculateCbsExpression } from '../process/cbsArithmetic';
import { getPersonaPrompt, getUserName, pickHashRand } from '../util';
import { DeferredInlayMarkerRegistry } from '../process/files/inlayRenderSource';
import type { NativeDisplayStyles } from './nativeDisplayRender';
import type { BoundedLiveChatParserProjection, PreparedDisplaySource } from '../selectedConversationLiveParserProjection';
import { getModuleLorebooks, getModules, type RisuModule } from '../process/modules';
import hljs from 'highlight.js/lib/core'
import 'highlight.js/styles/atom-one-dark.min.css'
import { language } from 'src/lang';
import katex from 'katex'
import { getModelInfo } from '../model/modellist';
import { registerCBS, type matcherArg, type RegisterCallback } from '../cbs';
import cssSelectorParser from 'postcss-selector-parser'
import {
    sanitizeSafeMarkdown,
    trimMarkup,
    trimNativeMarkup,
    type DisplayStyleResult,
    type TrimMarkdownRenderContext,
} from './displaySink';
import { risuEscape, risuUnescape, type CbsConditions, type MarkdownRenderSettings, type simpleCharacterArgument } from './parserText';
import { prepareDisplaySource, prepareLiveDisplay, renderDisplayMarkdown, renderOnboardingHTML, type DisplayEngine, type ParseMarkdownRenderContext } from './displayMarkdown.svelte';
import { ByteBudgetLru } from '../util/byteBudgetLru';
import { getRuntimePerformanceBudgets, subscribeRuntimePerformanceProfile } from '../runtimePerformanceProfile';

export { hasher, risuEscape, risuUnescape, type CbsConditions, type MarkdownRenderSettings, type simpleCharacterArgument } from './parserText';
export { addMetadataToElement, sanitizeSafeMarkdown, type PreparedDisplayStyles, type TrimMarkdownRenderContext } from './displaySink';
export { assetRegex, resetAssetsCache } from './displayAssets.svelte';
export type { ParseMarkdownRenderContext } from './displayMarkdown.svelte';
export { getAssetDistance as getDistance } from './assetLookup';

const markdownItOptions = {
    html: true,
    breaks: true,
    linkify: false,
    typographer: true,
    quotes: '\u{E9b0}\u{E9b1}\u{E9b2}\u{E9b3}', //placeholder characters to convert to real quotes
}

const md = markdownit(markdownItOptions)
const mdHighlight = markdownit({
    highlight: function (str, lang) {
        if(lang){
            return `<pre-hljs-placeholder lang="${lang}">`+ str +'</pre-hljs-placeholder>';
        }
        return ''
    },
    ...markdownItOptions
})

md.disable(['code'])
mdHighlight.disable(['code'])

function renderMarkdown(md:markdownit, data:string, settings: MarkdownRenderSettings = DBState.db, inline = false){
    let quotes = ['“', '”', '‘', '’']
    if(settings.customQuotes){
        quotes = settings.customQuotesData ?? quotes
    }
    data = data.replace(/\$\$(.*?)\$\$/gs, (
        match:string,
        content:string,
    ) => {

        try {
            content = content
                .replace(/\uE9b8/gu, '{')
                .replace(/\uE9b9/gu, '}')
                .replace(/\uE9ba/gu, '(')
                .replace(/\uE9bb/gu, ')')
            const rendered = katex.renderToString(content, {
                displayMode: false,
                throwOnError: true,
                output: 'mathml'
            })
            return rendered
        } catch (error) {
            console.error('KaTeX render error:', error)
            return match
        }
    })
    let text = risuUnescape(md[inline ? 'renderInline' : 'render'](data.replace(/“|”/g, '"').replace(/‘|’/g, "'")))

    if(settings.unformatQuotes){
        text = text.replace(/\uE9b0/gu, quotes[0]).replace(/\uE9b1/gu, quotes[1])
        text = text.replace(/\uE9b2/gu, quotes[2]).replace(/\uE9b3/gu, quotes[3])
    }
    else if(settings.blockquoteStyling){
        text = text.replace(/\uE9b0(.+?)\uE9b1/gum, (full, content) => {
            content = content.replace(/\uE9b2/gu, '<mark risu-mark="quote1">' + quotes[2]).replace(/\uE9b3/gu, quotes[3] + '</mark>')
            return `<br><br><mark risu-mark="blockquote2">${quotes[0]}${content}${quotes[1]}</mark><br><br>`
        }).replace(/\uE9b2(.+?)\uE9b3/gum, (full, content) => {
            return `<br><br><mark risu-mark="blockquote1">${quotes[2]}${content}${quotes[3]}</mark><br><br>`
        })

        //clean up any unmatched quote marks
        text = text.replace(/\uE9b0/gu,  quotes[0]).replace(/\uE9b1/gu, quotes[1])
        text = text.replace(/\uE9b2/gu, quotes[2]).replace(/\uE9b3/gu, quotes[3])
        
    }
    else{
        text = text.replace(/\uE9b0/gu, '<mark risu-mark="quote2">' + quotes[0]).replace(/\uE9b1/gu, quotes[1] + '</mark>')
        text = text.replace(/\uE9b2/gu, '<mark risu-mark="quote1">' + quotes[2]).replace(/\uE9b3/gu, quotes[3] + '</mark>')
    }

    return text
}

async function renderHighlightableMarkdown(data:string, settings?: MarkdownRenderSettings) {
    let rendered = renderMarkdown(mdHighlight, data, settings)
    const highlightPlaceholders = rendered.match(/<pre-hljs-placeholder lang="(.+?)">(.+?)<\/pre-hljs-placeholder>/gms)
    if (!highlightPlaceholders){
        return rendered
    }

    for (const placeholder of highlightPlaceholders){
        try {
            let lang = placeholder.match(/lang="(.+?)"/)?.[1]
            const code = placeholder.match(/<pre-hljs-placeholder lang=".+?">(.+?)<\/pre-hljs-placeholder>/ms)?.[1]
            if (!lang || !code){
                continue
            }
            //import language if not already loaded
            //we do not refactor this to a function because we want to keep vite to only import the languages that are needed
            let languageModule: typeof import('highlight.js/lib/languages/*')|null = null
            let fileExt = ''

            switch(lang){
                case 'bash':{
                    fileExt = 'sh'
                    lang = 'bash'
                    if(!hljs.getLanguage('bash')){
                        languageModule = await import('highlight.js/lib/languages/bash')
                    }
                    break
                }
                case 'c':
                case 'cpp':{
                    fileExt = lang
                    lang = 'cpp'
                    if(!hljs.getLanguage('cpp')){
                        languageModule = await import('highlight.js/lib/languages/cpp')
                    }
                    break
                }
                case 'cs':
                case 'csharp':{
                    fileExt = 'cs'
                    lang = 'csharp'
                    if(!hljs.getLanguage('csharp')){
                        languageModule = await import('highlight.js/lib/languages/csharp')
                    }
                    break
                }
                case 'css':{
                    fileExt = 'css'
                    lang = 'css'
                    if(!hljs.getLanguage('css')){
                        languageModule = await import('highlight.js/lib/languages/css')
                    }
                    break
                }
                case 'dart':{
                    fileExt = 'dart'
                    lang = 'dart'
                    if(!hljs.getLanguage('dart')){
                        languageModule = await import('highlight.js/lib/languages/dart')
                    }
                    break
                }
                case 'html':
                case 'svg':
                case 'xml':{
                    fileExt = lang
                    lang = 'xml'
                    if(!hljs.getLanguage('xml')){
                        languageModule = await import('highlight.js/lib/languages/xml')
                    }
                    break
                }
                case 'java':{
                    fileExt = 'java'
                    lang = 'java'
                    if(!hljs.getLanguage('java')){
                        languageModule = await import('highlight.js/lib/languages/java')
                    }
                    break
                }
                case 'js':
                case 'jsx':
                case 'javascript':{
                    fileExt = 'js'
                    lang = 'javascript'
                    if(!hljs.getLanguage('javascript')){
                        languageModule = await import('highlight.js/lib/languages/javascript')
                    }
                    break
                }
                case 'json':{
                    fileExt = 'json'
                    lang = 'json'
                    if(!hljs.getLanguage('json')){
                        languageModule = await import('highlight.js/lib/languages/json')
                    }
                    break
                }
                case 'lua':{
                    fileExt = 'lua'
                    lang = 'lua'
                    if(!hljs.getLanguage('lua')){
                        languageModule = await import('highlight.js/lib/languages/lua')
                    }
                    break
                }
                case 'markdown':
                case 'md':{
                    fileExt = 'md'
                    lang = 'markdown'
                    if(!hljs.getLanguage('markdown')){
                        languageModule = await import('highlight.js/lib/languages/markdown')
                    }
                    break
                }
                case 'py':
                case 'python':{
                    fileExt = 'py'
                    lang = 'python'
                    if(!hljs.getLanguage('python')){
                        languageModule = await import('highlight.js/lib/languages/python')
                    }
                    break
                }
                case 'rust':{
                    fileExt = 'rs'
                    lang = 'rust'
                    if(!hljs.getLanguage('rust')){
                        languageModule = await import('highlight.js/lib/languages/rust')
                    }
                    break
                }
                case 'shell':{
                    fileExt = 'sh'
                    lang = 'shell'
                    if(!hljs.getLanguage('shell')){
                        languageModule = await import('highlight.js/lib/languages/shell')
                    }
                    break
                }
                case 'ts':
                case 'tsx':
                case 'typescript':{
                    fileExt = 'ts'
                    lang = 'typescript'
                    if(!hljs.getLanguage('typescript')){
                        languageModule = await import('highlight.js/lib/languages/typescript')
                    }
                    break
                }
                case 'txt':
                case 'vtt':{
                    fileExt = lang
                    lang = 'plaintext'
                    if(!hljs.getLanguage('plaintext')){
                        languageModule = await import('highlight.js/lib/languages/plaintext')
                    }
                    break
                }
                case 'yaml':{
                    fileExt = 'yml'
                    lang = 'yaml'
                    if(!hljs.getLanguage('yaml')){
                        languageModule = await import('highlight.js/lib/languages/yaml')
                    }
                    break
                }
                case 'risuerror':{
                    lang = 'error'
                    fileExt = 'error'
                    break
                }
                default:{
                    lang = 'none'
                    fileExt = 'none'
                }
            }
            if(languageModule){
                hljs.registerLanguage(lang, languageModule.default)
            }
            // A replacer function keeps `$$`, `$&` and `$'` in the code literal.
            if(lang === 'none'){
                rendered = rendered.replace(placeholder, () => `<pre><code>${md.utils.escapeHtml(code)}</code></pre>`)
            }
            else if(lang === 'error'){
                rendered = rendered.replace(placeholder, () => `<div class="risu-error"><h1>${language.error}</h1>${md.utils.escapeHtml(code)}</div>`)
            }
            else{
                const highlighted = hljs.highlight(code, {
                    language: lang,
                    ignoreIllegals: true
                }).value
                rendered = rendered.replace(placeholder, () => `<pre class="hljs" x-hl-lang="${fileExt}"><code>${highlighted}</code></pre>`)
            }
        } catch (error) {
            
        }
    }

    return rendered

}

export async function prepareNativeLiveDisplay(projection: BoundedLiveChatParserProjection, signal?: AbortSignal) {
    return prepareLiveDisplay(projection, prepareNativeDisplaySource, signal)
}

/**
 * The CBS of a row's text, or of the markup around it, over a conversation the page does not hold. Where the app core
 * has no answer, the page runs it over the messages it has, and shows the source when those are not enough.
 */
export async function prepareNativeDisplaySource(
    projection: BoundedLiveChatParserProjection, source: string, markup: boolean, signal?: AbortSignal,
): Promise<PreparedDisplaySource> {
    const { chatID, projectedChatID, context } = projection
    return prepareDisplaySource(projection, source, markup, signal, cbsConditions => risuChatParser(source, {
        ...capturedParserArguments(context.parserContext), chatID, projectedChatID, cbsConditions, ...(!markup && { rmVar: true, visualize: true }),
    }))
}

export async function ParseMarkdown(
    data:string,
    charArg:(character|simpleCharacterArgument | string) = null,
    mode:'normal'|'back'|'pretranslate'|'notrim' = 'normal',
    chatID=-1,
    cbsConditions:CbsConditions = {},
    renderContext:ParseMarkdownRenderContext = {},
) {
    return renderDisplayMarkdown(pageEngine, data, charArg, mode, chatID, cbsConditions, renderContext)
}

const pageEngine: DisplayEngine = { renderMarkdown: renderHighlightableMarkdown, trimNativeMarkdown, trimMarkdown }

/**
 * Renders a character's onboarding HTML: assets, CBS and inlays are resolved, then it goes
 * through the same sanitization and <style> scoping as chat messages. Scoped styles are
 * prefixed with `.chattext`, so the caller renders the result inside a `.chattext` element
 * and mounts `deferredInlays` on it. CBS reads chat variables through `getChatVar` when it is
 * given, such as answers that are not in the chat yet.
 */
export async function parseOnboardingHTML(
    data:string,
    char:character,
    deferredInlays:DeferredInlayMarkerRegistry,
    getChatVar?:(key:string) => string,
){
    return renderOnboardingHTML(data, char, deferredInlays, (text) => risuChatParser(text, { chara: char, getChatVar }), trimMarkdown, getChatVar)
}

export function trimMarkdown(
    data:string,
    options: boolean | TrimMarkdownRenderContext = {},
){
    return trimMarkup(data, options, decodeStyleContent)
}

export async function trimNativeMarkdown(data: string, context: TrimMarkdownRenderContext, reads?: DisplayReadRecord,
    signal?: AbortSignal, styles?: NativeDisplayStyles) {
    return trimNativeMarkup(data, context, decodeStyleContent, reads, signal, styles)
}

export async function postTranslationParse(data:string, settings?: MarkdownRenderSettings){
    let lines = data.split('\n')

    for(let i=0;i<lines.length;i++){
        const trimed = lines[i].trim()
        if(trimed.startsWith('<')){
            lines[i] = trimed
        }
    }

    data = await renderHighlightableMarkdown(lines.join('\n'), settings)
    return data
}

/** `renderMarkdown` without a sanitizer: HTML that is not safe to show. */
export function renderMarkdownText(data:string, inline = false) {
    return renderMarkdown(md, data, DBState.db, inline)
}

export function parseMarkdownSafe(data:string, arg:{
    forbidTags?: string[],
} = {}) {
    return sanitizeSafeMarkdown(renderMarkdown(md, data), arg)
}

function decodeStyleRule<T extends CssAtRuleAST | CssDeclarationAST>(rule:T):T{
    if(rule.type === 'rule'){
        if(rule.selectors){
            for(let i=0;i<rule.selectors.length;i++){
                let slt:string = rule.selectors[i]
                if(slt){

                    const parser = cssSelectorParser((root) => {
                        root.walkClasses((classes) => {
                            if(classes.type === 'class' && !classes.value.startsWith('x-risu-')){
                                classes.value = 'x-risu-' + classes.value
                            }
                        })
                    })

                    slt = parser.processSync(slt)

                    rule.selectors[i] = ".chattext " + slt
                }
            }
        }
    }
    if(rule.type === 'media' || rule.type === 'supports' || rule.type === 'document' || rule.type === 'host' || rule.type === 'container' ){
        for(let i=0;i<rule.rules.length;i++){
            rule.rules[i] = decodeStyleRule(rule.rules[i])
        }
    }
    if(rule.type === 'import'){
       if(rule.import.startsWith('data:')){
            rule.import = 'data:,'
       }
    }
    return rule
}

// Scoping depends only on the CSS after CBS and on whether images are hidden, and parsing grows faster than the CSS.
// A style that every row or streaming update repeats is parsed once.
function createScopedStyleCache() {
    return new ByteBudgetLru<string, string>(
        getRuntimePerformanceBudgets().scopedStyleCacheBytes,
        (text, scoped) => (text.length + scoped.length) * 2 + 32,
    )
}
let scopedStyleCache = createScopedStyleCache()
subscribeRuntimePerformanceProfile(() => {
    scopedStyleCache = createScopedStyleCache()
})

function capturedParserArguments(parser: ProcessScriptCaptureContext['parserContext']) {
    return {
        historyOffset: parser.historyOffset,
        historyAccess: parser.historyAccess,
        db: parser.database,
        chara: parser.chara ?? parser.character,
        userName: parser.userName,
        personaPrompt: parser.personaPrompt,
        modules: parser.modules,
        moduleLorebooks: parser.moduleLorebooks,
        selectedCharID: parser.selectedCharID,
        chatVariables: parser.chatVariables,
        globalChatVariables: parser.globalChatVariables,
        currentTime: parser.currentTime,
        triggerId: parser.triggerId,
    }
}

/**
 * Decodes one <risu-style> body into scoped CSS. Returns the CSS on its own so
 * the caller can put it into a real <style> element instead of a markup string.
 * On a CSS parse error the style is dropped and `fallback` holds the text that
 * takes its place.
 */
function decodeStyleContent(
    hexText:string,
    renderContext: TrimMarkdownRenderContext,
    decoded?: string,
):{css:string} | {fallback:string}{
    try {
        let text = decoded ?? Buffer.from(hexText, 'hex').toString('utf-8')
        const parser = renderContext.parserContext
        text = risuChatParser(text, parser ? {
            ...capturedParserArguments(parser),
            chatID: renderContext.chatID,
            projectedChatID: renderContext.projectedChatID,
            cbsConditions: renderContext.cbsConditions,
        } : { getChatVar: renderContext.getChatVar })
        const cacheKey = (renderContext.hideAllImages ? 'hidden:' : 'shown:') + text
        const cached = scopedStyleCache.get(cacheKey)
        if (cached !== undefined) {
            return { css: cached }
        }
        const ast = css.parse(text)
        const rules = ast?.stylesheet?.rules
        if(rules){
            for(let i=0;i<rules.length;i++){
                rules[i] = decodeStyleRule(rules[i])
                if(renderContext.hideAllImages){
                    hideStyleRuleImages(rules[i])
                }
            }
            ast.stylesheet.rules = rules
        }
        const scoped = css.stringify(ast, {
            indent: '',
            compress: true,
        })
        scopedStyleCache.set(cacheKey, scoped)
        return { css: scoped }
    } catch (error) {
        // A row whose messages the app core reads shows without a style that needs more of them than the page has.
        if (error instanceof CbsHistoryAccessError && !renderContext.parserContext?.displayHistory) throw error
        if(renderContext.returnCSSError ?? DBState.db.returnCSSError){
            return { fallback: `CSS ERROR: ${error}` }
        }
        return { fallback: "" }
    }
}

let matcherInitialized = false
let activeMatcherContext: matcherArg | null = null

const matcherMap = new Map<string, RegisterCallback>()
const directMatcherMap = new Map<string, RegisterCallback>()

function readMatcherChatVar(context: matcherArg | null, key: string): string {
    noteChatVariableRead(key)
    if (context?.chatVariables) return context.chatVariables[key] ?? 'null'
    if (context?.getChatVar) return context.getChatVar(key)
    return getChatVar(key, context?.db)
}

function readMatcherGlobalChatVar(context: matcherArg | null, key: string): string {
    noteUntrackedVariableRead()
    return context?.globalChatVariables
        ? context.globalChatVariables[key] ?? 'null'
        : getGlobalChatVar(key)
}

function calcMatcherString(context: matcherArg | null, text: string): number {
    return calculateCbsExpression(text, {
        getChatVar: (key) => readMatcherChatVar(context, key),
        getGlobalChatVar: (key) => readMatcherGlobalChatVar(context, key),
    })
}

function initMatcher(){
    if(matcherInitialized) return
    registerCBS({
        registerFunction: function (arg: {
            name: string;
            callback: RegisterCallback | 'doc_only';
            alias: string[];
            description: string;
            deprecated?: { message: string; since?: string; replacement?: string; };
            internalOnly?: boolean;
        }): void | Promise<void> {
            const callback = arg.callback
            if(callback === 'doc_only') {
                return
            }
            const names = [arg.name, ...arg.alias]
            for (const name of names) {
                matcherMap.set(name, callback)
                if (/^[a-z0-9]+$/.test(name)) directMatcherMap.set(name, callback)
            }
        },
        getDatabase: () => activeMatcherContext?.db ?? getDatabase(),
        getUserName: () => activeMatcherContext?.userName ?? getUserName(),
        getPersonaPrompt: () => activeMatcherContext?.personaPrompt ?? getPersonaPrompt(),
        risuChatParser: risuChatParser,
        makeArray: makeArray,
        parseArray: parseArray,
        parseDict: parseDict,
        getChatVar: (key) => readMatcherChatVar(activeMatcherContext, key),
        setChatVar: (key, value) => {
            if (activeMatcherContext?.chatVariables) return
            if (activeMatcherContext?.setChatVar) {
                activeMatcherContext.setChatVar(key, value)
                return
            }
            setChatVar(key, value)
        },
        getGlobalChatVar: (key) => readMatcherGlobalChatVar(activeMatcherContext, key),
        calcString: (text) => calcMatcherString(activeMatcherContext, text),
        dateTimeFormat: (format, timestamp) => dateTimeFormat(
            format,
            timestamp || activeMatcherContext?.currentTime,
        ),
        getModules: () => activeMatcherContext?.modules ?? getModules(activeMatcherContext?.db ?? getDatabase()),
        getModuleLorebooks: () => activeMatcherContext?.moduleLorebooks ?? getModuleLorebooks(activeMatcherContext?.db ?? getDatabase()),
        pickHashRand: pickHashRand,
        getSelectedCharID: () => {
            return activeMatcherContext?.selectedCharID ?? get(selectedCharID)
        },
        getModelInfo: (model) => getModelInfo(model, activeMatcherContext?.db ?? getDatabase()),
        callInternalFunction: function (args: string[]): string {
            return ''
        },
        isTauri: isTauri,
        isMobile: false,
        appVer: appVer,
    })
    matcherInitialized = true
}

/** A text that evaluates nothing parses the same in every context, so its result can be shared. */
function noteEvaluation(context: Pick<matcherArg, 'sharedHistory'>): void {
    if (context.sharedHistory) context.sharedHistory.evaluated = true
}

function matcher (p1:string,matcherArg:matcherArg,vars:{[key:string]:string}|null = null ):{
    text:string,
    var:{[key:string]:string}
}|string|null {

    initMatcher()

    try {
        if(p1.startsWith('? ')){
            noteEvaluation(matcherArg)
            const substring = p1.substring(2)
            return calcMatcherString(matcherArg, substring).toString()
        }
        const colonIndex = p1.indexOf(':')
        const name = colonIndex === -1 ? p1 : p1.substring(0, colonIndex)
        const callback = directMatcherMap.get(name) ?? matcherMap.get(name.toLocaleLowerCase().replace(/[\s_-]/g, ''))
        if(callback){
            const separator = p1[colonIndex + 1] === ':' ? '::' : ':'
            const args = colonIndex === -1 ? [] : p1.substring(colonIndex + separator.length).split(separator)
            const previousContext = activeMatcherContext
            activeMatcherContext = matcherArg
            noteEvaluation(matcherArg)
            try {
                return callback(p1, matcherArg, args,vars)
            }
            finally {
                activeMatcherContext = previousContext
            }
        }
    } catch (error) {
        if (error instanceof CbsHistoryAccessError) throw error
    }

    return null
}

const dateTimeFormat = (main:string, time = 0) => {
    const date = time === 0 ? (new Date()) : (new Date(time))
    if(!main){
        return ''
    }
    if(main.startsWith(':')){
        main = main.substring(1)
    }
    if(main.length > 300){
        return ''
    }
    return main
        .replace(/YYYY/g, date.getFullYear().toString())
        .replace(/YY/g, date.getFullYear().toString().substring(2))
        .replace(/MMMM/g, Intl.DateTimeFormat('en', { month: 'long' }).format(date))
        .replace(/MMM/g, Intl.DateTimeFormat('en', { month: 'short' }).format(date))
        .replace(/MM/g, (date.getMonth() + 1).toString().padStart(2, '0'))
        .replace(/DDDD/g, Math.floor((date.getTime() - new Date(date.getFullYear(), 0, 0).getTime()) / (1000 * 60 * 60 * 24)).toString())
        .replace(/DD/g, date.getDate().toString().padStart(2, '0'))
        .replace(/dddd/g, Intl.DateTimeFormat('en', { weekday: 'long' }).format(date))
        .replace(/ddd/g, Intl.DateTimeFormat('en', { weekday: 'short' }).format(date))
        .replace(/HH/g, date.getHours().toString().padStart(2, '0'))
        .replace(/hh/g, (date.getHours() % 12 || 12).toString().padStart(2, '0'))
        .replace(/mm/g, date.getMinutes().toString().padStart(2, '0'))
        .replace(/ss/g, date.getSeconds().toString().padStart(2, '0'))
        .replace(/X/g, Math.floor(date.getTime() / 1000).toString())
        .replace(/x/g, date.getTime().toString())
        .replace(/A/g, date.getHours() >= 12 ? 'PM' : 'AM')

}

const legacyBlockMatcher = (p1:string,matcherArg:matcherArg) => {
    const bn = p1.indexOf('\n')

    if(bn === -1){
        return null
    }

    const logic = p1.substring(0, bn)
    const content = p1.substring(bn + 1)
    const statement = logic.split(" ", 2)

    switch(statement[0]){
        case 'if':{
            if(["","0","-1"].includes(statement[1])){
                return ''
            }
        
            return content.trim()
        }
    }

    return null
}

type blockMatch = 'ignore'|'parse'|'nothing'|'ifpure'|'pure'|'each'|'function'|'pure-display'|'normalize'|'escape'|'newif'|'newif-falsy'

function parseDict(p1 :string): {[key:string]: unknown}{
    try {
        return JSON.parse(p1)
    } catch (error) {
        return {}
    }
}

function blockStartMatcher(p1:string,matcherArg:matcherArg):{type:blockMatch,type2?:string,funcArg?:string[],mode?:string}{
    if(p1.startsWith('#if') || p1.startsWith('#if_pure ')){
        const statement = p1.split(' ', 2)
        const state = statement[1]
        if(state === 'true' || state === '1'){
            return {
                type:   p1.startsWith('#if_pure') ? 'ifpure' :
                        'parse'
            }
        }
        return {type:'ignore'}
    }

    if(p1.startsWith('#when')){
        if(p1.startsWith('#when ')){
            const statement = p1.split(' ', 2)
            const state = statement[1]
            return {type: (state === 'true' || state === '1') ? 'newif' : 'newif-falsy'}
        }
        else if(p1.startsWith('#when::')){
            const statement = p1.split('::').slice(1)
            if(statement.length === 1){
                const state = statement[0]
                return {type: (state === 'true' || state === '1') ? 'newif' : 'newif-falsy'}
            }
            let mode: 'normal' | 'keep' | 'legacy' = 'normal'

            const isTruthy = (s:string) => {
                return s === 'true' || s === '1'
            }
            while(statement.length > 1){
                const condition = statement.pop()
                const operator = statement.pop()
                switch(operator){
                    case 'not':{
                        if(isTruthy(condition)){
                            statement.push('0')
                        }
                        else{
                            statement.push('1')
                        }
                        break
                    }
                    case 'keep':{
                        mode = 'keep'
                        statement.push(condition)
                        break
                    }
                    case 'legacy':{
                        mode = 'legacy'
                        statement.push(condition)
                        break
                    }
                    case 'and':{
                        const condition2 = statement.pop()
                        if(isTruthy(condition) && isTruthy(condition2)){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                    case 'or':{
                        const condition2 = statement.pop()
                        if(isTruthy(condition) || isTruthy(condition2)){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                    case 'is':{
                        const condition2 = statement.pop()
                        if(condition === condition2){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                    case 'isnot':{
                        const condition2 = statement.pop()
                        if(condition !== condition2){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                    case 'var':{
                        const variable = readMatcherChatVar(matcherArg, condition)
                        if(isTruthy(variable)){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                    case 'toggle':{
                        const variable = readMatcherGlobalChatVar(matcherArg, 'toggle_' + condition)
                        if(isTruthy(variable)){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                    case 'vis':{ //vis = variable is
                        const variable = readMatcherChatVar(matcherArg, statement.pop())
                        if(variable === condition){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                    case 'visnot':{ //visnot = variable is not
                        const variable = readMatcherChatVar(matcherArg, statement.pop())
                        if(variable !== condition){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                    case 'tis':{ //tis = toggle is
                        const variable = readMatcherGlobalChatVar(matcherArg, 'toggle_' + statement.pop())
                        if(variable === condition){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                    case 'tisnot':{ //tisnot = toggle is not
                        const variable = readMatcherGlobalChatVar(matcherArg, 'toggle_' + statement.pop())
                        if(variable !== condition){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                    case '>':{
                        const condition2 = statement.pop()
                        if(parseFloat(condition2) > parseFloat(condition)){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                    case '<':{
                        const condition2 = statement.pop()
                        if(parseFloat(condition2) < parseFloat(condition)){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                    case '>=':{
                        const condition2 = statement.pop()
                        if(parseFloat(condition2) >= parseFloat(condition)){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                    case '<=':{
                        const condition2 = statement.pop()
                        if(parseFloat(condition2) <= parseFloat(condition)){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                    default:{
                        if(isTruthy(condition)){
                            statement.push('1')
                        }
                        else{
                            statement.push('0')
                        }
                        break
                    }
                }
            }

            const finalCondition = statement[0]
            if(isTruthy(finalCondition)){
                switch(mode){
                    case 'keep':{
                        return {type: 'newif', type2: 'keep'}
                    }
                    case 'legacy':{
                        return {type: 'parse'}
                    }
                    default:{
                        return {type: 'newif'}
                    }
                }
            }
            else{
                switch(mode){
                    case 'keep':{
                        return {type: 'newif-falsy', type2: 'keep'}
                    }
                    case 'legacy':{
                        return {type: 'ignore'}
                    }
                    default:{
                        return {type: 'newif-falsy'}
                    }
                }
            }
        }
        else{
            return {type: 'newif-falsy'}
        }
    }
    if(p1 === '#pure'){
        return {type:'pure'}
    }
    if(p1 === '#pure_display' || p1 === '#puredisplay'){
        return {type:'pure-display'}
    }
    if(p1 === '#code'){
        return {type:'normalize'}
    }
    if(p1.startsWith('#escape')){
        const t2 = p1.substring(7).trim()
        const mode = t2 === '::keep' ? 'keep' : undefined
        return {type:'escape', mode}
    }
    if(p1.startsWith('#each')){
        let t2 = p1.substring(5).trim()
        let mode: string | undefined
        if(t2.startsWith('::keep ')){
            mode = 'keep'
            t2 = t2.substring(7).trim()
        }
        if(t2.startsWith('as ')){
            t2 = t2.substring(3).trim()
        }
        return {type:'each', type2:t2, mode}
    }
    if(p1.startsWith('#func')){
        const statement = p1.split(' ')
        if(statement.length > 1){
            return {type:'function',funcArg:statement.slice(1)}
        }

    }

    return {type:'nothing'}
}

function trimLines(p1:string){
    return p1.split('\n').map((v) => {
        return v.trimStart()
    }).join('\n').trim()
}

function blockEndMatcher(p1:string,type:{type:blockMatch,type2?:string,mode?:string},matcherArg:matcherArg):string{
    const p1Trimmed = p1.trim() 
    switch(type.type){
        case 'pure':
        case 'pure-display':
        case 'function':{
            return p1Trimmed
        }
        case 'parse':{
            return trimLines(p1Trimmed)
        }
        case 'each':{
            if(type.mode === 'keep'){
                return p1
            }
            return trimLines(p1Trimmed)
        }
        case 'ifpure':{
            return p1
        }
        case 'newif':
        case 'newif-falsy':{
            const lines =  p1.split("\n")

            if(lines.length === 1){
                const elseIndex = p1.indexOf('{{:else}}')
                if(elseIndex !== -1){
                    if(type.type === 'newif'){
                        return p1.substring(0, elseIndex)
                    }
                    if(type.type === 'newif-falsy'){
                        return p1.substring(elseIndex + 9)
                    }
                }
                else{
                    if(type.type === 'newif'){
                        return p1
                    }
                    if(type.type === 'newif-falsy'){
                        return ''
                    }
                }
            }
            
            const elseLine = lines.findIndex((v) => {
                return v.trim() === '{{:else}}'
            })

            if(elseLine !== -1 && type.type === 'newif'){
                lines.splice(elseLine) //else line and everything after it is removed
            }
            if(elseLine !== -1 && type.type === 'newif-falsy'){
                lines.splice(0, elseLine + 1) //everything before else line is removed
            }
            if(elseLine === -1 && type.type === 'newif-falsy'){
                return ''
            }

            if(type.type2 !== 'keep'){
                while(lines.length > 0 && lines[0].trim() === ''){
                    lines.shift()
                }
                while(lines.length > 0 && lines[lines.length - 1].trim() === ''){
                    lines.pop()
                }
            }
            return lines.join('\n')
        }

        case 'normalize':{
            return p1Trimmed.trim().replaceAll('\n','').replaceAll('\t','')
            .replaceAll(/\\u([0-9A-Fa-f]{4})/g, (match, p1) => {
                return String.fromCharCode(parseInt(p1, 16))
            })
            .replaceAll(/\\(.)/g, (match, p1) => {
                switch(p1){
                    case 'n':
                        return '\n'
                    case 'r':
                        return '\r'
                    case 't':
                        return '\t'
                    case 'b':
                        return '\b'
                    case 'f':
                        return '\f'
                    case 'v':
                        return '\v'
                    case 'a':
                        return '\a'
                    case 'x':
                        return '\x00'
                    default:
                        return p1
                }
            })
        }
        case 'escape':{
            return risuEscape(type.mode === 'keep' ? p1 : p1Trimmed)
        }
        default:{
            return ''
        }
    }
}

const blockBoundary = /\{[{#]|#\}|\}\}/g

export function risuChatParser(da:string, arg:{
    chatID?:number
    projectedChatID?:number
    historyOffset?:number
    historyAccess?: CbsHistoryAccess
    sharedHistory?: SharedHistory
    db?:Database
    chara?:string|character
    rmVar?:boolean,
    var?:{[key:string]:string}
    tokenizeAccurate?:boolean
    consistantChar?:boolean
    visualize?:boolean,
    role?:string
    runVar?:boolean
    functions?:Map<string,{data:string,arg:string[]}>
    callStack?:number
    cbsConditions?:CbsConditions
    triggerId?: string
    userName?: string
    personaPrompt?: string
    modules?: RisuModule[]
    moduleLorebooks?: loreBook[]
    selectedCharID?: number
    chatVariables?: Record<string, string>
    globalChatVariables?: Record<string, string>
    currentTime?: number
    selectedCharacterId?: string
    getChatVar?: (key: string) => string
    setChatVar?: (key: string, value: string) => void
} = {}):string{
    const chatID = arg.chatID ?? -1
    const db = arg.db ?? DBState.db
    const aChara = arg.chara
    let chara:character|string = null

    if(aChara){
        chara = aChara
    }
    if(arg.tokenizeAccurate){
        const db = arg.db ?? DBState.db
        const selchar = chara ?? db.characters[arg.selectedCharID ?? get(selectedCharID)]
        if(!selchar){
            chara = 'bot'
        }
    }

    arg.callStack = (arg.callStack ?? 0) + 1
    if(arg.callStack > 20){
        return 'ERROR: Call stack limit reached'
    }
    if (typeof da === 'string' && !hasCbsSyntax(da)) return da

    let pointer = 0;
    let nested:string[] = [""]
    let stackType = new Uint8Array(512)
    let pureModeNest:Map<number,boolean> = new Map()
    let pureModeNestType:Map<number,string> = new Map()
    let blockNestType:Map<number,{
        type:blockMatch,
        type2?:string
        funcArg?:string[]
        mode?:string
    }> = new Map()
    let commentMode = false
    let commentLatest:string[] = [""]
    let commentV = new Uint8Array(512)
    let thinkingMode = false
    let tempVar:{[key:string]:string} = {}
    let functions:Map<string,{
        data:string,
        arg:string[]
    }> = arg.functions ?? (new Map())

    const matcherObj = {
        chatID: chatID,
        projectedChatID: arg.projectedChatID,
        historyOffset: arg.historyOffset,
        historyAccess: arg.historyAccess,
        sharedHistory: arg.sharedHistory,
        chara: chara,
        rmVar: arg.rmVar ?? false,
        db: db,
        var: arg.var ?? null,
        tokenizeAccurate: arg.tokenizeAccurate ?? false,
        displaying: arg.visualize ?? false,
        role: arg.role,
        runVar: arg.runVar ?? false,
        consistantChar: arg.consistantChar ?? false,
        cbsConditions: arg.cbsConditions ?? {},
        triggerId: arg.triggerId,
        userName: arg.userName,
        personaPrompt: arg.personaPrompt,
        modules: arg.modules,
        moduleLorebooks: arg.moduleLorebooks,
        selectedCharID: arg.selectedCharID,
        chatVariables: arg.chatVariables,
        globalChatVariables: arg.globalChatVariables,
        currentTime: arg.currentTime,
        callStack: arg.callStack,
        getNested: () => {
            return nested
        },
        setNestedRoot: (val:string) => {
            nested[0] = val
        },
        selectedCharacterId: arg.selectedCharacterId,
        getChatVar: arg.getChatVar,
        setChatVar: arg.setChatVar,
    }

    da = da.replace(/\<(user|char|bot)\>/gi, '{{$1}}')

    const isPureMode = () => {
        return pureModeNest.size > 0
    }

    while(pointer < da.length){
        switch(da[pointer]){
            case '{':{
                if(da[pointer + 1] !== '{' && da[pointer + 1] !== '#'){
                    nested[0] += da[pointer]
                    break
                }
                pointer++
                nested.unshift('')
                stackType[nested.length] = 1
                break
            }
            case '#':{
                //legacy if statement, deprecated
                if(da[pointer + 1] !== '}' || nested.length === 1 || stackType[nested.length] !== 1){
                    nested[0] += da[pointer]
                    break
                }
                pointer++
                const dat = nested.shift()
                const mc = legacyBlockMatcher(dat, matcherObj)
                nested[0] += mc ?? `{#${dat}#}`
                break
            }
            case '}':{
                if(da[pointer + 1] !== '}' || nested.length === 1 || stackType[nested.length] !== 1){
                    nested[0] += da[pointer]
                    break
                }
                pointer++
                const dat = nested.shift()
                if(dat.startsWith('#') || dat.startsWith(':')){
                    if(isPureMode()){
                        nested[0] += `{{${dat}}}`
                        if (dat !== ':else') {
                            nested.unshift('')
                            stackType[nested.length] = 6
                        }
                        break
                    }
                    noteEvaluation(arg)
                    const matchResult = blockStartMatcher(dat, matcherObj)
                    if(matchResult.type === 'nothing'){
                        nested[0] += `{{${dat}}}`
                        break
                    }
                    else{
                        nested.unshift('')
                        stackType[nested.length] = 5
                        blockNestType.set(nested.length, matchResult)
                        if( matchResult.type === 'ignore' || matchResult.type === 'pure' ||
                            matchResult.type === 'each' || matchResult.type === 'function' ||
                            matchResult.type === 'pure-display' || matchResult.type === 'escape'
                        ){
                            pureModeNest.set(nested.length, true)
                            pureModeNestType.set(nested.length, "block")
                        }
                        break
                    }
                }
                if(dat.startsWith('/') && !dat.startsWith('//')){
                    if(stackType[nested.length] === 5){
                        const blockType = blockNestType.get(nested.length)
                        if( blockType.type === 'ignore' || blockType.type === 'pure' ||
                            blockType.type === 'each' || blockType.type === 'function' ||
                            blockType.type === 'pure-display' || blockType.type === 'escape'
                        ){
                            pureModeNest.delete(nested.length)
                            pureModeNestType.delete(nested.length)
                        }
                        blockNestType.delete(nested.length)
                        const dat2 = nested.shift()
                        const matchResult = blockEndMatcher(dat2, blockType, matcherObj)
                        if(blockType.type === 'each'){
                            const asIndex = blockType.type2.lastIndexOf(' as ')
                            let sub = blockType.type2.substring(asIndex + 4).trim()
                            let array = parseArray(blockType.type2.substring(0, asIndex))
                            if(asIndex === -1){
                                //compability mode
                                const subind = blockType.type2.lastIndexOf(' ')
                                if(subind === -1){
                                    break
                                }
                                sub = blockType.type2.substring(subind + 1)
                                array = parseArray(blockType.type2.substring(0, subind))
                            }
                            let added = ''
                            for(let i = 0; i < array.length; i++) {
                                added += matchResult.replaceAll(`{{slot::${sub}}}`, typeof(array[i]) === 'string' ? array[i] as string : JSON.stringify(array[i]))
                            }
                            // Drop the text already parsed: keeping it makes every loop copy the whole source again.
                            da = (blockType.mode === 'keep' ? added : added.trim()) + da.substring(pointer + 1)
                            pointer = -1
                            break
                        }
                        if(blockType.type === 'function'){
                            console.log(matchResult)
                            functions.set(blockType.funcArg[0], {
                                data: matchResult,
                                arg: blockType.funcArg.slice(1)
                            })
                            break
                        }
                        if(blockType.type === 'pure-display'){
                            nested[0] += matchResult.replaceAll('{{', '\\{\\{').replaceAll('}}', '\\}\\}')
                            break
                        }
                        if(matchResult === ''){
                            break
                        }
                        nested[0] += matchResult
                        break
                    }
                    if(stackType[nested.length] === 6){
                        const sft = nested.shift()
                        nested[0] += sft + `{{${dat}}}`
                        break
                    }
                }
                if(dat.startsWith('call::')){
                    noteEvaluation(arg)
                    if(arg.callStack && arg.callStack > 20){
                        nested[0] += `ERROR: Call stack limit reached`
                        break
                    }
                    const argData = dat.split('::').slice(1)
                    const funcName = argData[0]
                    const func = functions.get(funcName)
                    console.log(func)
                    if(func){
                        let data = func.data
                        for(let i = 0;i < argData.length;i++){
                            data = data.replaceAll(`{{arg::${i}}}`, argData[i])
                        }
                        arg.functions = functions
                        nested[0] += risuChatParser(data, arg)
                        break
                    }
                }
                const mc = isPureMode() ? null :matcher(dat, matcherObj, tempVar)
                if(!mc && mc !== ''){
                    nested[0] += `{{${dat}}}`
                }
                else if(typeof(mc) === 'string'){
                    nested[0] += mc
                }
                else{
                    nested[0] += mc.text
                    tempVar = mc.var
                    if(tempVar['__force_return__']){
                        return tempVar['__return__'] ?? 'null'
                    }
                }
                break
            }
            default:{
                // Copy plain text up to the next {{, {#, #} or }} in one step; the cases above
                // would only append any other brace or hash.
                blockBoundary.lastIndex = pointer
                const end = blockBoundary.exec(da)?.index ?? da.length
                nested[0] += da.substring(pointer, end)
                pointer = end - 1
                break
            }
        }
        pointer++
    }
    if(commentMode){
        nested = commentLatest
        stackType = commentV
        if(thinkingMode){
            nested[0] += `<div>Thinking...</div>`
        }
        commentMode = false
    }
    if(nested.length === 1){
        return nested[0]
    }
    let result = ''
    while(nested.length > 1){
        let dat = (stackType[nested.length] === 1) ? '{{' : "<"
        dat += nested.shift()
        result = dat + result
    }
    return nested[0] + result
}

export function applyMarkdownToNode(node: Node) {
    if (node.nodeType === Node.TEXT_NODE) {
        const text = node.textContent;
        if (text) {
            let markdown = renderMarkdown(md, text, DBState.db, true);
            if (markdown !== text) {
                const span = node.ownerDocument.createElement('span');
                span.innerHTML = markdown;
                
                // inherit inline style from the parent node
                const parentStyle = (node.parentNode as HTMLElement)?.style;
                if(parentStyle){
                    for(let i=0;i<parentStyle.length;i++){
                        span.style.setProperty(parentStyle[i], parentStyle.getPropertyValue(parentStyle[i]))
                    }   
                }
                (node as Element)?.replaceWith(span);
                return
            }
        }
    } else {
        for (const child of node.childNodes) {
            applyMarkdownToNode(child);
        }
    }
}
