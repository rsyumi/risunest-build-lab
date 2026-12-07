// Records the cases of url.cases.mjs in a WebView's JavaScript engine into
// tests/fixtures/rust-core/url/url-webview.expected.json and url-recent-webview.expected.json: `new URL`, its setters
// and `searchParams`, and whether `new Request` accepts the URL, as url.oracle.test.ts records them in Node. A contract
// set: the engine, not TS, decides the results. The Rust replay reads both recordings.
//
//   node benchmarks/rust-core-oracles/url-webview.capture.mjs --browser <msedge.exe>
//   node benchmarks/rust-core-oracles/url-webview.capture.mjs --cdp http://127.0.0.1:<port>
//
// `webviewEngine.mjs` describes both options. RUST_CORE_ORACLE_WRITE=1 writes the expected files; otherwise the capture
// is compared with them.
import { readOracleCases, settleOracle } from './oracleFile.ts'
import { evaluateInEngine } from './webviewEngine.mjs'

// Runs in the engine. `Request` only checks the URL; nothing is fetched.
function capture(sets) {
    const text = (value) => typeof value === 'string' ? value : String.fromCharCode(...value.u)
    const getters = (url) => ({ href: url.href, origin: url.origin, protocol: url.protocol, username: url.username, password: url.password,
        host: url.host, hostname: url.hostname, port: url.port, pathname: url.pathname, search: url.search, hash: url.hash })
    function run(entry) {
        let url
        try {
            url = entry.base === undefined ? new URL(text(entry.input)) : new URL(text(entry.input), text(entry.base))
        } catch (error) {
            return { throws: error.name }
        }
        if (entry.ops === undefined) return getters(url)
        const ops = entry.ops.map(([name, ...args]) => {
            const [first, second] = args.map(text)
            switch (name) {
                case 'pathname': url.pathname = first; return null
                case 'search': url.search = first; return null
                case 'has': return url.searchParams.has(first)
                case 'set': url.searchParams.set(first, second); return null
                case 'params': return [url.searchParams.toString(), [...url.searchParams]]
                default: throw new Error(`unknown op ${name}`)
            }
        })
        return { ...getters(url), ops }
    }
    function request(entry, webview) {
        const target = entry.base === undefined && entry.ops === undefined || webview.throws !== undefined ? text(entry.input) : webview.href
        try {
            return { url: new Request(target).url }
        } catch (error) {
            return { throws: error.name }
        }
    }
    return sets.map(cases => cases.map(entry => {
        if (entry.family === 'engine') return { userAgent: navigator.userAgent }
        const webview = run(entry)
        return { webview, request: request(entry, webview) }
    }))
}

const sets = ['url', 'url-recent'].map(name => readOracleCases('url', name))
const results = await evaluateInEngine(`(${capture})(${JSON.stringify(sets.map(set => set.cases))})`, 'url-webview-')
console.log(results[0].at(-1).userAgent)
sets.forEach((set, index) => {
    // Beside the Node recording of the same cases file.
    const expectedPath = set.expectedPath.replace(/\.expected\.json$/, '-webview.expected.json')
    console.log(expectedPath, settleOracle({ ...set, expectedPath }, results[index], { generator: import.meta.url, tsSources: [] }))
})
