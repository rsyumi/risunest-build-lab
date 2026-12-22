import type { Database } from "../storage/database.svelte"
import { fetchNative, globalFetch } from "../globalApi.svelte"
import { isTauri } from "src/ts/platform"
import { sleep } from "../util"

let waitTrans = 0

// Google refuses some client names with 429 in some regions while it still answers others.
const googleTranslateClients = ['dict-chrome-ex', 'at', 'gtx']
// The client that answered last, which later requests ask first.
let googleTranslateClient = 0

/** Asks DeepL, DeepLX or Google. A refusal comes back as text that starts with `ERR::`. */
export async function webTranslate(text:string, arg:{from:string, to:string, host:string}, db: Database): Promise<string> {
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
