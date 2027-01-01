// node gen.mjs texts <out>            writes the text sets
// node gen.mjs gen <texts> <out> <seed> <count> [focus]
// node gen.mjs detail <texts> <line file>  -> V8 rows
import fs from 'node:fs'
import vm from 'node:vm'
const [,, mode, ...args] = process.argv
function rng(seed) { let s = BigInt(seed) * 0x9e3779b97f4a7c15n & 0xffffffffffffffffn
  s = (s ^ (s >> 30n)) * 0xbf58476d1ce4e5b9n & 0xffffffffffffffffn; s = (s ^ (s >> 29n)) * 0x94d049bb133111ebn & 0xffffffffffffffffn; s ^= s >> 32n
  const next = () => { s = (s + 0x9e3779b97f4a7c15n) & 0xffffffffffffffffn; let z = s; z = (z ^ (z >> 30n)) * 0xbf58476d1ce4e5b9n & 0xffffffffffffffffn; z = (z ^ (z >> 27n)) * 0x94d049bb133111ebn & 0xffffffffffffffffn; return Number((z ^ (z >> 31n)) >> 12n) }
  return n => next() % n }
const alphabets = [['a','b'],['a','b','c'],['a','A','b'],['\ud83d','\ude00','a'],['s','\u017f','S','k','\u212a'],['a','\n',' '],['i','I','\u0130','\u0131'],['a','b','\ud83d\ude00'],['\u03c3','\u03c2','\u03a3','a'],['\u00df','\u1e9e','s','\u017f'],['\u00e5','\u00c5','\u212b','k','\u212a'],['\u0390','\u1fd3','\ufb05','\ufb06'],['\ud801\udc00','\ud801\udc28','a','\ud801'],['\u03b8','\u03d1','\u03f4','\u0398'],['\u00b5','\u03bc','\u039c','1']]
const depth = [6,4,4,5,3,4,3,4,3,3,3,3,3,3,3]
const str = units => { let r = ''; for (const u of units) r += String.fromCharCode(u); return r }
const unitsOf = s => Array.from({ length: s.length }, (_, i) => s.charCodeAt(i))
if (mode === 'texts') {
  const r = rng(99)
  const sets = alphabets.map((alphabet, at) => {
    let level = [''], all = ['']
    for (let d = 0; d < depth[at]; d++) { level = level.flatMap(t => alphabet.map(c => t + c)); all.push(...level) }
    for (let k = 0; k < 14; k++) { let t = ''; const n = 7 + r(14); while (t.length < n) { const c = alphabet[r(alphabet.length)]; t += c.repeat(1 + r(3)) } all.push(t) }
    return all.map(unitsOf)
  })
  fs.writeFileSync(args[0], JSON.stringify(sets))
} else if (mode === 'gen' || mode === 'detail') {
  const sets = JSON.parse(fs.readFileSync(args[0], 'utf8')).map(set => set.map(str))
  const inside = (t, i) => i > 0 && i < t.length && (t.charCodeAt(i - 1) & 0xfc00) === 0xd800 && (t.charCodeAt(i) & 0xfc00) === 0xdc00
  if (mode === 'detail') {
    for (const line of fs.readFileSync(args[1], 'utf8').split('\n').filter(Boolean)) {
      const [,, set, flags, pattern] = line.split('\t')
      const re = new RegExp(str(pattern.split(',').map(Number)), flags + 'dg'), unicode = /[uv]/.test(flags)
      sets[set].forEach((text, at) => { for (let i = 0; i <= text.length; i++) { if (unicode && inside(text, i)) continue; re.lastIndex = i; const m = re.exec(text); console.log(`${at}\t${i}\t${m && JSON.stringify(Array.from(m.indices, x => x ?? null))}`) } })
      console.log('END')
    }
  } else {
    const [out, seed, count, focus] = [args[1], Number(args[2]), Number(args[3]), args[4]]
    const r = rng(seed), one = n => r(n) === 0, pick = list => list[r(list.length)]
    const quants = ['*','+','?','*','+','{2}','{2,}','{1,2}','{0,2}','{2,3}','{3,}','{1,3}','{3}','{0,1}','{6,}','{2,4}']
    const looks = ['(?=','(?!','(?<=','(?<!']
    let groups, alphabet
    const esc = c => c === '\n' ? '\\n' : [...c].map(x => x.length === 2 ? x : /[a-zA-Z ]/.test(x) ? x : x).join('')
    const atom = () => {
      const c = () => esc(pick(alphabet))
      if (focus === 'refs' && one(4)) return '\u0001'
      if (focus && one(5)) return pick([c() + c(), wrap(c() + c() + '|' + c()), wrap(c() + '|' + c() + c()), wrap(c() + '|')])
      const k = r(26)
      if (k < 11) return c()
      if (k < 13) return '.'
      if (k < 14) return '[^]'
      if (k < 16) return `[^${c()}]`
      if (k < 18) return `[${c()}${c()}]`
      if (k < 19) return pick(['\\w','\\W','\\s'])
      if (k < 20) return pick(['^','$','\\b','\\B'])
      if (k < 21) return ''
      if (k < 22) return c() + c()
      return '\u0001'
    }
    const quant = () => pick(quants) + (one(3) ? '?' : '')
    const wrap = s => `(?:${s})`
    const gen = size => {
      if (size <= 1) return one(4) ? { s: simple(atom()) } : { s: atom() }
      const k = r(focus === 'loops' ? 14 : 20)
      if (k < 5) { const cut = 1 + r(size - 1); return { s: gen(cut).s + gen(size - cut).s } }
      if (k < 8) { const cut = 1 + r(size - 1); return { s: wrap(gen(cut).s + '|' + gen(size - cut).s) } }
      if (k < 11) return { s: wrap(gen(size - 1).s) + quant() }
      if (k < 14) { groups++; return { s: `\u0002${gen(size - 1).s})` + quant() } }
      if (k < 16) { groups++; return { s: `\u0002${gen(size - 1).s})` } }
      return { s: pick(looks) + gen(size - 1).s + ')' }
    }
    const ch = () => { const c = pick(alphabet); return c === '\n' ? '\\n' : one(6) ? pick(['z', '1', 'b']) : c }
    const cls = () => pick([() => `[${ch()}${ch()}]`, () => `[^${ch()}]`, () => '.', () => '[^]', () => '\\w', () => '\\W', () => '\\d', () => '\\D', () => `[${ch()}\\d]`, () => `[a-${pick(['c', 'z', '\u00ff', '\u2fff'])}]`, () => '[\u0370-\u03ff]', () => '[\ud83d-\ude00]', () => V ? pick(['[\\p{L}--[a-z]]', '[\\w&&[^a]]', '\\p{Lu}', '\\P{Ll}']) : U ? pick(['\\p{L}', '\\p{Lu}', '\\P{Ll}', '\\p{ASCII}']) : '\\s'])()
    const item = d => { const k = r(22)
      if (k < 5) return ch() + (one(2) ? ch() : '')
      if (k < 8) return cls()
      if (k < 10) return ch() + pick(['*', '+', '?', '{2}', '*?', '{0}', '{1,2}']) + (one(3) ? '' : ch())
      if (k < 11) return cls() + pick(['*', '+', '?', '*?']) + (one(3) ? '' : ch())
      if (k < 12) return ''
      if (k < 14) return pick(['^', '$', '\\b', '\\B']) + (one(3) ? '' : ch())
      if (k < 16 && d) return pick(looks) + list(d - 1) + ')' + (one(4) ? '' : ch())
      if (k < 18 && d) return wrap(list(d - 1)) + pick(['', '*', '+', '?', '{2}', '{0,2}', '+?']) + (one(2) ? '' : ch())
      if (k < 20 && d) { groups++; return `\u0002${list(d - 1)})` + pick(['', '', '*', '?']) }
      if (k < 21) return '\u0001' + (one(2) ? ch() : '')
      if (V) return `[\\q{${ch()}${ch()}|${ch()}|${ch()}${ch()}${ch()}}${one(2) ? ch() : ''}]`
      return ch() }
    const list = d => Array.from({ length: one(4) ? 1 : 2 + r(one(5) ? 9 : 3) }, () => item(d) + (one(3) && d ? item(d - 1) : '')).join('|')
    const starts = () => (one(4) ? item(1) : '') + pick([() => wrap(list(2)), () => list(2), () => `(?<=${list(2)})`, () => `(?<!${list(1)})`, () => `(?=${list(2)})`])() + (one(2) ? item(1) : '')
    const lit = () => Array.from({ length: 1 + r(3) }, () => esc(pick(alphabet))).join('')
    const mid = () => pick([() => '', () => wrap(lit() + '|' + lit()) + pick(['*', '+', '*?', '{1,3}', '{2,}']), () => esc(pick(alphabet)) + pick(['*', '+', '*?', '?']), () => wrap(lit() + '|' + lit() + pick(['|', ''])), () => pick(['[^]*?', '[^]*', '.+?', '\\w*']), () => wrap(esc(pick(alphabet)) + '+') + pick(['+', '*', '{2,3}'])])()
    const grp = () => { groups++; return '\u0002' + pick([() => lit() + '|' + lit(), () => lit() + '|' + lit() + '|' + lit(), () => wrap(lit() + '|' + lit()) + pick(['+', '*', '+?', '{1,2}']), () => mid() + esc(pick(alphabet)) + mid(), () => wrap(lit() + '|' + lit()) + mid() + lit(), () => '.' + pick(['+', '+?', '{1,3}']), () => pick(looks) + lit() + ')' + mid() + lit()])() + ')' }
    const keys = () => { const back = one(3), n = one(3) ? 2 : 1, parts = []
      for (let i = 0; i < n; i++) parts.push(grp(), mid())
      if (one(3)) parts.push(pick(looks) + mid() + '\u0001' + (one(2) ? mid() : '') + ')')
      for (let i = 0; i < 1 + r(2); i++) parts.push('\u0001', mid())
      let s = (back ? parts.reverse() : parts).join('')
      if (one(3)) s = wrap(s) + pick(['+', '*', '{2}', '{1,2}'])
      if (back) s = pick(['(?<=', '(?<=', '(?<!']) + s + ')'; else if (one(5)) s = pick(['(?=', '(?!']) + s + ')'
      return (one(3) ? mid() : '') + s + (one(2) ? lit() : '') }
    let V = false, U = false
    const simple = a => a && !'^$\\b\\B'.includes(a) && a !== '\u0001' ? (/^(\[.*\]|\\.|.|\\n)$/su.test(a) ? a : wrap(a)) + quant() : a
    const lines = [], texts = sets
    const box = vm.createContext({})
    const script = new vm.Script(`(() => { let a = 0x811c9dc5, b = 7
      const push = v => { a = Math.imul(a ^ v, 16777619); a = (a << 5 | a >>> 27) >>> 0; b = Math.imul((b + v) >>> 0, 0x9E3779B1) >>> 0; b = (b ^ b >>> 15) >>> 0 }
      const inside = (t, i) => i > 0 && i < t.length && (t.charCodeAt(i - 1) & 0xfc00) === 0xd800 && (t.charCodeAt(i) & 0xfc00) === 0xdc00
      for (const text of texts) for (let i = 0; i <= text.length; i++) {
        if (uni && inside(text, i)) continue
        re.lastIndex = i
        const m = re.exec(text)
        if (!m) { push(0xffffffff); continue }
        const ix = m.indices
        for (let g = 0; g < ix.length; g++) { const x = ix[g]; if (x) { push(x[0]); push(x[1]) } else push(0xfffffffe) }
      }
      return [a >>> 0, b >>> 0] })()`)
    let invalid = 0, slow = 0
    while (lines.length < count) {
      const set = focus === 'starts' ? pick([0,1,2,3,3,4,4,5,6,7,8,9,10,11,12,12,13,14]) : pick([0,0,0,0,1,2,2,3,3,4,5,6,7]); alphabet = alphabets[set]; groups = 0; const unicode = one(3), v = one(6); V = v; U = unicode || v
      let s = focus === 'starts' ? starts() : focus === 'keys' ? keys() : focus === 'behind' ? (one(2) ? gen(1 + r(4)).s : '') + pick(['(?<=', '(?<=', '(?<!', '(?=', '(?!']) + gen(3 + r(8)).s + (one(2) ? '\u0001' : '') + ')' : gen(3 + r(10)).s
      if (focus !== 'starts' && focus !== 'keys' && one(3)) s += gen(1 + r(5)).s
      if (!groups && s.includes('\u0001')) { groups = 1; s = '\u0002' + gen(2).s + ')' + s }
      let flags = (one(3) || ((set === 2 || set === 4 || set === 6) && !one(4)) ? 'i' : '') + (one(4) ? 'm' : '') + (one(4) ? 's' : '') + (v ? 'v' : unicode ? 'u' : '')
      const named = one(5)
      let n = 0
      const total = [...s].filter(c => c === '\u0002').length
      s = s.replace(/\u0002/g, () => named ? `(?<n${++n}>` : '(').replace(/\u0001/g, () => { const g = 1 + r(total); return named && one(2) ? `\\k<n${g}>` : `(?:\\${g})` })
      if (/^[\x00]/.test(s)) continue
      let re; try { re = new RegExp(s, flags + 'dg') } catch { invalid++; continue }
      const uni = /[uv]/.test(flags)
      box.re = re; box.uni = uni; box.texts = texts[set]
      let a = '-', b = '-'
      try { [a, b] = script.runInContext(box, { timeout: 150 }) } catch { slow++ }
      lines.push([a, b, set, flags, unitsOf(s).join(',')].join('\t'))
    }
    fs.writeFileSync(out, lines.join('\n') + '\n')
    console.log(`patterns ${lines.length} invalid ${invalid} slow ${slow}`)
  }
}
