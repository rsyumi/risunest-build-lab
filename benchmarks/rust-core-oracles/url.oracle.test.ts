import { afterAll, it } from 'vitest'
import { existsSync, readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { isDeepStrictEqual } from 'node:util'
import { Worker } from 'node:worker_threads'
import { readOracleCases, settleOracle, writeVariable, type ExpectedFile, type OracleCase, type OracleSet } from './oracleFile'

// Records what Node's own `URL`, `URLSearchParams` and `Request` and the reference implementation of the URL Standard
// (whatwg-url, through jsdom) do with each case of url.cases.mjs. A contract set: the engines, not TS, decide the
// results, so no product source is hashed. url-webview.capture.mjs records the same cases in a WebView's engine.

type Text = string | { u: number[] }
type UrlCase = OracleCase & { family: string; input: Text; base?: Text; ops?: Text[][] }

// The happy-dom environment replaces `URL`, `URLSearchParams` and `Request`, so every engine runs in a worker, which
// has Node's own. `Request` only checks the URL here; nothing is fetched.
const engineSource = `
const { parentPort, workerData } = require('node:worker_threads')
const whatwg = require(workerData.whatwgUrl)
const text = (value) => typeof value === 'string' ? value : String.fromCharCode(...value.u)
const getters = (url) => ({ href: url.href, origin: url.origin, protocol: url.protocol, username: url.username, password: url.password,
    host: url.host, hostname: url.hostname, port: url.port, pathname: url.pathname, search: url.search, hash: url.hash })
function run(URLClass, entry) {
    let url
    try {
        url = entry.base === undefined ? new URLClass(text(entry.input)) : new URLClass(text(entry.input), text(entry.base))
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
            default: throw new Error('unknown op ' + name)
        }
    })
    return { ...getters(url), ops }
}
function request(entry, node) {
    // A plain case is the input as fetchNative passes it; otherwise the URL the case built.
    const target = entry.base === undefined && entry.ops === undefined || node.throws !== undefined ? text(entry.input) : node.href
    try {
        return { url: new Request(target).url }
    } catch (error) {
        return { throws: error.name }
    }
}
const results = workerData.cases.map(entry => {
    if (entry.family === 'engine') return null
    const node = run(URL, entry)
    return { node, spec: run(whatwg.URL, entry), request: request(entry, node) }
})
parentPort.postMessage(results)
`

// whatwg-url is not a dependency of its own; jsdom resolves the copy it uses.
const whatwgUrl = createRequire(createRequire(import.meta.url).resolve('jsdom')).resolve('whatwg-url')

const workers: Worker[] = []
afterAll(async () => { await Promise.all(workers.map(worker => worker.terminate())) })

async function record(cases: UrlCase[]) {
    const worker = new Worker(engineSource, { eval: true, workerData: { whatwgUrl, cases } })
    workers.push(worker)
    return await new Promise<unknown[]>((resolve, reject) => {
        worker.once('message', resolve)
        worker.once('error', reject)
    })
}

type Answer = { throws?: string; href?: string }
type Recorded = { node: Answer; spec: Answer; request: Answer }

// Node's `URL` and `Request` follow the ICU of the Node release that runs the test, and that release moves. Where the
// committed Node answer differs from whatwg-url's, compare mode also takes a Node that now gives whatwg-url's answer,
// with the `Request` result that answer implies. whatwg-url, pinned by the lockfile, stays strict, and so does Node on
// every other case.
function acceptConvergedNode(set: OracleSet<UrlCase>, results: unknown[]) {
    if (process.env[writeVariable] === '1' || !existsSync(set.expectedPath)) return results
    const committed = new Map((JSON.parse(readFileSync(set.expectedPath, 'utf8')) as ExpectedFile).cases
        .map(entry => [entry.id, entry.result as Recorded | null]))
    return results.map((result, index) => {
        const live = result as Recorded | null
        const recorded = committed.get(set.cases[index].id)
        if (live === null || recorded == null || isDeepStrictEqual(recorded.node, recorded.spec)) return result
        const request = recorded.spec.throws === undefined ? { url: recorded.spec.href } : { throws: recorded.spec.throws }
        const converged = isDeepStrictEqual(live.node, recorded.spec) && isDeepStrictEqual(live.request, request)
        return converged ? { ...live, node: recorded.node, request: recorded.request } : result
    })
}

for (const name of ['url', 'url-recent']) {
    it(`records ${name}`, async () => {
        const set = readOracleCases<UrlCase>('url', name)
        const results = acceptConvergedNode(set, await record(set.cases))
        settleOracle(set, results, { generator: import.meta.url, tsSources: [] })
    })
}
