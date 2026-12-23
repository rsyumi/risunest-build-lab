import { get } from "svelte/store"
import { untilAborted } from '../abortSignals'
import { CbsHistoryAccessError } from '../cbsHistoryAccess'
import { applyMarkdownToNode, parseChatML, risuChatParser } from "../text/webParser"
import { splitChatML } from "../parser/chatMLSplit";
import { getCurrentCharacter, getDatabase, type character, type customscript, type Database } from "../storage/database.svelte"
import {
    defaultTranslatorPrompt,
    getCurrentTranslatorPresetFromState,
    type TranslatorPreset,
} from "./presets";
import { fetchNative, globalFetch } from "../globalApi.svelte"
import { isTauri } from "src/ts/platform"
import { alertError } from "../alert"
import { requestChatData } from "../process/request/request"
import { doingChat, type OpenAIChat } from "../process/index.svelte"
import type { CbsConditions, simpleCharacterArgument } from "../parser/parser.svelte"
import { displayContextFor, displayPluginModel } from "../parser/displayContext"
import { routesDisplayNatively } from "../parser/nativeDisplayRouting"
import { selectedCharID } from "../stores.svelte"
import { displayScriptRunner, evaluateText, evaluateTexts, renderMarkdownTexts, runEditDisplay, selectedTextTarget } from "../text/textService"
import { getModuleRegexScripts } from "../process/modules"
import { getNodetextToSentence, sleep } from "../util"
import type { ProcessScriptCaptureContext } from "../process/scripts"
import type { BoundedLiveChatParserProjection } from "../selectedConversationLiveParserProjection"
import { displayRecoveryTarget, withDisplayWork } from "../displayRecovery.svelte"
import localforage from "localforage"
import sendSound from '../../etc/send.mp3'
import { ByteBudgetLru } from "../util/byteBudgetLru"
import { getRuntimePerformanceBudgets, subscribeRuntimePerformanceProfile } from "../runtimePerformanceProfile"
import { nativeRunTranslator, nativeTranslationRoute } from "./nativeTranslation"

// Translations made this session. A key carries the settings the request
// depends on, so a changed language, translator or DeepLX server translates again.
let translationCache: ByteBudgetLru<string, string> | null = null
subscribeRuntimePerformanceProfile(() => { translationCache = null })

function cachedTranslations(): ByteBudgetLru<string, string> {
    return translationCache ??= new ByteBudgetLru<string, string>(
        getRuntimePerformanceBudgets().translationCacheBytes,
        (key, value) => (key.length + value.length) * 2 + 32,
    )
}

// A composer entry and its reverse can depend on several LLM cache keys.
let llmSessionRevision = 0
let llmLastClear = 0

function llmRevision(db: Database): number | undefined {
    return db.translatorType === 'llm' ? llmSessionRevision : undefined
}

function translationCacheKey(db: Database, from: string, target: string, reverse: boolean, text: string): string {
    const source = db.translatorType === 'deeplX' ? db.deeplXOptions?.url : llmRevision(db)
    return JSON.stringify([reverse, db.translatorType, db.translatorInputLanguage, from, target, source, !!db.useExperimentalGoogleTranslator]) + text
}

function rememberTranslation(key: string, value: string): void {
    const cache = cachedTranslations()
    if (cache.get(key) === undefined) cache.set(key, value)
}

// Requests still in flight, so overlapping parses of one row pay for a text once.
// A translation reports its failure in one error mode, so its key carries the mode;
// an LLM request returns its failure for each caller to report.
interface PendingTranslation {
    result: Promise<string>
    waiters?: (AbortSignal | undefined)[]
}
const pendingTranslations = new Map<string, PendingTranslation>()
interface LLMConsumer {
    resolve: (value?: string | Promise<string>) => void
    reject: (error: unknown) => void
}

interface PendingLLMTranslation {
    controller: AbortController
    consumers: Set<LLMConsumer>
    refresh: boolean
}

const pendingLLMTranslations = new Map<string, PendingLLMTranslation>()

let bergamotTranslate: (text: string, from: string, to: string, html?: boolean) => Promise<string>|null = null

export const LLMCacheStorage = localforage.createInstance({
    name: "LLMTranslateCache"
})

let waitTrans = 0

// Google refuses some client names with 429 in some regions while it still answers others.
const googleTranslateClients = ['dict-chrome-ex', 'at', 'gtx']
// The client that answered last, which later requests ask first.
let googleTranslateClient = 0

export interface TranslateHTMLContext {
    scriptContext: ProcessScriptCaptureContext
    /** The row the app core displays the translated text against. */
    parserProjection?: BoundedLiveChatParserProjection
    projectedChatID?: number
    chara?: character | string
    cbsConditions?: CbsConditions
    /** A row of the live chat, which shares the translations made this session. */
    liveProjection?: true
}

function sharesLiveTranslation(captureContext?: TranslateHTMLContext): boolean {
    return !captureContext || captureContext.liveProjection === true
}

/** Keeps a translation of the live chat for this session, in both directions. */
export function rememberLiveTranslation(text: string, result: string, reverse: boolean, from: string, target: string, captureContext?: TranslateHTMLContext): void {
    if(!sharesLiveTranslation(captureContext)){
        return
    }
    const db = captureContext?.scriptContext.parserContext.database ?? getDatabase()
    const origin = reverse ? result : text
    const translated = reverse ? text : result
    rememberTranslation(translationCacheKey(db, from, target, false, origin), translated)
    rememberTranslation(translationCacheKey(db, from, target, true, translated), origin)
}

export function getCurrentTranslatorPreset(database: Database = getDatabase()): TranslatorPreset {
    return getCurrentTranslatorPresetFromState(database)
}

function sessionTranslation(db: Database, reverse: boolean, text: string): string | undefined {
    if(text === ''){
        return ''
    }
    const target = db.aiModel.startsWith('novellist') ? 'ja' : 'en'
    return cachedTranslations().get(translationCacheKey(db, db.translator, target, reverse, text))
}

export async function translate(text:string, reverse:boolean, captureContext?: TranslateHTMLContext, errorMode: 'alert' | 'throw' = 'alert', signal?: AbortSignal) {
    const db = captureContext?.scriptContext.parserContext.database ?? getDatabase()
    const target = db.aiModel.startsWith('novellist') ? 'ja' : 'en'
    const live = sharesLiveTranslation(captureContext)
    if(live){
        const cached = sessionTranslation(db, reverse, text)
        if(cached !== undefined){
            return cached
        }
    }

    const key = live ? errorMode + translationCacheKey(db, db.translator, target, reverse, text) : undefined
    const pending = key && pendingTranslations.get(key)
    if(pending){
        pending.waiters?.push(signal)
        return pending.result
    }

    // A cancelled export can share its request with a live row that still needs the alert.
    const waiters: (AbortSignal | undefined)[] | undefined = signal && errorMode === 'alert' ? [signal] : undefined
    let result = runTranslator(text, reverse, db.translator, target, undefined, captureContext, waiters ? 'throw' : errorMode)
    if(key) result = result.finally(() => pendingTranslations.delete(key))
    if(waiters){
        result = result.catch((error: unknown) => {
            if(!(error instanceof Error && error.message.startsWith('ERR::'))) throw error
            if(waiters.some(waiter => !waiter?.aborted)) alertError(error.message)
            return text
        })
    }
    if(key) pendingTranslations.set(key, { result, waiters })
    return result
}

export async function runTranslator(text:string, reverse:boolean, from:string,target:string, exarg?:{translatorNote?:string}, captureContext?: TranslateHTMLContext, errorMode: 'alert' | 'throw' = 'alert') {
    const db = captureContext?.scriptContext.parserContext.database ?? getDatabase()
    const revision = llmRevision(db)
    const cleared = () => revision !== undefined && revision < llmLastClear
    if(nativeTranslationRoute()){
        const native = await nativeRunTranslator(text, reverse, from, target, db, sharesLiveTranslation(captureContext), errorMode)
        if(native !== undefined){
            if(native.translated && revision === llmRevision(db)){
                rememberLiveTranslation(text, native.value, reverse, from, target, captureContext)
            }
            return native.value
        }
    }
    const arg = {

        from: reverse ? from : target,

        to: reverse ? target : from,

        host: 'translate.googleapis.com',

        translatorNote: exarg?.translatorNote
    }
    const texts = text.split('\n')
    let chunks:[string,boolean][] = [['', true]]

    for(let i = 0; i < texts.length; i++){
        if( texts[i].startsWith('{{img')
            || texts[i].startsWith('{{raw')
            || texts[i].startsWith('{{video')
            || texts[i].startsWith('{{audio')
            && texts[i].endsWith('}}')
            || texts[i].length === 0){
            chunks.push([texts[i], false])
            chunks.push(["", true])
        }
        else{
            chunks[chunks.length-1][0] += texts[i]
        }
    }

    let fullResult:string[] = []

    for(const chunk of chunks){
        if(chunk[1]){
            const trimed = chunk[0].trim();
            if(trimed.length === 0){
                fullResult.push(chunk[0])
                continue
            }
            if(cleared()) return text
            const result = await translateMain(trimed, arg, captureContext);
            if(cleared()) return text

            if(result.startsWith('ERR::')){
                if (errorMode === 'throw') throw new Error(result)
                alertError(result)
                return text
            }


            fullResult.push(result.trim())
        }
        else{
            fullResult.push(chunk[0])
        }
    }

    const result = fullResult.join("\n").trim()

    if(revision === llmRevision(db)){
        rememberLiveTranslation(text, result, reverse, from, target, captureContext)
    }

    return result

}

async function translateMain(text:string, arg:{from:string, to:string, host:string, translatorNote?:string}, captureContext?: TranslateHTMLContext){
    let db = captureContext?.scriptContext.parserContext.database ?? getDatabase()
    if(db.translatorType === 'llm'){
        const tr = arg.to || 'en'
        return translateLLM(text, {to: tr, from: arg.from, translatorNote: arg.translatorNote}, captureContext)
    }
    if(db.translatorType === 'deepl'){
        const body = {
            text: [text],
            target_lang: arg.to.toLocaleUpperCase(),
        }
        let url = db.deeplOptions.freeApi ? "https://api-free.deepl.com/v2/translate" : "https://api.deepl.com/v2/translate"
        const f = await globalFetch(url, {
            headers: {
                "Authorization": "DeepL-Auth-Key " + db.deeplOptions.key,
                "Content-Type": "application/json"
            },
            body: body
        })

        if(!f.ok){
            return 'ERR::DeepL API Error' + (await f.data)
        }
        return f.data.translations[0].text

    }
    if(db.translatorType === 'deeplX'){
        if(!db.noWaitForTranslate){
            if(waitTrans - Date.now() > 0){
                const waitTime = waitTrans - Date.now()
                waitTrans = Date.now() + 3000
                await sleep(waitTime)
            }
        }

        let url = db.deeplXOptions.url ?? 'http://localhost:1188'

        if(url.endsWith('/')){
            url = url.slice(0, -1)
        }

        if(!url.endsWith('/translate')){
            url += '/translate'
        }

        let headers = { "Content-Type": "application/json" }

        const body = {text: text, target_lang: arg.to.toLocaleUpperCase(), source_lang: arg.from.toLocaleUpperCase()}

    
        if(db.deeplXOptions.token.trim() !== '') { headers["Authorization"] = "Bearer " + db.deeplXOptions.token}
        
        //Since the DeepLX API is non-CORS restricted, we can use the plain fetch function
        const f = await globalFetch(url, { method: "POST", headers: headers, body: body, plainFetchForce:true })

        if(!f.ok){ return 'ERR::DeepLX API Error' + (await f.data) }

        return f.data.data;
    }
    if(db.translatorType == "bergamot") {
        if(!bergamotTranslate){
            const bergamotTranslator = await import('./bergamotTranslator')
            bergamotTranslate = bergamotTranslator.bergamotTranslate
        }

        return bergamotTranslate(text, arg.from, arg.to, false);
    }
    if(db.useExperimentalGoogleTranslator){

        const hqAvailable = isTauri || userScriptFetch

        if(hqAvailable){
            try {
                const ua = navigator.userAgent
                const d = await globalFetch(`https://translate.google.com/m?tl=${arg.to}&sl=${arg.from}&q=${encodeURIComponent(text)}`, {
                    headers: {
                        "User-Agent": ua,
                        "Accept": "*/*",
                    },
                    method: "GET",
                    // The page is HTML, which the default JSON response would fail to parse.
                    rawResponse: true,
                })
                if(d.ok){
                    const parser = new DOMParser()
                    const dom = parser.parseFromString(new TextDecoder().decode(d.data), 'text/html')
                    const result = dom.querySelector('.result-container')?.textContent?.trim()
                    if(result){
                        return result
                    }
                }
            } catch (error) {
                
            }
        }
    }


    // The text goes in the body, which has no URL length limit.
    const request = {
        method: "POST",
        headers: { "Content-Type": "application/x-www-form-urlencoded;charset=UTF-8" },
        body: 'q=' + encodeURIComponent(text),
    }
    let f: Response | null = null
    let networkError: unknown
    // Another translation may change the remembered client while this one walks the list.
    const firstClient = googleTranslateClient
    for(let attempt = 0; attempt < googleTranslateClients.length; attempt++){
        // Release the refused response before asking the next client.
        await f?.body?.cancel().catch(() => {})
        f = null
        const client = (firstClient + attempt) % googleTranslateClients.length
        const url = `https://${arg.host}/translate_a/single?client=${googleTranslateClients[client]}&dt=t&sl=${db.translatorInputLanguage}&tl=${arg.to}`
        // Google can refuse one HTTP client while it still answers another, and a refusal
        // may reach the WebView only as a network error.
        try {
            f = await fetch(url, request)
        } catch (error) {
            networkError = error
        }
        if(isTauri && (f === null || f.status === 429)){
            await f?.body?.cancel().catch(() => {})
            try {
                f = await fetchNative(url, { ...request, logFetch: false })
            } catch (error) {
                networkError = error
            }
        }
        if(f !== null && f.status !== 429){
            googleTranslateClient = client
            break
        }
    }
    if(f === null){
        throw networkError
    }

    if(!f.ok){
        // An unread native body keeps its response open until the idle timeout.
        await f.body?.cancel().catch(() => {})
        return `ERR::Google Translate Error ${f.status}`
    }

    const res = await f.json()

    

    if(typeof(res) === 'string'){

        return res as unknown as string

    }

    if((!res[0]) || res[0].length === 0){
        return text
    }

    const result = (res[0].map((s) => s[0]).filter(Boolean).join('') as string).replace(/\* ([^*]+)\*/g, '*$1*').replace(/\*([^*]+) \*/g, '*$1*');
    return result
}

export async function translateVox(text:string) {    
    return jaTrans(text)
}


async function jaTrans(text:string) {
    return await runTranslator(text, true, 'en','ja')
}

export function isExpTranslator(database: Database = getDatabase()){
    const db = database
    return db.translatorType === 'llm' || db.translatorType === 'deepl' || db.translatorType === 'deeplX'
}

/** The `editdisplay` scripts over a translated part of a message. */
async function runRowDisplayScripts(
    text: string, char: character | simpleCharacterArgument, chatID: number, captureContext?: TranslateHTMLContext, signal?: AbortSignal,
): Promise<string> {
    const { scriptContext, parserProjection, projectedChatID, cbsConditions } = captureContext ?? {}
    let nativeDisplay: ReturnType<typeof displayScriptRunner> | undefined
    if (routesDisplayNatively(text)) {
        const renderContext = { scriptContext, parserProjection, projectedChatID }
        const context = displayContextFor(char, chatID, renderContext, cbsConditions ?? {})
        // The page holds only a part of a conversation the app core reads, so its own scripts would run on that part.
        if (!context && scriptContext?.parserContext.displayHistory) return text
        nativeDisplay = context && displayScriptRunner(text, context, displayPluginModel(renderContext), signal)
    }
    const { processScriptFull } = await import('../process/scripts')
    const { data } = await processScriptFull(char, text, 'editdisplay', chatID, cbsConditions, {
        captureContext: scriptContext,
        projectedChatID,
        rowPart: true,
        cache: captureContext ? 'bypass' : 'normal',
        signal,
        nativeDisplay,
    })
    return data
}

export async function translateHTML(
    html: string,
    reverse:boolean,
    charArg:simpleCharacterArgument|character|string|null = '',
    chatID:number,
    regenerate = false,
    captureContext?: TranslateHTMLContext,
    signal?: AbortSignal,
): Promise<string> {
    signal?.throwIfAborted()
    if (!html) {
        return html
    }

    const db = captureContext?.scriptContext.parserContext.database ?? getDatabase()
    let alwaysExistChar: character | simpleCharacterArgument;
    if(charArg){
        if(typeof(charArg) === 'string'){
            const charId = captureContext?.scriptContext.parserContext.selectedCharID ?? get(selectedCharID)
            alwaysExistChar = db.characters[charId]
        }
        else{
            alwaysExistChar=charArg
        }
    } else if(captureContext) {
        alwaysExistChar = captureContext.scriptContext.parserContext.character
    } else {
        alwaysExistChar = {
            type: 'simple',
            customscript: [],
            virtualscript: null,
            emotionImages: [],
            chaId: 'simple'
        }
    }
    let DoingChat = sharesLiveTranslation(captureContext) ? get(doingChat) : false
    const parser = captureContext?.scriptContext.parserContext
    if (!isTauri && parser?.prepareHistory) {
        const historyAccess = await parser.prepareHistory(edittransPatterns(alwaysExistChar, captureContext).join('\n'), chatID, false)
        captureContext = { ...captureContext, scriptContext: { ...captureContext.scriptContext,
            parserContext: { ...parser, historyAccess } } }
    }
    let sessionTranslationsOnly = false
    if(DoingChat){
        if(isExpTranslator(db)){
            const joining = db.translatorType === 'llm' && !regenerate && pendingLLMTranslations.has(normalizeLLMCacheKey(html))
            if(!joining && !(db.translatorType === 'llm' && await getLLMCache(html) !== null)){
                if(db.translatorType === 'llm' || !captureContext){
                    return html
                }
                // A live row keeps the translations made earlier this session.
                sessionTranslationsOnly = true
            }
        }
    }
    if(db.translatorType === 'llm'){
        const tr = db.translator || 'en'
        const from = db.translatorInputLanguage
        let r = await translateLLM(html, {to: tr, from: from, regenerate}, captureContext, signal)
        signal?.throwIfAborted()
        if(r.startsWith('ERR::')){
            alertError(r)
            r = html
        }
        if(db.playMessageOnTranslateEnd){
            const audio = new Audio(sendSound);
            audio.play().catch(() => {});
        }

        return runEdittransRegex(r, charArg, alwaysExistChar, chatID, captureContext, signal)
    }
    if(db.translatorType == "bergamot" && db.htmlTranslation) {
        const from = db.aiModel.startsWith('novellist') ? 'ja' : 'en'
        const to = db.translator || 'en'

        if(!bergamotTranslate){
            const bergamotTranslator = await import('./bergamotTranslator')
            bergamotTranslate = bergamotTranslator.bergamotTranslate
        }
 
        const translated = await bergamotTranslate(html, from, to, true)
        signal?.throwIfAborted()
        return runEdittransRegex(translated, charArg, alwaysExistChar, chatID, captureContext, signal)
    }
    let missedSessionTranslation = false
    const translateText = async (text: string) => {
        if(!sessionTranslationsOnly){
            return translate(text, reverse, captureContext, 'alert', signal)
        }
        const cached = sessionTranslation(db, reverse, text)
        if(cached === undefined){
            missedSessionTranslation = true
            return text
        }
        return cached
    }
    const dom = new DOMParser().parseFromString(html, 'text/html');
    let promises: Promise<void>[] = [];
    const batchDeepLX = needSuperChunkedTranslate(db)
    const separator = '\n■\n'
    const batch: Node[] = []
    let batchLength = 0

    function translateBatchText(text: string) {
        signal?.throwIfAborted()
        const pending = translateText(text)
        return signal ? untilAborted(pending, signal) : pending
    }

    async function flushDeepLX() {
        if (!batch.length) return
        const text = batch.map(node => node.textContent).join(separator)
        const translated = await translateBatchText(text)
        if (translated !== text) {
            const parts = batch.length === 1 ? [translated] : translated.split('■')
            if (parts.length === batch.length) {
                batch.forEach((node, index) => { node.textContent = parts[index] })
            } else {
                // The server changed the separators. Translate the original nodes individually.
                for (const node of batch) {
                    node.textContent = await translateBatchText(node.textContent)
                }
            }
        }
        batch.length = 0
        batchLength = 0
    }

    async function translateNodeText(node:Node, reprocessDisplayScript:boolean = false) {
        if(node.textContent.trim().length !== 0){
            if (batchDeepLX) {
                if (batchLength + node.textContent.length >= 5000) await flushDeepLX()
                batchLength += (batch.length ? separator.length : 0) + node.textContent.length
                batch.push(node)
                return
            }

            const translateChunks = (node.textContent || '').split(/\n\n+/g);
            let translatedChunksPromises: Promise<string>[] = [];
            for (const chunk of translateChunks) {
                const translatedPromise = translateText(chunk);
                translatedChunksPromises.push(translatedPromise);
            }

            const translatedChunks = await Promise.all(translatedChunksPromises);
            signal?.throwIfAborted()
            let translated = translatedChunks.join("\n\n");
            if (!reprocessDisplayScript) {
                node.textContent = translated;
                return;
            }
            
            const processedTranslated = await withDisplayWork(
                displayRecoveryTarget(() => getCurrentCharacter(), alwaysExistChar.chaId),
                () => isTauri && !charArg && !captureContext
                    ? runEditDisplay(translated, undefined, signal)
                    : runRowDisplayScripts(translated, alwaysExistChar, chatID, captureContext, signal),
            );
            // If the translation is the same, don't replace the node
            if (translated == processedTranslated) {
                node.textContent = processedTranslated;
                await renderNodeMarkdown(node)
                return;
            }

            // Replace the old node with the new one
            const newNode = dom.createElement(
                node.nodeType === Node.TEXT_NODE ? "span" : node.nodeName
            );
            newNode.innerHTML = processedTranslated;
            node.parentNode.replaceChild(newNode, node);
            await renderNodeMarkdown(newNode);
        }
    }

    // Recursive function to translate all text nodes
    async function translateNode(node: Node, parent?: Node): Promise<void> {
        if (node.nodeType === Node.TEXT_NODE) {
            // Translate the text content of the node
            if(node.textContent && parent){
                const parentName = parent.nodeName.toLowerCase();
                if(parentName === 'script' || parentName === 'style'){
                    return
                }
                // A full batch must finish before traversal appends another node.
                if (batchDeepLX) return translateNodeText(node)
                if(promises.length > 10){
                    await Promise.all(promises)
                    promises = []
                }
                promises.push(translateNodeText(node))
            }
        } else if(node.nodeType === Node.ELEMENT_NODE) {
            // Translate child nodes
            //skip if it's a script or style tag
            if(node.nodeName.toLowerCase() === 'script' || node.nodeName.toLowerCase() === 'style'){
                return
            }
            // combineTranslation feature
            if (
                db.combineTranslation &&
                node.nodeName.toLowerCase() === "p" &&
                node instanceof HTMLElement
            ) {
                const children = Array.from(node.childNodes);
                const blacklist = ["img", "iframe", "script", "style", "div", "button", "audio", "video"];
                const hasBlacklistChild = children.some((child) =>
                    blacklist.includes(child.nodeName.toLowerCase())
                );
                if (!hasBlacklistChild && (node as Element)?.getAttribute('translate') !== 'no'){
                    const text = getNodetextToSentence(node);
                    const sentences = text.split("\n");
                    if (sentences.length > 1) {
                        // Multiple sentences seperated by <br> tags
                        // reconstruct the p tag
                        node.innerHTML = "";
                        for (const sentence of sentences) {
                            const newNode = document.createElement("span");
                            newNode.textContent = sentence;
                            node.appendChild(newNode);
                            await translateNodeText(newNode, true);
                            node.appendChild(document.createElement("br"));
                        }
                    } else {
                        // Single sentence
                        node.innerHTML = sentences[0];
                        await translateNodeText(node, true);
                    }
                    return;
                }
            }

            for (const child of Array.from(node.childNodes)) {
                if(node.nodeType === Node.ELEMENT_NODE && (node as Element)?.getAttribute('translate') === 'no'){
                    continue
                }
                await translateNode(child, node);
            }
        }
    }
    

    // Start translation from the body element
    await translateNode(dom.body);

    if (batchDeepLX) await flushDeepLX()

    await Promise.all(promises)
    signal?.throwIfAborted()
    if(missedSessionTranslation){
        return html
    }
    // Serialize the DOM back to HTML
    const serializer = new XMLSerializer();
    let translatedHTML = serializer.serializeToString(dom);
    // Remove the outer <html|body|head> tags
    translatedHTML = translatedHTML.replace(/<\/?(html|body|head)[^>]*>/g, '');

    translatedHTML = await runEdittransRegex(translatedHTML, charArg, alwaysExistChar, chatID, captureContext, signal);

    // Return the translated HTML, excluding the outer <body> tags if needed
    return translatedHTML
}

async function renderNodeMarkdown(node: Node): Promise<void> {
    if (!isTauri) return applyMarkdownToNode(node)
    const texts: Node[] = []
    const collect = (node: Node) => {
        if (node.nodeType !== Node.TEXT_NODE) node.childNodes.forEach(collect)
        else if (node.textContent) texts.push(node)
    }
    collect(node)
    const rendered = await renderMarkdownTexts(texts.map((text) => text.textContent))
    texts.forEach((text, index) => {
        if (rendered[index] === text.textContent) return
        const span = text.ownerDocument.createElement('span')
        span.innerHTML = rendered[index]
        // The text keeps the inline style of its parent.
        const parentStyle = (text.parentNode as HTMLElement | null)?.style
        for (let i = 0; i < (parentStyle?.length ?? 0); i++) {
            span.style.setProperty(parentStyle[i], parentStyle.getPropertyValue(parentStyle[i]))
        }
        ;(text as ChildNode).replaceWith(span)
    })
}

async function parsePromptChatML(prompt: string): Promise<OpenAIChat[] | null> {
    if (!isTauri) return parseChatML(prompt)
    const messages = splitChatML(prompt)
    if (!messages) return null
    const evaluated = await evaluateTexts(messages.map(({ content }) => ({ text: content })))
    return messages.map((message, index) => ({ ...message, content: evaluated[index].text }))
}

function needSuperChunkedTranslate(database: Database = getDatabase()){
    return database.translatorType === 'deeplX'
}

// Deferred inlay slot markers embed a per-render counter, so two parses of
// the same message can differ only by slot numbers. Strip them so cache keys
// stay stable across renders and match key computations that parse without
// a marker registry (e.g. translation edit in Chat.svelte).
const inlaySlotMarkerRegex = /\sdata-risu-inlay-slot="[0-9a-z]+"/g
function normalizeLLMCacheKey(key:string):string{
    return key.replace(inlaySlotMarkerRegex, '')
}

/** The translation, or an `ERR::` message that the caller reports like the other translators' errors. */
function translateLLM(text:string, arg:{to:string, from:string, regenerate?:boolean,translatorNote?:string}, captureContext?: TranslateHTMLContext, signal?: AbortSignal):Promise<string>{
    signal?.throwIfAborted()
    const key = normalizeLLMCacheKey(text)
    let pending = pendingLLMTranslations.get(key)
    if(!pending || arg.regenerate){
        if(arg.regenerate) llmSessionRevision++
        const previous = pending
        const controller = new AbortController()
        // A retranslation refreshes the cache even if its initiating row is replaced.
        pending = { controller, consumers: previous?.consumers ?? new Set(), refresh: !!arg.regenerate }
        pendingLLMTranslations.set(key, pending)
        previous?.controller.abort()
        const finish = (deliver: (consumer: LLMConsumer) => void) => {
            if(pendingLLMTranslations.get(key) !== pending) return
            pendingLLMTranslations.delete(key)
            pending.consumers.forEach(deliver)
        }
        requestLLMTranslation(text, arg, captureContext, controller.signal).then(
            result => finish(consumer => consumer.resolve(result)),
            error => finish(consumer => consumer.reject(error)),
        )
    }

    return new Promise<string>((resolve, reject) => {
        const abort = () => {
            pending.consumers.delete(consumer)
            reject(signal.reason)
            if(!pending.refresh && !pending.consumers.size){
                if(pendingLLMTranslations.get(key) !== pending) return
                pendingLLMTranslations.delete(key)
                pending.controller.abort()
            }
        }
        const consumer: LLMConsumer = {
            resolve(value) {
                signal?.removeEventListener('abort', abort)
                resolve(value ?? text)
            },
            reject(error) {
                signal?.removeEventListener('abort', abort)
                reject(error)
            },
        }
        pending.consumers.add(consumer)
        signal?.addEventListener('abort', abort, { once: true })
    })
}

function replaceLLMTranslation(key: string, value?: Promise<string>) {
    const pending = pendingLLMTranslations.get(key)
    if(!pending) return
    pendingLLMTranslations.delete(key)
    pending.controller.abort()
    pending.consumers.forEach(consumer => consumer.resolve(value))
}

function cancelPendingLLMTranslations() {
    llmLastClear = ++llmSessionRevision
    for(const key of pendingLLMTranslations.keys()) replaceLLMTranslation(key)
}

if(typeof window !== 'undefined') window.addEventListener('pagehide', cancelPendingLLMTranslations)

async function requestLLMTranslation(text:string, arg:{to:string, from:string, regenerate?:boolean,translatorNote?:string}, captureContext: TranslateHTMLContext | undefined, signal: AbortSignal):Promise<string>{
    const cacheKey = normalizeLLMCacheKey(text)
    if(!arg.regenerate){
        const cacheMatch = await LLMCacheStorage.getItem(cacheKey)
        signal.throwIfAborted()
        if(cacheMatch !== null){
            return cacheMatch as string
        }
    }
    const styleDecodeRegex = /<risu-style>.+?<\/risu-style>/gs
    const styleDecodes:string[] = []
    text = text.replace(styleDecodeRegex, (match) => {
        styleDecodes.push(match)
        return `<style-data style-index="${styleDecodes.length-1}"></style-data>`
    })

    const db = captureContext?.scriptContext.parserContext.database ?? getDatabase()
    const charIndex = captureContext?.scriptContext.parserContext.selectedCharID ?? get(selectedCharID)
    const currentChar = db.characters[charIndex]
    const translatorNote = arg.translatorNote || (currentChar?.translatorNote ?? "")

    let formated:OpenAIChat[] = []
    const preset = captureContext
        ? getCurrentTranslatorPreset({
            ...db,
            translatorPresets: db.translatorPresets?.map((preset) => ({ ...preset })),
        })
        : getCurrentTranslatorPreset(db)
    let prompt = preset.prompt || defaultTranslatorPrompt
    let parsedPrompt = await parsePromptChatML(prompt.replaceAll('{{slot::from}}', arg.from).replaceAll('{{slot}}', arg.to).replaceAll('{{solt::content}}', text).replaceAll('{{slot::content}}', text).replaceAll('{{slot::tnote}}', translatorNote))
    if(parsedPrompt){
        formated = parsedPrompt
    }
    else{
        prompt = prompt.replaceAll('{{slot}}', arg.to).replaceAll('{{slot::tnote}}', translatorNote).replaceAll('{{slot::from}}', arg.from)
        formated = [
            {
                'role': 'system',
                'content': prompt
            },
            {
                'role': 'user',
                'content': text
            }
        ]
    }
    const rq = await requestChatData({
        nativeAux: true,
        formated,
        bias: {},
        useStreaming: false,
        noMultiGen: true,
        maxTokens: preset.maxResponse,
    }, 'translate', signal)
    signal.throwIfAborted()

    if(rq.type === 'fail'){
        return 'ERR::' + rq.result
    }
    if(rq.type === 'streaming' || rq.type === 'multiline'){
        return 'ERR::Unexpected response type'
    }
    const result = rq.result.replace(/<style-data style-index="(\d+)" ?\/?>/g, (match, p1) => {
        return styleDecodes[parseInt(p1)] ?? ''
    }).replace(/<\/style-data>/g, '')
    await LLMCacheStorage.setItem(cacheKey, result)
    return result
}

export async function getLLMCache(text:string):Promise<string | null>{
    return await LLMCacheStorage.getItem(normalizeLLMCacheKey(text))
}

export async function searchLLMCache(partialKey:string):Promise<{key: string, value: string}[]>{
    const results:{key: string, value: string}[] = []
    await LLMCacheStorage.iterate<string, void>((value, key) => {
        if(key.includes(partialKey)){
            results.push({key, value})
        }
    })
    return results
}

export async function setLLMCache(key:string, value:string):Promise<void>{
    const cacheKey = normalizeLLMCacheKey(key)
    llmSessionRevision++
    const write = LLMCacheStorage.setItem(cacheKey, value)
    replaceLLMTranslation(cacheKey, write)
    await write
}

export async function exportLLMCacheAsJSON():Promise<Record<string, string>>{
    const result:Record<string, string> = {}
    await LLMCacheStorage.iterate<string, void>((value, key) => {
        result[key] = value
    })
    return result
}

export async function importLLMCacheFromJSON(data:Record<string, string>):Promise<{count: number, failed: number}>{
    let count = 0
    let failed = 0
    for(const [key, value] of Object.entries(data)){
        try{
            await setLLMCache(key, value)
            count++
        }catch{
            failed++
        }
    }
    return {count, failed}
}

export async function clearLLMCache():Promise<void>{
    cancelPendingLLMTranslations()
    await LLMCacheStorage.clear()
}


interface pEdittransScript {
    script: customscript
    flag: string
    order: number
    actions: string[]
}

function regexScripts(alwaysExistChar: character | simpleCharacterArgument, captureContext?: TranslateHTMLContext): customscript[] {
    const db = captureContext?.scriptContext.parserContext.database ?? getDatabase()
    return [
        ...(captureContext?.scriptContext.presetRegex ?? db.presetRegex ?? []),
        ...(captureContext?.scriptContext.moduleRegexScripts ?? getModuleRegexScripts() ?? []),
        ...(alwaysExistChar?.customscript ?? []),
    ]
}

/** The patterns of the translation scripts whose CBS runs first. */
function edittransPatterns(alwaysExistChar: character | simpleCharacterArgument, captureContext?: TranslateHTMLContext): string[] {
    return regexScripts(alwaysExistChar, captureContext)
        .filter((script) => script.type === 'edittrans' && /<[^>]*\bcbs\b[^>]*>/.test(script.flag ?? '')).map((script) => script.in)
}

/** `applyEdittransRegex`. In the app the core evaluates the patterns before. */
async function runEdittransRegex(
    text: string,
    charArg: simpleCharacterArgument | character | string | null,
    alwaysExistChar: character | simpleCharacterArgument,
    chatID: number,
    captureContext?: TranslateHTMLContext,
    signal?: AbortSignal,
): Promise<string> {
    if (!isTauri || charArg === '') return applyEdittransRegex(text, charArg, alwaysExistChar, chatID, captureContext)
    const parser = captureContext?.scriptContext.parserContext
    const chat = parser?.character.chats[parser.character.chatPage]
    const patterns = new Map<string, string>()
    await Promise.all([...new Set(edittransPatterns(alwaysExistChar, captureContext))].map(async (pattern) => {
        try {
            patterns.set(pattern, await evaluateText(pattern, {
                index: chatID,
                conditions: captureContext?.cbsConditions,
                target: parser && {
                    ...selectedTextTarget(),
                    characterId: parser.character.chaId,
                    conversationId: chat?.id,
                    currentTime: parser.currentTime,
                    overrides: {
                        userName: parser.userName,
                        personaPrompt: parser.personaPrompt,
                        // A row of the live chat follows the variables the chat has now.
                        scriptstate: captureContext.liveProjection ? undefined : chat?.scriptstate,
                    },
                },
            }))
        } catch (error) {
            console.error(error)
        }
    }))
    signal?.throwIfAborted()
    return applyEdittransRegex(text, charArg, alwaysExistChar, chatID, captureContext, patterns)
}

/** `patterns` holds the evaluated pattern of each script with CBS. A script without one is left out. */
export function applyEdittransRegex(
      text: string,
      charArg: simpleCharacterArgument | character | string | null,
      alwaysExistChar: character | simpleCharacterArgument,
      chatID = -1,
      captureContext?: TranslateHTMLContext,
      patterns?: ReadonlyMap<string, string>,
  ): string {
      if (charArg === '') return text

      const scripts = regexScripts(alwaysExistChar, captureContext)
      const parsedScripts: pEdittransScript[] = []
      let orderChanged = false

      for (const script of scripts) {
          if (script.type !== 'edittrans') {
              continue
          }
          if (!script.in) {
              continue
          }

          let flag = 'g'
          if (script.ableFlag) {
              flag = script.flag || 'g'
          }

          let order = 0
          const actions: string[] = []

          //parse custom flags, same as processScriptFull
          flag = flag.replace(/<(.+?)>/g, (v: string, p1: string) => {
              const meta = p1.split(',').map((v) => v.trim())
              for (const m of meta) {
                  if (m.startsWith('order ')) {
                      order = parseInt(m.substring(6))
                      orderChanged = true
                  }
                  else {
                      actions.push(m)
                  }
              }

              return ''
          })

          if (actions.includes('move_top') || actions.includes('move_bottom')) {
              flag = flag.replace('g', '') //temperary fix
          }

          //remove unsupported flag
          flag = flag.trim().replace(/[^dgimsuvy]/g, '')

          //remove repeated flags
          flag = flag.split('').filter((v, i, a) => a.indexOf(v) === i).join('')

          if (flag.length === 0) {
              flag = 'u'
          }

          parsedScripts.push({ script, flag, order, actions })
      }

      if (orderChanged) {
          parsedScripts.sort((a, b) => b.order - a.order) //sort by order
      }

      for (const pscript of parsedScripts) {
          try {
              const script = pscript.script

              let input = script.in
              if (pscript.actions.includes('cbs') && patterns) {
                  input = patterns.get(input)
                  if (input === undefined) continue
              }
              else if (pscript.actions.includes('cbs')) {
                  const parser = captureContext?.scriptContext.parserContext
                  input = risuChatParser(input, parser ? {
                      chatID,
                      projectedChatID: captureContext.projectedChatID,
                      historyOffset: parser.historyOffset,
                      historyAccess: parser.historyAccess,
                      cbsConditions: captureContext.cbsConditions,
                      db: parser.database,
                      chara: captureContext.chara ?? parser.character,
                      userName: parser.userName,
                      personaPrompt: parser.personaPrompt,
                      modules: parser.modules,
                      moduleLorebooks: parser.moduleLorebooks,
                      selectedCharID: parser.selectedCharID,
                      chatVariables: parser.chatVariables,
                      globalChatVariables: parser.globalChatVariables,
                      currentTime: parser.currentTime,
                      triggerId: parser.triggerId,
                  } : { chatID })
              }

              const reg = new RegExp(input, pscript.flag)
              const outScript = script.out.replaceAll("$n", "\n")

              if (pscript.actions.includes('move_top') || pscript.actions.includes('move_bottom')) {
                  const isGlobal = pscript.flag.includes('g')
                  const matchAll = isGlobal ? text.matchAll(reg) : [text.match(reg)]
                  text = text.replace(reg, "")
                  for (const matched of matchAll) {
                      if (matched) {
                          const inData = matched[0]
                          const out = outScript
                              .replace(/(?<!\$)\$[0-9]+/g, (v) => {
                                  const index = parseInt(v.substring(1))
                                  if (index < matched.length) {
                                      return matched[index]
                                  }
                                  return v
                              })
                              .replace(/\$\&/g, inData)
                              //kept identical to processScriptFull, where parseInt on a group name never resolves
                              .replace(/(?<!\$)\$<([^>]+)>/g, (v) => {
                                  const groupName = parseInt(v.substring(2, v.length - 1))
                                  if (matched.groups && matched.groups[groupName]) {
                                      return matched.groups[groupName]
                                  }
                                  return v
                              })
                          if (pscript.actions.includes('move_top')) {
                              text = out + '\n' + text
                          }
                          else {
                              text = text + '\n' + out
                          }
                      }
                  }
              }
              else {
                  text = text.replace(reg, outScript)
              }
          } catch (error) {
              if (error instanceof CbsHistoryAccessError) throw error
              console.error(error)
          }
      }
      return text
  }
