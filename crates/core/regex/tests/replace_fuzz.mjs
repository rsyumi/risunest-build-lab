// Writes replacements as this JavaScript engine makes them, one case per line: pattern, flags, template, input, result (hex of UTF-16 units).
import { writeFileSync } from 'node:fs'

let seed = 20261228
const next = (n) => { seed = (Math.imul(seed, 1103515245) + 12345) >>> 0; return (seed >>> 8) % n }
const pick = (list) => list[next(list.length)]
const hex = (text) => { let out = ''; for (let i = 0; i < text.length; i++) out += text.charCodeAt(i).toString(16).padStart(4, '0'); return out || '-' }

const atoms = ['a', 'b', '.', '[ab]', '\\d', '\\w', '(a)', '(b)?', '(a|b)', '(?:ab)', '(?=a)', '(?<=a)', '(?!b)', '^', '$', '\\b', '(\\d+)', '([^a])', 'é', '\\s', '(?<n>a)', '(?<m>\\d)?', '()', '(a)|b', '\\n']
const tens = ['(a)', '(b)?', '(c)?', '(\\d)?', '()', '(.)?', '(a)?', '(b)?', '(é)?', '(x)?', '(a)?', '(\\d)?']
const quantifiers = ['', '', '', '*', '+', '?', '*?', '{1,2}']
const pattern = () => {
    const kind = next(12)
    if (kind === 0) return tens.slice(0, 1 + next(12)).join('')
    if (kind === 1) return ''
    if (kind === 2) return pick(['\ud83d\ude00', '\ud83d', '\ude00', '[\ud83d\ude00]', '\\u{1F600}', '\\ud83d', '\\p{L}', '.'])
    let out = ''
    for (let i = 1 + next(4); i > 0; i--) { const atom = pick(atoms); out += atom + (/^(\^|\$|\\b|\(\?<?[=!])/.test(atom) ? '' : pick(quantifiers)) }
    return out
}
const pieces = ['$', '$$', '$&', '$`', "$'", '$0', '$00', '$1', '$01', '$2', '$9', '$10', '$11', '$12', '$13', '$99', '$100', '$<n>', '$<m>', '$<x>', '$<>', '$<', '$<n', '>', 'a', 'xyz', '0', '1', ' ', '\n', '\ud83d\ude00', '\ud83d', '\ude00', 'é', '<b>', '$$$', '$\ud83d', '{{x}}']
const template = () => { let out = ''; for (let i = next(7); i > 0; i--) out += pick(pieces); return out }
const letters = ['a', 'b', 'a', 'b', 'A', 'é', '1', '2', '37', ' ', '\n', '\ud83d\ude00', '\ud83d', '\ude00', 'c', 'x']
const input = () => { let out = ''; for (let i = next(12); i > 0; i--) out += pick(letters); return out }
const flags = () => { let out = ''; for (const flag of ['d', 'g', 'i', 'm', 's', 'y']) if (next(flag === 'g' ? 2 : 5) === 0) out += flag; return out + pick(['', '', '', 'u', 'v']) }

const lines = []
let matched = 0
while (lines.length < 60000) {
    const [source, flag, out, text] = [pattern(), flags(), template(), input()]
    let result
    // An empty source reads as `(?:)`.
    try { result = text.replace(new RegExp(source, flag), out) } catch { continue }
    if (new RegExp(source, flag.replace('y', '')).test(text)) matched++
    lines.push([source, flag || '-', out, text, result].map((value, index) => index === 1 ? value : hex(value)).join(' '))
}
writeFileSync(process.argv[2], lines.join('\n'))
console.log(`${lines.length} cases, ${matched} with a match, node ${process.version}`)
