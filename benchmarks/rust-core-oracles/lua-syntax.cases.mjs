// Writes the synthetic cases of the Lua syntax check oracle (tests/fixtures/rust-core/lua/syntax.cases.json). Add
// cases here, run `node benchmarks/rust-core-oracles/lua-syntax.cases.mjs`, then regenerate the expected file with
// RUST_CORE_ORACLE_WRITE=1.
import { writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const BS = String.fromCharCode(92)
const lines = (count, line) => Array.from({ length: count }, (_, index) => line(index)).join('\n')
/** A source written as its UTF-16 units, for text a JSON string cannot hold well-formed. */
const units = (...parts) => ({ u: parts.flatMap(part => typeof part === 'number' ? [part] : [...part].flatMap(char => char.split('').map(unit => unit.charCodeAt(0)))) })

const cases = []
const add = (id, source) => cases.push({ id, source })
/** Records the deepest nesting of `open` and `close` the compiler takes, and what it says about the next one. */
const depth = (id, open, core, close, from = 150) => cases.push({ id, nest: { from, to: 260, open, core, close } })

add('empty', '')
add('assignment', 'a = 1')
add('endless-loop', 'while true do end')
add('attributes', 'local x <const> = 1\nlocal y <close> = nil\nreturn x')
add('return-ends-script', 'return 1')

add('unexpected-symbol', 'a = 1\nb = 2\nx = = 1')
add('unexpected-word', 'x = 1 y')
add('after-return', 'return 1\nx = 2')
add('unfinished-string', 'a = 1\nx = "abc\nb = 2')
add('unfinished-string-at-end', 'x = "abc')
add('unfinished-comment', 'a = 1\r\n--[[ abc\r\nb = 2')
add('unfinished-comment-level', '--[==[ abc ]=]\n')
add('unfinished-long-string', 'a = 1\n\rx = [[ abc')
add('invalid-long-string', 'x = [==a')
add('missing-end', 'function f()\n    return 1')
add('missing-end-after-newline', 'function f()\n')
add('missing-end-cr', 'if a then\r  b()\r')
add('missing-end-lfcr', 'if a then\n\r  b()\n\r')
add('missing-end-blank-lines', 'if a then\n\n\r\r\n')
add('missing-until', 'repeat\nx = 1')
add('missing-parenthesis', 'x = (1\n+ 2')
add('missing-brace', 'x = {1,\n2')
add('extra-end', 'x = 1\nend')
add('two-extra-ends', 'end end')
add('extra-brace', '}')
add('closes-a-long-bracket', ']]')
add('break-outside-loop', 'x = 1\nbreak')
add('break-in-nested-function', 'while true do\n  f(function() break end)\nend')
add('goto-without-label', 'goto nowhere\nx = 1')
add('goto-into-scope', 'goto skip\rlocal x = 1\r::skip::\rx = 2')
add('label-twice', '::a::\n::a::')
add('assign-constant', 'local x <const> = 1\nx = 2')
add('unknown-attribute', 'local x <other> = 1')
add('two-close-variables', 'local a <close>, b <close> = nil, nil')
add('vararg-outside', 'function f()\n  return ...\nend')
add('malformed-number', 'x = 1e')
add('malformed-hex-number', 'x = 0xg')
add('malformed-range', 'x = 3..2')
add('invalid-escape', `x = "a${BS}q"`)
add('decimal-escape-too-large', `x = "${BS}300"`)
add('hexadecimal-escape', `x = "${BS}xZZ"`)
add('utf8-escape-too-large', `x = "${BS}u{110000000}"`)
add('utf8-escape-brace', `x = "${BS}u{41"`)
add('too-many-locals-in-function', 'function f()\n' + lines(201, index => `    local v${index}`) + '\nend')
add('too-many-registers', 'f(' + Array.from({ length: 300 }, (_, index) => index).join(',') + ')')
add('too-many-upvalues', lines(2, half => 'do\n' + lines(150, index => `local u${half}_${index}`)) + '\nend end')
add('upvalue-limit', 'local function a()\n' + lines(150, index => `local a${index}`) + '\nreturn function()\n'
    + lines(150, index => `local b${index}`) + '\nreturn function()\nreturn ' + Array.from({ length: 150 }, (_, index) => `a${index}, b${index}`).join(', ')
    + '\nend end end')
for (const count of [1, 100, 150, 180, 190, 200]) add(`top-level-locals-${count}`, lines(count, index => `local v${index} = ${index}`))
for (let count = 191; count < 200; count++) add(`top-level-locals-${count}`, lines(count, index => `local v${index}`))

// Text a message quotes from the script. The check rewrites whatever looks like one of the compiler's own references.
for (const [name, text] of [
    ['position', '[string "..."]:300: x'],
    ['position-small', '[string "..."]:3: x'],
    ['position-padded', '[string "..."]:0300'],
    ['label', 'already defined on line 500'],
    ['label-large', 'already defined on line 9007199254740993'],
    ['label-huge', 'already defined on line 99999999999999999999999999'],
    ['label-non-ascii-digits', 'already defined on line \u0661\u0662\u0663\u0664'],
    ['break', 'break outside loop at line 500'],
    ['goto', '<goto skip> at line 500'],
    ['goto-literal', 'for <goto> at line 500'],
    ['goto-empty', '<goto > at line 500'],
    ['limit', '(limit is 5) in function at line 500'],
    ['long-string', 'unfinished long string (starting at line 500'],
    ['long-comment', 'unfinished long comment (starting at line 500'],
    ['close', " expected (to close 'end' at line 500"],
    ['close-empty', " expected (to close '' at line 500"],
    ['several', 'already defined on line 500 break outside loop at line 501 at line 502'],
    ['adjacent', 'already defined on line 500already defined on line 501'],
    ['no-digits', 'already defined on line x'],
]) add(`quoted-${name}`, `x = 1 [==[${text}]==]`)
add('quoted-across-lines', 'x = 1 [==[ expected (to close \'a\nb\' at line 500 <goto a\nb> at line 501]==]')
add('long-token', { repeat: [['x = 1 "', 1], ['abcdefghij', 700], ['"', 1]] })
add('long-non-ascii-token', { repeat: [['x = 1 "', 1], ['\uac00\ud83d\ude00', 300], ['"', 1]] })

add('nul-between-statements', 'a = 1\u0000b = 2')
add('nul-in-string', 'x = "a\u0000b"\ny = = 1')
add('nul-in-unfinished-string', 'x = "a\u0000b')
add('nul-in-comment', '-- a\u0000b\nx = 1')
add('control-character', 'x = \u0001')
add('delete-character', 'x = \u007f')
add('hash-line', '#!/usr/bin/lua\nx = 1')
add('byte-order-mark', '\ufeffx = 1')
add('binary-chunk', `\u001bLuaT\u0000\u0019\u0093\r\n\u001a\n`)
add('binary-signature-after-line', '\n\u001bLua')
add('korean-string', 'x = "\uac00\ub098\ub2e4"')
add('korean-name', '\ud55c\uae00 = 1')
add('korean-unfinished-string', 'x = "\uac00\ub098\ub2e4')
add('korean-token', 'x = 1 "\uac00\ub098\ub2e4"')
add('emoji-token', 'x = 1 "\ud83d\ude00"')
add('no-break-space', 'x\u00a0= 1')
add('line-separator', 'x = 1\u2028y = = 2')
add('isolated-lead-at-end', units('x = 1 "', 0xd83d))
add('isolated-lead-takes-the-quote', units('x = "', 0xd800, '"'))
add('isolated-trail', units('x = 1 "a', 0xdc00, 'b"'))
add('isolated-lead-takes-a-newline', units('x = 1 -- ', 0xd800, '\n= 2\n= 3'))

depth('nest-parentheses', '(', '1', ')')
depth('nest-tables', '{', '', '}')
depth('nest-unary', '- ', '1', '')
depth('nest-concat', 'a .. ', 'a', '')
depth('nest-calls', 'f(', '', ')')
depth('nest-functions', 'function() return ', '1', ' end', 1)
cases.push({ id: 'nest-blocks', nest: { from: 150, to: 260, open: 'do ', core: '', close: ' end', statement: true } })
cases.push({ id: 'nest-loops', nest: { from: 150, to: 260, open: 'while a do ', core: 'x = 1', close: ' end', statement: true } })
add('far-too-deep', { repeat: [['x = ', 1], ['(', 100_000]] })

add('longest', { repeat: [['--', 1], ['\ud83d\ude00', 499_999]] })
add('longest-three-byte', { repeat: [['--', 1], ['\uac00', 999_998]] })
add('longest-lines', { repeat: [['\n', 999_999], ['=', 1]] })
add('many-functions', { repeat: [['f(function() end)\n', 40_000]] })

const ids = new Set()
for (const { id } of cases) { if (ids.has(id)) throw new Error(`duplicate ${id}`); ids.add(id) }
const text = `{"schema": 1, "cases": [\n${cases.map(entry => JSON.stringify(entry)).join(',\n')}\n]}\n`
if (text.includes('\r')) throw new Error('CR in cases')
writeFileSync(fileURLToPath(new URL('../../tests/fixtures/rust-core/lua/syntax.cases.json', import.meta.url)), text)
console.log('syntax', cases.length)
