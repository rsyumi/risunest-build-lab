// Writes the case files the translation oracle (services-translation.oracle.test.ts) reads: text translations through
// Google (both endpoints), DeepL and DeepLX under tests/fixtures/rust-core/services/translation. The cases are
// deterministic and use synthetic values only.
//
// A case runs `translate` or `runTranslator` one or more times on one freshly loaded translator module, so the session
// cache and the remembered Google client carry from one run to the next. `replies` answers every request of the case in
// order, whichever transport sends it; a request `new Request` or `fetch` refuses throws instead and takes no reply, and
// the reply to a `data:` URL is what the data URL processor gives for it. An
// experimental page is parsed by happy-dom's DOM, and the Rust replay answers its page need with the value recorded
// there. A run's `engine` names the part of its alert or thrown message that the
// TypeScript code writes; what follows it is text of the JavaScript engine (a `SyntaxError` or `TypeError` message),
// which the Rust replay compares by error name only. `engine: ''` marks a run whose whole thrown message is engine text.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const out = process.argv[2] ?? resolve(dirname(fileURLToPath(import.meta.url)), '../../tests/fixtures/rust-core/services/translation')
mkdirSync(out, { recursive: true })

const baseDb = {
    translatorType: 'google',
    translator: 'ko',
    translatorInputLanguage: 'auto',
    aiModel: 'gpt-4o',
    usePlainFetch: false,
    deeplOptions: { key: 'synthetic-deepl-key', freeApi: false },
    deeplXOptions: { url: 'http://localhost:1188', token: '' },
    useExperimentalGoogleTranslator: false,
    noWaitForTranslate: true,
}

// What `navigator.userAgent` reads while the cases run.
const userAgent = 'SyntheticAgent/1.0 (synthetic)'

function write(name, cases) {
    writeFileSync(`${out}/${name}.cases.json`, JSON.stringify({ schema: 1, userAgent, baseDb, cases }, null, 2) + '\n')
}

// A Google `translate_a/single` reply whose first entry holds one segment per text.
const google = (...texts) => ({ json: [texts.map(text => [text, 'source', null, null, 10]), null, 'en'] })
const page = body => ({ text: `<!DOCTYPE html><html><head><title>Google Translate</title></head><body>${body}</body></html>` })
const container = text => page(`<div class="header">Translate</div><div class="result-container">${text}</div><div class="footer">More</div>`)
const tooMany = { status: 429, text: 'Too Many Requests' }
const fetchFailed = { throws: 'fetch failed' }
const deepl = text => ({ json: { translations: [{ detected_source_language: 'EN', text }] } })
const deeplx = text => ({ json: { code: 200, data: text, alternatives: [] } })

const run = (text, extra = {}) => ({ call: 'translate', text, reverse: false, ...extra })
const runner = (text, from, target, extra = {}) => ({ call: 'runTranslator', text, reverse: false, from, target, ...extra })

function writeRequests() {
    const cases = []
    const add = (id, runs, replies, db) => cases.push({ id, ...(db ? { db } : {}), runs, replies })
    const g = { translatorType: 'google' }
    const dl = { translatorType: 'deepl' }
    const dlx = { translatorType: 'deeplX' }

    // Google, `translate_a/single`.
    add('google-basic', [run('Hello there')], [google('안녕하세요')], g)
    add('google-reverse', [run('안녕하세요', { reverse: true })], [google('Hello')], g)
    add('google-novellist-target', [run('こんにちは', { reverse: true })], [google('Hi')], { aiModel: 'novellist-synthetic' })
    add('google-input-language', [run('Bonjour')], [google('안녕')], { translatorInputLanguage: 'fr' })
    add('google-type-none-uses-google', [run('Hello')], [google('안녕')], { translatorType: 'none' })
    add('google-encoded-text', [run('a b&c=d+e?f#g/h%i "j" <k> 😀 한글')], [google('ok')])
    add('google-unreserved-text', [run("AZaz09-_.!~*'()")], [google('ok')])
    add('google-lines-joined', [run('Line one\nLine two\nLine three')], [google('하나둘셋')])
    add('google-blank-line-splits', [run('First part\n\nSecond part')], [google('첫째'), google('둘째')])
    add('google-protected-image', [run('Look\n{{img::cat.png}}\nThere')], [google('봐'), google('저기')])
    add('google-protected-raw-and-video', [run('{{raw::a.png}}\nMiddle\n{{video::b.mp4}}')], [google('중간')])
    add('google-audio-needs-closing-braces', [run('{{audio::a.mp3\nSpoken')], [google('말')])
    add('google-audio-closed-is-protected', [run('{{audio::a.mp3}}\nSpoken')], [google('말')])
    add('google-image-without-closing-braces', [run('{{img::open\nAfter')], [google('후')])
    add('google-chunk-trimmed', [run('   padded words   ')], [google('채움')])
    add('google-whitespace-chunk-kept', [run('   \n\nText')], [google('텍스트')])
    add('google-crlf-lines', [run('One\r\nTwo')], [google('하나둘')])
    add('google-run-translator-entry', [runner('Hello', 'ko', 'en')], [google('안녕')])
    add('google-run-translator-reverse', [runner('Hello', 'en', 'ja', { reverse: true })], [google('こんにちは')])
    add('google-cache-hit', [run('Cached line'), run('Cached line')], [google('캐시')])
    add('google-cache-reverse-hit', [run('Round trip'), run('왕복', { reverse: true })], [google('왕복')])
    add('google-cache-runner-shares', [runner('Shared', 'ko', 'en'), run('Shared')], [google('공유')])
    add('google-cache-language-changes-key', [run('Same text'), run('Same text', { db: { translator: 'ja' } })], [google('같은'), google('同じ')])
    add('google-cache-experimental-changes-key', [run('Flag text'), run('Flag text', { db: { useExperimentalGoogleTranslator: true } })],
        [google('플래그'), container('フラグ')])
    add('google-not-live-skips-cache', [run('Detached', { live: false }), run('Detached', { live: false })], [google('분리'), google('분리')])
    add('google-empty-text', [run('')], [])
    add('google-client-carries', [run('Busy first'), run('Next request')],
        [tooMany, tooMany, google('바쁨'), google('다음')])
    add('google-client-wraps', [run('Wrap one'), run('Wrap two')],
        [tooMany, tooMany, tooMany, tooMany, google('하나'), tooMany, tooMany, google('둘')])

    // Google, the experimental page.
    const x = { useExperimentalGoogleTranslator: true }
    add('experimental-basic', [run('Hello page')], [container('안녕 페이지')], x)
    add('experimental-reverse', [run('안녕', { reverse: true })], [container('Hello')], x)
    add('experimental-encoded-text', [run('a b&c=d "q" 😀')], [container('인코딩')], x)
    add('experimental-language-pair', [run('Hallo')], [container('안녕')], { ...x, translatorInputLanguage: 'de', translator: 'zh-TW' })
    add('experimental-miss-falls-through', [run('No container')], [page('<div class="other">x</div>'), google('대체')], x)
    add('experimental-plain-fetch', [run('Plain page')], [container('평문')], { ...x, usePlainFetch: true })

    // DeepL.
    add('deepl-basic', [run('Hello DeepL')], [deepl('안녕 딥엘')], dl)
    add('deepl-free-api', [run('Free tier')], [deepl('무료')], { ...dl, deeplOptions: { key: 'synthetic-free-key:fx', freeApi: true } })
    add('deepl-reverse', [run('안녕', { reverse: true })], [deepl('Hello')], dl)
    add('deepl-empty-key', [run('No key')], [deepl('키 없음')], { ...dl, deeplOptions: { key: '', freeApi: false } })
    add('deepl-language-upper', [run('Region')], [deepl('地區')], { ...dl, translator: 'zh-tw' })
    add('deepl-sharp-s-upper', [run('Strasse')], [deepl('x')], { ...dl, translator: 'deßﬀǰ' })
    add('deepl-json-escapes', [run('Quote " back \\ tab\tend \u0001 \u007f 😀')], [deepl('이스케이프')], dl)
    add('deepl-lone-surrogate', [run('half \udc00 pair')], [deepl('반쪽')], dl)
    add('deeplx-lone-surrogate', [run('half \ud83d')], [deeplx('반쪽')], dlx)
    add('deepl-two-chunks', [run('Part A\n\nPart B')], [deepl('가'), deepl('나')], dl)
    add('deepl-run-translator', [runner('Speak', 'en', 'ja', { reverse: true })], [deepl('話す')], dl)
    add('deepl-plain-fetch', [run('Plain')], [deepl('평문')], { ...dl, usePlainFetch: true })
    add('deepl-key-padded', [run('Padded key')], [deepl('채움')], { ...dl, deeplOptions: { key: ' synthetic-deepl-key \n', freeApi: false } })
    add('deepl-key-latin1', [run('Latin-1 key')], [deepl('라틴')], { ...dl, deeplOptions: { key: 'synthétic', freeApi: false } })

    // DeepLX.
    add('deeplx-basic', [run('Hello X')], [deeplx('안녕 X')], dlx)
    add('deeplx-url-missing', [run('Default'), run('Default')], [deeplx('기본')], { ...dlx, deeplXOptions: { token: '' } })
    add('deeplx-trailing-slash', [run('Slash')], [deeplx('슬래시')], { ...dlx, deeplXOptions: { url: 'http://deeplx.example.test:1188/', token: '' } })
    add('deeplx-already-translate', [run('Path')], [deeplx('경로')], { ...dlx, deeplXOptions: { url: 'https://deeplx.example.test/translate', token: '' } })
    add('deeplx-translate-slash', [run('Path')], [deeplx('경로')], { ...dlx, deeplXOptions: { url: 'https://deeplx.example.test/translate/', token: '' } })
    add('deeplx-custom-path', [run('Path')], [deeplx('경로')], { ...dlx, deeplXOptions: { url: 'https://deeplx.example.test/api/v1', token: '' } })
    add('deeplx-query-suffix', [run('Query')], [deeplx('쿼리')], { ...dlx, deeplXOptions: { url: 'https://deeplx.example.test/api?key=1', token: '' } })
    add('deeplx-host-normalized', [run('Host')], [deeplx('호스트')], { ...dlx, deeplXOptions: { url: 'HTTP://DeepLX.Example.Test:80/', token: '' } })
    add('deeplx-token', [run('Token')], [deeplx('토큰')], { ...dlx, deeplXOptions: { url: 'http://localhost:1188', token: 'synthetic-token' } })
    add('deeplx-token-blank', [run('Blank')], [deeplx('빈칸')], { ...dlx, deeplXOptions: { url: 'http://localhost:1188', token: '   ' } })
    add('deeplx-token-untrimmed', [run('Padded')], [deeplx('채움')], { ...dlx, deeplXOptions: { url: 'http://localhost:1188', token: ' tok ' } })
    add('deeplx-reverse-source', [run('안녕', { reverse: true })], [deeplx('Hello')], dlx)
    add('deeplx-no-throttle', [run('First'), run('Second')], [deeplx('첫째'), deeplx('둘째')], { ...dlx, noWaitForTranslate: false })
    // URL forms `new URL` accepts and serializes.
    const at = url => ({ ...dlx, deeplXOptions: { url, token: '' } })
    add('deeplx-url-ipv6', [run('IPv6')], [deeplx('주소')], at('http://[::1]:1188'))
    add('deeplx-url-dot-segments', [run('Dots')], [deeplx('점')], at('http://deeplx.example.test/a/../api/./v2'))
    add('deeplx-url-numeric-host', [run('Numeric')], [deeplx('숫자')], at('http://0x7F.1:1188'))
    add('deeplx-url-missing-slashes', [run('Slashes')], [deeplx('빗금')], at('http:deeplx.example.test:1188'))
    add('deeplx-url-empty-user-info', [run('User info')], [deeplx('빈칸')], at('http://:@deeplx.example.test:1188'))
    // The WebView reads a `data:` URL itself; the fragment keeps `/translate` out of the body.
    add('deeplx-url-data', [run('Data')], [deeplx('데이터')], at(`data:application/json,${JSON.stringify(deeplx('데이터').json)}#/translate`))
    write('requests', cases)
    return cases.length
}

function writeResponses() {
    const cases = []
    const add = (id, runs, replies, db) => cases.push({ id, ...(db ? { db } : {}), runs, replies })
    const dl = { translatorType: 'deepl' }
    const dlx = { translatorType: 'deeplX' }
    const x = { useExperimentalGoogleTranslator: true }
    const thrown = (text, extra = {}) => run(text, { errorMode: 'throw', ...extra })

    // Google bodies.
    add('google-segments-joined', [run('Two parts')], [google('둘', '부분')])
    add('google-markdown-spaces', [run('Stars')], [google('* 기울임* 그리고 *굵게 * 끝')])
    add('google-markdown-untouched', [run('Stars')], [google('*  * a* b*c *')])
    add('google-string-root', [run('Plain')], [{ json: 'plain answer' }])
    add('google-empty-first', [run('Keep me')], [{ json: [[]] }])
    add('google-null-first', [run('Keep me')], [{ json: [null, 'x'] }])
    add('google-number-root', [run('Keep me')], [{ json: 5 }])
    add('google-object-root', [run('Zero key')], [{ json: { 0: [['영']] } }])
    add('google-length-zero-object', [run('Keep me')], [{ json: [{ length: 0 }] }])
    add('google-segment-forms', [run('Forms')], [{ json: [['abc', ['Y'], [null], [''], [0], [false], ['Z'], [5], [true]]] }])
    add('google-segment-nested', [run('Nested')], [{ json: [[[['p', 'q']], [{ a: 1 }], [[null, 'r']]]] }])
    add('google-segments-empty-result', [run('Empty')], [{ json: [[[null], ['']]] }])
    add('google-null-segment-throws', [run('Bad', { engine: '' })], [{ json: [[null]] }])
    add('google-first-string-throws', [run('Bad', { engine: '' })], [{ json: ['abc'] }])
    add('google-null-root-throws', [run('Bad', { engine: '' })], [{ json: null }])
    add('google-api-err-prefix', [run('Odd')], [{ json: 'ERR::from api' }])
    add('google-status-500', [run('Fails')], [{ status: 500, text: 'Server Error' }])
    add('google-status-500-throw-mode', [thrown('Fails')], [{ status: 500, text: 'Server Error' }])
    add('google-429-everywhere', [run('Limited')], [tooMany, tooMany, tooMany, tooMany, tooMany, tooMany])
    add('google-429-native-answers', [run('Retry')], [tooMany, google('재시도')])
    add('google-429-native-500', [run('Retry')], [tooMany, { status: 500, text: 'x' }])
    add('google-network-native-answers', [run('Network')], [fetchFailed, google('네트워크')])
    add('google-network-everywhere', [run('Offline')], [fetchFailed, fetchFailed, fetchFailed, fetchFailed, fetchFailed, fetchFailed])
    add('google-429-native-throws', [run('Mixed')], [tooMany, fetchFailed, tooMany, fetchFailed, tooMany, fetchFailed])
    add('google-429-native-throws-then-ok', [run('Mixed')], [tooMany, fetchFailed, google('섞임')])
    add('google-not-json-throws', [run('Garbage', { engine: '' })], [{ text: 'Bad gateway' }])
    add('google-empty-body-throws', [run('Empty body', { engine: '' })], [{ text: '' }])
    add('google-truncated-json-throws', [run('Truncated', { engine: '' })], [{ text: '[[["안녕","Truncated",null' }])
    add('google-second-chunk-fails', [run('Good\n\nBad')], [google('좋음'), { status: 503, text: 'Unavailable' }])
    add('google-second-chunk-fails-throw', [thrown('Good\n\nBad')], [google('좋음'), { status: 503, text: 'Unavailable' }])
    add('google-lone-surrogate-throws', [run('bad \ud800 text', { engine: '' })], [])
    add('google-lone-surrogate-run-translator', [runner('bad \udc00', 'ko', 'en', { engine: '' })], [])

    // Google, the experimental page.
    add('experimental-entities', [run('Entities')], [container('a &amp; b &lt;c&gt; &quot;d&quot; &#39;e&#39; &#x41;&#66; &apos;f&apos;&nbsp;g & h &# i &#x; j')], x)
    add('experimental-numeric-references', [run('Numbers')], [container('&#128;&#x9F;&#0;&#xD800;&#x110000;&#65;&#x1F600;')], x)
    add('experimental-comment-and-breaks', [run('Comment')], [container('one<!-- note -->two<br>three<br/>four\nfive')], x)
    add('experimental-script-skipped',[run('Title')], [page('<script>var s = "<div class=\\"result-container\\">no</div>";</script><div class="result-container">예</div>')], x)
    add('experimental-nested-markup', [run('Markup')], [container('Hello <b>big</b> <span>wide <i>world</i></span>')], x)
    add('experimental-trimmed', [run('Spaces')], [container('  \n  spaced out \n ')], x)
    add('experimental-class-list', [run('Classes')], [page('<div class="x result-container y">목록</div>')], x)
    add('experimental-first-container', [run('First')], [page('<p>a</p><div class="result-container">첫째</div><div class="result-container">둘째</div>')], x)
    add('experimental-blank-falls-through', [run('Blank')], [container('   '), google('공백')], x)
    add('experimental-status-falls-through', [run('Status')], [{ status: 500, text: 'nope' }, google('상태')], x)
    add('experimental-network-falls-through', [run('Network')], [fetchFailed, google('네트워크')], x)
    add('experimental-surrogate-skips-page', [run('bad \ud800', { engine: '' })], [], x)

    // DeepL.
    add('deepl-ok', [run('Fine')], [deepl('좋아')], dl)
    add('deepl-status-object', [run('Denied')], [{ status: 403, json: { message: 'Forbidden' } }], dl)
    add('deepl-status-string', [run('Quota')], [{ status: 456, json: 'Quota exceeded' }], dl)
    add('deepl-status-array', [run('Array')], [{ status: 500, json: [1, null, 'x', [2, 3]] }], dl)
    add('deepl-status-number', [run('Number')], [{ status: 400, json: 42.5 }], dl)
    add('deepl-status-throw-mode', [thrown('Denied')], [{ status: 403, json: { message: 'Forbidden' } }], dl)
    add('deepl-not-json', [run('Garbage', { engine: 'ERR::DeepL API Error' })], [{ text: 'oops' }], dl)
    add('deepl-not-json-throw-mode', [thrown('Garbage', { engine: 'ERR::DeepL API Error' })], [{ status: 502, text: '<html>bad</html>' }], dl)
    add('deepl-truncated-json', [run('Truncated', { engine: 'ERR::DeepL API Error' })], [{ text: '{"translations":[' }], dl)
    add('deepl-transport', [run('Offline', { engine: 'ERR::DeepL API Error' })], [fetchFailed], dl)
    add('deepl-key-inner-newline', [run('Newline key', { engine: 'ERR::DeepL API Error' })], [], { ...dl, deeplOptions: { key: 'syn\nthetic', freeApi: false } })
    add('deepl-key-above-latin1', [run('Wide key', { engine: 'ERR::DeepL API Error' })], [], { ...dl, deeplOptions: { key: 'synthetic키', freeApi: false } })
    add('deepl-missing-translations', [run('Empty', { engine: '' })], [{ json: {} }], dl)
    add('deepl-null-body', [run('Null', { engine: '' })], [{ json: null }], dl)
    add('deepl-text-number', [run('Number', { engine: '' })], [{ json: { translations: [{ text: 5 }] } }], dl)
    add('deepl-translations-string', [run('String', { engine: '' })], [{ json: { translations: 'ab' } }], dl)
    add('deepl-object-to-string-throws', [run('Object', { engine: '' })], [{ status: 500, json: { toString: 1 } }], dl)
    add('deepl-second-chunk-fails', [run('One\n\nTwo')], [deepl('하나'), { status: 429, json: { message: 'Too many requests' } }], dl)

    // DeepLX.
    add('deeplx-ok', [run('Fine')], [deeplx('좋아')], dlx)
    add('deeplx-status-object', [run('Down')], [{ status: 503, json: { code: 503, message: 'down' } }], dlx)
    add('deeplx-not-json', [run('Garbage', { engine: 'ERR::DeepLX API Error' })], [{ text: 'not json' }], dlx)
    add('deeplx-trailing-garbage', [run('Trailing', { engine: 'ERR::DeepLX API Error' })], [{ text: '{"data":"x"} x' }], dlx)
    add('deeplx-transport', [run('Offline', { engine: 'ERR::DeepLX API Error' })], [fetchFailed], dlx)
    add('deeplx-empty-url', [run('No url', { engine: 'ERR::DeepLX API Error' })], [], { ...dlx, deeplXOptions: { url: '', token: '' } })
    add('deeplx-relative-url', [thrown('Relative', { engine: 'ERR::DeepLX API Error' })], [], { ...dlx, deeplXOptions: { url: 'deeplx.example.test/api', token: '' } })
    add('deeplx-url-scheme', [run('Scheme', { engine: 'ERR::DeepLX API Error' })], [], { ...dlx, deeplXOptions: { url: 'localhost:1188', token: '' } })
    add('deeplx-url-credentials', [run('Credentials', { engine: 'ERR::DeepLX API Error' })], [], { ...dlx, deeplXOptions: { url: 'http://user:pass@localhost:1188', token: '' } })
    add('deeplx-url-port-out-of-range', [run('Port', { engine: 'ERR::DeepLX API Error' })], [], { ...dlx, deeplXOptions: { url: 'http://localhost:99999', token: '' } })
    add('deeplx-url-punycode-invalid', [run('Label', { engine: 'ERR::DeepLX API Error' })], [], { ...dlx, deeplXOptions: { url: 'http://xn--a.example.test', token: '' } })
    add('deeplx-url-host-space', [run('Space', { engine: 'ERR::DeepLX API Error' })], [], { ...dlx, deeplXOptions: { url: 'http://deeplx example.test:1188', token: '' } })
    add('deeplx-data-missing', [run('Missing', { engine: '' })], [{ json: { code: 200 } }], dlx)
    add('deeplx-null-body', [run('Null', { engine: '' })], [{ json: null }], dlx)
    add('deeplx-string-body', [run('String', { engine: '' })], [{ json: 'text' }], dlx)
    add('deeplx-cache-after-success', [run('Again'), run('Again')], [deeplx('다시')], dlx)
    write('responses', cases)
    return cases.length
}

console.log(`requests ${writeRequests()}, responses ${writeResponses()}`)
