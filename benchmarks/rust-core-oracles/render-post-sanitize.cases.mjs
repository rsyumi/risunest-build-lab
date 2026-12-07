// Writes the synthetic case file of the post-sanitize oracle (tests/fixtures/rust-core/render/post-sanitize.cases.json).
// Add cases here, run `node benchmarks/rust-core-oracles/render-post-sanitize.cases.mjs`, then regenerate the expected
// file with RUST_CORE_ORACLE_WRITE=1.
//
// Every case has an `id` and a `kind`:
// - `style`: `trimMarkdown('<p>x</p><risu-style>PAYLOAD</risu-style><p>y</p>', { returnCSSError })` with the payload the
//   app's `Buffer` polyfill encodes from `css` (or `payload` as given). `returnCSSError` defaults to true. Each `css` is
//   unique, so the scoped style cache never answers.
// - `hints`: `applyAssetImageHints` of a fresh registry that remembered `images`, over one `<img>` per entry of `probes`
//   (its `src`), with `CSS.supports` answering `reservation`. An image's `width` or `height` given as a string is that
//   `Number(...)`, absent is undefined.
import { mkdirSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'

const dir = fileURLToPath(new URL('../../tests/fixtures/rust-core/render/', import.meta.url))
mkdirSync(dir, { recursive: true })

const str = (value) => value.isWellFormed() ? value : { u: [...Array(value.length).keys()].map(i => value.charCodeAt(i)) }
const cases = []
const ids = new Set()
const texts = new Set()
function c(id, kind, fields = {}) {
    if (ids.has(id)) throw new Error(`duplicate ${id}`)
    ids.add(id)
    cases.push({ id, kind, ...fields })
}
function style(id, css, fields = {}) {
    if (texts.has(css)) throw new Error(`repeated css in ${id}`)
    texts.add(css)
    c(id, 'style', { css: str(css), ...fields })
}

// --- selectors ---
const selectors = {
    'class': '.a', 'type': 'div', 'list': '.a, .b,.c', 'child': '.a > .b', 'child-tight': '.a>.b', 'siblings': '.a + .b ~ .c',
    'descendant-spaces': '.a    .b', 'descendant-newline': '.a\n.b', 'descendant-tab': '.a\t\t.b', 'compound': 'div.a.b#c[d]',
    'id': '#main', 'universal': '*', 'universal-class': '*.a', 'namespace': 'svg|a', 'namespace-any': '*|*', 'namespace-none': '|a',
    'namespace-class': 'ns|*.a', 'root': ':root', 'html': 'html', 'body': 'body', 'html-body': 'html body .a', 'root-class': ':root.dark .a',
    'prefixed': '.x-risu-a', 'prefixed-case': '.X-RISU-a', 'prefixed-partial': '.x-risu', 'upper': '.A.Bb', 'digits': '.a1-2_3',
    'hover': 'a:hover', 'before': 'a::before', 'legacy-before': 'a:before', 'not-list': '.a:not(.b, .c)', 'nth': 'li:nth-child(2n+1)',
    'nth-spaces': 'li:nth-child( 2n + 1 of .b )', 'nth-of-type': 'p:nth-of-type(odd)', 'is': ':is(.a .b, #c)', 'where': ':where(.a, .b) .c',
    'has': '.a:has(> .b)', 'has-sibling': '.a:has(+ .b, ~ .c)', 'host': ':host(.a)', 'host-context': ':host-context(.dark) .a',
    'slotted': '::slotted(.a)', 'part': '::part(label)', 'lang': ':lang("en")', 'not-attr': 'a:not([href^="http"])',
    'nested-not': '.a:not(.b:not(.c))', 'dir': ':dir(rtl)', 'pseudo-upper': 'A:HOVER', 'pseudo-element-arg': '::highlight(x)',
    'attr': '[data-x]', 'attr-quoted': '[data-x="a b"]', 'attr-single': "[data-x='y']", 'attr-insensitive': "[data-x='y' i]",
    'attr-sensitive': '[data-x=y s]', 'attr-insensitive-upper': '[data-x="y" I]', 'attr-unquoted-i': '[data-x=y i]',
    'attr-ops': '[a~="1"][b|="2"][c^="3"][d$="4"][e*="5"]', 'attr-spaces': '[ data-x = "y" ]', 'attr-ns': '[ns|attr]',
    'attr-ns-any': '[*|attr]', 'attr-ns-empty': '[|attr]', 'attr-escaped-quote': '[x="a\\"b"]', 'attr-escaped-value': '[x=a\\ b]',
    'attr-escaped-name': '[data-\\31 x="1"]', 'attr-class-value': '[class~="a"]', 'attr-spaced-i': '[x="y"  i ]',
    'escape-digit': '.\\31 23', 'escape-colon': '.a\\:b', 'escape-space': '.a\\ b', 'escape-hex-emoji': '.\\1F600', 'escape-at': '.\\@x',
    'escape-slash': '.w-1\\/2', 'escape-dot': '.a\\.b', 'escape-trailing-hex': '.\\66 oo', 'escape-null': '.\\0 a',
    'unicode': '.한글', 'emoji': '.😀', 'nbsp-class': '.a b', 'nesting-top': '& .a', 'nesting-compound': '&.a',
    'keyframe-percent': '10%', 'string-selector': '"a"', 'deep-combinator': '.a /deep/ .b', 'named-combinator-upper': '.a /DEEP/ .b',
    'triple-child': '.a >>> .b', 'column-combinator': '.a || .b', 'interpolation': '.a-#{x}', 'double-colon-class': '.a::after .b',
    'leading-combinator': '> .a', 'trailing-combinator': '.a >', 'parens-in-pseudo-string': ':not(":)")', 'many-classes': '.a.b.c.d.e.f',
}
for (const [name, selector] of Object.entries(selectors)) style(`selector-${name}`, `${selector}{color:red}`)
const moreSelectors = {
    'digit-start': '.1a', 'dash-start': '.-a', 'double-dash': '.--a', 'dash-digit': '.-1a', 'underscore': '._a', 'escaped-dash': '.\\-',
    'escaped-digit-only': '.\\31', 'escaped-hex-dash': '.\\2d x', 'escaped-surrogate': '.\\D800', 'escaped-out-of-range': '.\\110000',
    'escaped-backslash': '.a\\\\', 'escaped-newline-class': '.a\\\nb', 'control-class': '.a\u0001b', 'del-class': '.a\u007fb',
    'nested-parens': ':not(:is(.a, (.b)))', 'attr-comment-start': '[x="/*"] .a', 'attr-bracket-in-quotes': '[x="]"]', 'attr-pipe-op': '[ns|x|=y]',
    'attr-spaced-pipe-op': '[x |= y]', 'attr-two-flags': '[x=y i s]', 'attr-newline': '[x=\n"y"]', 'attr-value-dollar': '[x=y$]',
    'attr-star-namespace': '[*|x=y]', 'attr-namespace-value': '[ns|x="y"]', 'has-bare-combinator': ':has(>)', 'universal-namespace-alone': '*|',
    'namespace-alone': 'ns|', 'form-feed': '.a\f.b', 'carriage-return': '.a\r.b', 'ideographic-space': '.a　.b', 'leading-nbsp': ' .a',
    'pseudo-class-arg-class': ':host(.a.b) .c', 'pseudo-string-arg': ':contains("x .y")', 'pseudo-element-class': '.a::before.b',
}
for (const [name, selector] of Object.entries(moreSelectors)) style(`selector-more-${name}`, `${selector}{margin:0}`)
// Attribute selectors whose next token postcss-selector-parser reads without checking it is there.
for (const [name, selector] of Object.entries({ star: '[x*]', caret: '[x^]', tilde: '[x~]', pipe: '[x|]', dollar: '[x$]', 'value-star': '[x=a*b]' })) {
    style(`selector-engine-${name}`, `.e${selector}{padding:0}`)
}
style('selector-empty-rule', '.empty{}')
style('selector-empty-pieces', '.a,,.b{x:1}')
style('selector-leading-comma', ',.a{x:1}')
style('selector-trailing-comma', '.a,{x:1}')
style('selector-comment-inside', '.a/* c */.b{x:1}')
style('selector-comment-between', '.a, /* c */ .b{x:1}')
style('selector-brace-in-attr', '[x="{"]{a:b}')
style('selector-brace-in-parens', ':not([x="}"]){a:b}')
style('selector-pseudo-nesting', `.a${':not('.repeat(40)}.b${')'.repeat(40)}{x:1}`)
// postcss-selector-parser's own nesting limit (`util/maxNestingDepth.js`).
for (const depth of [127, 128, 129, 254, 255, 256, 257, 400]) style(`selector-depth-${depth}`, `.d${':is('.repeat(depth)}.e${')'.repeat(depth)}{x:${depth}}`)
style('selector-depth-plain-parens', `.d:not(${'('.repeat(300)}${')'.repeat(300)}){x:1}`)
// Namespace chains, which postcss-selector-parser follows with one call per `|`.
for (const pipes of [3, 1000]) {
    style(`selector-namespace-chain-${pipes}`, `${'a|'.repeat(pipes)}a{x:1}`)
    style(`selector-universal-chain-${pipes}`, `${'*|'.repeat(pipes)}*{x:1}`)
}
// Selectors that open with a comment, which css-tools leaves when removing one comment joins `/` to the next `*`.
style('selector-comment-led', '//*x*/*c*/ a b{x:1}')
style('selector-comment-led-compound', '//*x*/*c*/a b{x:1}')
style('selector-comment-led-two', '//*x*/*c*/ //*y*/*d*/ a b{x:1}')
style('selector-comment-led-pseudo', 'a:is(//*x*/*c*/b ,c){x:1}')
// A parenthesis that ends the selector, left behind when the comment css-tools removes held its `)`.
style('selector-engine-open-paren', '.e:is(/*)*/{padding:0}')
style('selector-engine-open-paren-alone', '(/*)*/{padding:0}')

// --- selector errors ---
const selectorErrors = {
    'double-dot': '.a..b', 'bare-dot': '.', 'bare-hash': '#', 'unclosed-attr': '.a[x', 'pseudo-without-name': '.a:', 'double-combinator': '.a > > .b',
    'attr-only-operator': '[=x]', 'attr-two-operators': '[x==y]', 'attr-string-name': '["x"]', 'attr-missing-value': '[x=]',
    'misplaced-paren': '.a)', 'empty-parens': ':where()', 'unclosed-quote': '[x="y]', 'semicolon': '.a;b', 'pipe-alone': '|',
    'bang': '.a!b', 'percent-word': '.a%', 'dollar': '$a',
}
for (const [name, selector] of Object.entries(selectorErrors)) style(`selector-error-${name}`, `${selector}{color:blue}`)
style('selector-error-after-valid', '.ok{x:1}.a..b{x:2}')
style('selector-error-empty-rule', '.a..c{}')
style('selector-error-unclosed-paren', '.a:not(.b{x:1}')
style('selector-error-unclosed-quote-brace', '.a"{x:1}')
style('selector-error-escaped-brace', '.a\\{x:1}')

// --- nesting inside rules, which decodeStyleRule leaves unscoped ---
style('nested-rule', '.a{color:red; .b{color:blue}}')
style('nested-ampersand', '.a{&:hover{x:1}}')
style('nested-relative', '.a{ > .b {x:1}}')
style('nested-media', '.a{@media (min-width:1px){color:red}}')
style('nested-deep', '.a{.b{.c{.d{x:1}}}}')
style('nested-declaration-after', '.a{.b{x:1} y:2;}')

// --- at-rules ---
style('media', '@media (max-width:600px){.a{x:1}}')
style('media-list', '@media screen and (min-width:1px){.a,.b{x:1} div > p{y:2}}')
style('media-no-space', '@media{.a{x:1}}')
style('media-two-spaces', '@media  {.a{x:1}}')
style('media-glued', '@mediaprint{.a{x:1}}')
style('media-nested', '@media print{@media (color){.a{x:1}}}')
style('media-declarations', '@media print{color:red;.a{x:1}}')
style('media-import-data', '@media print{@import data:text/css,x;}')
style('media-unclosed', '@media print{.a{x:1}')
style('media-missing-brace', '@media print')
style('supports', '@supports (display:grid){.a{x:1}}')
style('supports-nested', '@supports not (x:y){@media print{.a{x:1}}}')
style('container', '@container sidebar (min-width: 400px){.a{x:1}}')
style('layer-block', '@layer base{.a{x:1}}')
style('layer-statement', '@layer a, b;.c{x:1}')
style('layer-anonymous', '@layer {.a{x:1}}')
style('layer-empty-block', '@layer x{}')
style('keyframes', '@keyframes spin{from{transform:rotate(0)}to{transform:rotate(360deg)}}')
style('keyframes-vendor', '@-webkit-keyframes x{0%{a:b}50.5%{a:c}.5%,100%{}}')
style('keyframes-upper-from', '@keyframes x{FROM{a:b}}')
style('keyframes-missing-name', '@keyframes {}')
style('keyframes-missing-brace', '@keyframes x')
style('keyframes-keyframes', '@keyframeskeyframes x{to{a:b}}')
style('keyframes-comment', '@keyframes y{/* c */from{a:b}/* d */to{a:c}}')
style('keyframes-bad-step', '@keyframes z{from a:b}')
style('font-face', '@font-face{font-family:"X";src:url(a.woff2) format("woff2")}')
style('font-face-glued', '@font-facex{a:b}')
style('import-url', '@import url("a.css");.a{x:1}')
style('import-data', '@import data:,x;')
style('import-data-quoted', '@import "data:text/css,x";')
style('import-no-semicolon', '@import url(x) screen')
style('import-quoted-semicolon', '@import "a;b";')
style('import-escaped-quote', `@import 'a\\'b';`)
style('import-unclosed-quote', '@import "abc')
style('import-colons', '@import a:b::c;')
style('import-empty', '@import ;')
style('import-space-only', '@import ')
style('charset', '@charset "utf-8";')
style('namespace', '@namespace svg url(http://www.w3.org/2000/svg);')
style('page', '@page :first{margin:1in}')
style('page-margin-box', '@page{margin:0; @top-left{content:"x"} @bottom-right-corner{a:b}}')
style('page-no-selector', '@page {a:b}')
style('margin-box-top', '@top-center{a:b}')
style('margin-box-unknown', '@top-left-cornerx{a:b}')
style('document', '@document url-prefix(){.a{x:1}}')
style('document-vendor', '@-moz-document url-prefix(){.a{x:1}}')
style('host', '@host{.a{x:1}}')
style('starting-style', '@starting-style{.a{opacity:0}}')
style('property', "@property --x{syntax:'<length>';inherits:false;initial-value:0px}")
style('counter-style', '@counter-style thumbs{system:cyclic;symbols:"👍";suffix:" "}')
style('font-feature-values', '@font-feature-values Font One{@styleset{nice-style:12}}')
style('font-feature-values-two-spaces', '@font-feature-values  {a:b}')
style('scope', '@scope (.card) to (.content){img{x:1}}')
style('scope-empty', '@scope{.a{x:1}}')
style('view-transition', '@view-transition{navigation:auto}')
style('position-try', '@position-try --foo{top:anchor(bottom)}')
style('custom-media', '@custom-media --small (max-width:30em);.a{x:1}')
style('custom-media-incomplete', '@custom-media --small;')
style('generic-statement', '@unknown foo bar;')
style('generic-block', '@unknown{.a{x:1}}')
style('generic-prelude-block', '@whatever (x) { .a{y:1} }')
style('generic-unclosed', '@whatever x{.a{y:1}')
style('at-alone', '@{x}')
style('at-space', '@ media{}')
style('media-newline-brace', '@media print\n{.a{x:1}}')
style('import-lone-quote', '@import "')
style('import-two-strings', '@import "a" "b";')
style('import-escaped-end', "@import 'a\\';")
style('import-trailing-rule', '@import url(a) ;  .b{x:1}')
style('import-backslash-end', '@import a\\')
style('import-colon-only', '@import :;')
style('import-in-rule', '.a{@import data:x;}')
style('import-in-layer', '@layer l{@import data:y;}')
style('namespace-no-semicolon', '@namespace svg')
style('charset-in-media', '@media print{@charset "x";}')
style('decl-backslash-prop', '.a{\\x:1}')
style('decl-nested-quotes', `.a{x:f(g("(", ')'))}`)
style('comment-between-rules', '.a{x:1}  /* c */  .b{y:2}')
style('keyframes-mixed', '@keyframes k{10.5%,from{a:b}}')
style('keyframes-unterminated', '@keyframes u{0%{a:b}')
style('rule-in-keyframes-step', '@keyframes v{to{.a{b:c}}}')
style('supports-in-rule', '.a{@supports (x:y){.b{c:d}}}')
style('host-nested-rule', '@host{.a{.b{c:d}}}')
style('document-nested-import', '@document x{@import data:z;}')
style('page-error', '@page x{a}')
style('font-face-error', '@font-face{a}')

// --- comments ---
style('comments-top', '/* c */.a{x:1}/* d */')
style('comment-in-value', '.a{color:/* c */red}')
style('comment-in-block', '.a{/* c */color:red;/* d */}')
style('comment-in-property', '.a{co/* c */lor:red}')
style('comment-unterminated', '.a{x:1}/* open')
style('comment-only-unterminated', '/* unterminated')
style('comment-brace-inside', '.a /* { */ {x:1}')
style('comment-star-slash', '/*/ x */.a{x:1}')

// --- declarations and values ---
style('decl-star-hack', '.a{*zoom:1;_x:2;#y:3}')
style('decl-bracket-prop', '.a{grid-area[x]:1}')
style('decl-important', '.a{color:red!important}')
style('decl-semicolons', '.a{x:1;;;y:2}')
style('decl-spaces', '.a{ x : 1 ; }')
style('decl-empty-value', '.a{x:}')
style('decl-js-spaces', '.a{\u000bx: 1　;﻿y:2 }')
style('decl-custom-block', '.a{--custom: { a:b }}')
style('decl-string-brace', '.a{content:"}"}')
style('decl-url-semicolon', '.a{background:url(data:image/png;base64,xx)}')
style('decl-escaped-quote', '.a{x:"\\"}"}')
style('decl-unclosed-paren', '.a{x:(}')
style('decl-missing-colon', '.a{color}')
style('decl-colon-first', '.a{:red}')
style('decl-unterminated', '.a{color:red')
style('decl-unterminated-semicolon', '.a{color:red;')
style('decl-unicode', '.a::before{content:"한글 😀"}')
style('decl-close-style', '.a::after{content:"</style><b>"}')
style('escapes-9999', `.a{x:${'"q"'.repeat(9999)}}`)
style('escapes-10000', `.a{x:${'"q"'.repeat(10000)}}`)
style('escapes-backslashes', `.a{x:${'\\a'.repeat(10001)}}`)

// --- whole sheets and malformed input ---
style('empty', '')
style('whitespace', ' \n\t ')
style('stray-close', '.a{}}.b{x:1}')
style('leading-close', '}.a{x:1}')
style('no-brace', '.a')
style('brace-first', '{x:1}')
style('trailing-garbage', '.a{x:1}garbage')
style('position-lines', '.a{\n  color:red;\n  bad\n}')
style('position-crlf', '.a{\r\n  color:red;\r\n  bad\r\n}')
style('position-line-separator', '.a{ color:red; bad}')
style('position-astral', '.😀{bad}')
style('deep-media', `${'@media print{'.repeat(100)}.a{x:1}${'}'.repeat(100)}`)
style('many-rules', Array.from({ length: 50 }, (_, i) => `.r${i} .s${i}>p{x:${i}}`).join('\n'))

// --- CBS-looking text ---
style('cbs-spaced-braces', '.a{content:"{ {x} }"}')
style('cbs-empty-braces', '.b::after{content:"{}"}')
style('cbs-angle-word', '.c{x:"<users>"}')
style('cbs-hash-brace', '.d{x:"#{"}')
style('cbs-syntax-char', '.e::after{content:"{{char}}"}')
style('cbs-syntax-hash', '.f{x:"{#if}"}')

// --- returnCSSError off ---
style('quiet-error', '.q{color', { returnCSSError: false })
style('quiet-selector-error', '.q[r{x:1}', { returnCSSError: false })
style('quiet-success', '.q{x:1}', { returnCSSError: false })

// --- payloads that are not plain hex ---
style('payload-upper', '.u{x:1}', { payload: Buffer.from('.u{x:1}').toString('hex').toUpperCase() })
style('payload-odd', '.o{x:1}', { payload: `${Buffer.from('.o{x:1}').toString('hex')}7` })
style('payload-invalid-utf8', '.v{content:"�"}', { payload: '2e767b636f6e74656e743a2280227d' })

// --- asset image hints ---
const img = (url, width, height, extra = {}) => ({ url, contentHash: `h-${url}`, mime: 'image/png', name: `n-${url}`, size: 10, width, height, ...extra })
const hints = (id, images, probes, reservation = true) => c(id, 'hints', { images: images.map(entry => ({ ...entry, url: str(entry.url) })), probes: probes.map(str), reservation })
hints('hints-basic', [img('blob:a', 640, 480)], ['blob:a'])
hints('hints-no-reservation', [img('blob:a', 640, 480)], ['blob:a'], false)
hints('hints-unmatched', [img('blob:a', 640, 480)], ['blob:b', 'blob:a?x'])
hints('hints-no-dimensions', [img('blob:a', undefined, undefined)], ['blob:a'])
hints('hints-width-only', [img('blob:a', 100, undefined)], ['blob:a'])
hints('hints-zero', [img('blob:a', 0, 10)], ['blob:a'])
hints('hints-negative', [img('blob:a', -1, 10)], ['blob:a'])
hints('hints-fraction', [img('blob:a', 10.5, 10)], ['blob:a'])
hints('hints-max', [img('blob:a', 4294967295, 1)], ['blob:a'])
hints('hints-above-max', [img('blob:a', 4294967296, 1)], ['blob:a'])
hints('hints-nan', [img('blob:a', 'NaN', 1)], ['blob:a'])
hints('hints-infinity', [img('blob:a', 'Infinity', 1)], ['blob:a'])
hints('hints-minus-zero', [img('blob:a', '-0', 1)], ['blob:a'])
hints('hints-exponent', [img('blob:a', 1e9, 2e3)], ['blob:a'])
hints('hints-one', [img('blob:a', 1, 1)], ['blob:a'], false)
hints('hints-duplicate-last-wins', [img('blob:a', 1, 1), img('blob:b', 2, 2), img('blob:a', 3, 3, { contentHash: 'second' })], ['blob:b', 'blob:a'])
hints('hints-duplicate-invalid-last', [img('blob:a', 5, 5), img('blob:a', undefined, 5, { contentHash: 'later' })], ['blob:a'])
hints('hints-repeated-probe', [img('blob:a', 7, 8)], ['blob:a', 'blob:a', 'blob:c', 'blob:a'])
hints('hints-several', [img('blob:a', 1, 2), img('blob:b', undefined, undefined), img('blob:c', 3, 4)], ['blob:c', 'blob:b', 'blob:a'])
hints('hints-several-no-reservation', [img('blob:a', 1, 2), img('blob:b', 5, 6)], ['blob:b', 'blob:a'], false)
hints('hints-empty-url', [img('', 9, 9)], ['', 'blob:a'])
hints('hints-special-url', [img('blob:a b&c"d<e>', 12, 34)], ['blob:a b&c"d<e>', 'blob:a b&amp;c"d<e>'])
hints('hints-unicode-url', [img('blob:한글/😀', 5, 6)], ['blob:한글/😀'])
hints('hints-case-sensitive', [img('blob:A', 5, 6)], ['blob:a', 'blob:A'])
hints('hints-whitespace-url', [img(' blob:a ', 5, 6)], ['blob:a', ' blob:a '])
hints('hints-http', [img('http://127.0.0.1:1/0123456789abcdef0123456789abcdef/aa', 300, 200)], ['http://127.0.0.1:1/0123456789abcdef0123456789abcdef/aa'])
hints('hints-hash-text', [img('blob:h', 2, 3, { contentHash: 'a'.repeat(64) })], ['blob:h'])
hints('hints-metadata', [img('blob:m', 4, 5, { mime: 'image/webp', name: 'pic.webp', size: 123456 })], ['blob:m'])
hints('hints-none', [], ['blob:a'])
hints('hints-no-probes', [img('blob:a', 1, 1)], [])
hints('hints-many', Array.from({ length: 40 }, (_, i) => img(`blob:${i}`, i, i + 1)), Array.from({ length: 40 }, (_, i) => `blob:${39 - i}`))
hints('hints-lone-surrogate-url', [img('blob:\ud800x', 5, 6, { contentHash: 'lone', name: 'lone' })], ['blob:\ud800x'])

writeFileSync(join(dir, 'post-sanitize.cases.json'), `{"schema": 1, "cases": [\n${cases.map(entry => JSON.stringify(entry)).join(',\n')}\n]}\n`)
console.log('post-sanitize', cases.length, 'style', cases.filter(entry => entry.kind === 'style').length, 'hints', cases.filter(entry => entry.kind === 'hints').length)
