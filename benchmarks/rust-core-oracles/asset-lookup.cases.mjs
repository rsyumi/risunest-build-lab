// Writes the synthetic case file of the asset-lookup oracle (tests/fixtures/rust-core/asset-lookup/lookups.cases.json).
// Add cases here, run `node benchmarks/rust-core-oracles/asset-lookup.cases.mjs`, then regenerate the expected file with
// RUST_CORE_ORACLE_WRITE=1.
import { mkdirSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'

const dir = fileURLToPath(new URL('../../tests/fixtures/rust-core/asset-lookup/', import.meta.url))
mkdirSync(dir, { recursive: true })

// The lookups of a case run in order on one index. One that starts with ':' is of an emotion, any other of an asset.
const lookups = (id, { character = [], modules = [], emotions = [], maxDifference = 4, names }) => ({ id, character, modules, emotions, maxDifference, names })
const many = (count, name) => Array.from({ length: count }, (_, index) => [name(index.toString().padStart(3, '0')), `${index}.png`, 'png'])

const cases = [
    lookups('exact-over-every-source', {
        character: [['Hero', 'char-1.png', 'png'], ['Hero', 'char-2.png', 'png']],
        modules: [[['Hero', 'module.png', 'png'], ['Theme', 'theme.mp3', 'mp3']], [['hERO', 'later.png', 'png']]],
        emotions: [['Smile', 'smile.png']],
        names: ['HERO', 'hero', 'theme', ':SMILE', ':hero', 'smile', ':absent'],
    }),
    lookups('extension-of-the-first', {
        character: [['Shared', 'character.png', 'png']],
        modules: [[['Shared', 'ignored.webp', 'webp'], ['Shared', 'module.png', 'png']], [['Shared', 'none.png']]],
        maxDifference: 0, names: ['shared'],
    }),
    lookups('extension-from-a-module', {
        modules: [[['Shared', 'first.webp', 'webp']], [['shared', 'other.png', 'png'], ['SHARED', 'second.webp', 'webp']]],
        names: ['Shared'],
    }),
    lookups('no-extension', {
        character: [['Plain', 'a'], ['plain', 'b', 'png'], ['PLAIN', 'c'], ['Empty', 'd', ''], ['empty', 'e']],
        names: ['plain', 'empty'],
    }),
    lookups('extra-elements-and-repeated-paths', {
        character: [['Long', 'a.png', 'png', 'more', 'still more'], ['long', 'a.png', 'png']], names: ['long'],
    }),
    lookups('emotions-last-wins', {
        emotions: [['Smile', 'first.png'], ['SMILE', 'second.png'], ['Cry', 'cry.png', 'png'], ['smile', 'third.png']],
        names: [':smile', ':CRY', ':smil', 'smile'],
    }),
    lookups('emotions-stay-apart', {
        character: [['smile', 'asset.png', 'png']], emotions: [['smile', 'emotion.png'], ['frown', 'frown.png']],
        names: ['smile', ':smile', 'frown', ':smile.png'],
    }),
    lookups('similar-names', {
        character: [['happy-face.png', 'happy.png', 'png'], ['cot', 'first.png', 'png'], ['cut', 'second.png', 'png']],
        modules: [[['module-only', 'module.png', 'png']]],
        maxDifference: 1, names: ['happy_face', 'Happy.Face', 'cat', 'module-onlx', 'unrelated', 'module-only'],
    }),
    lookups('similar-within-no-edit', {
        character: [['happy-face.png', 'happy.png', 'png'], ['cot', 'first.png', 'png']],
        maxDifference: 0, names: ['happy_face', 'happy face.webp', 'cat'],
    }),
    lookups('exact-only', { character: [['cot', 'first.png', 'png']], maxDifference: -1, names: ['cat', 'cot', 'cot.png'] }),
    lookups('closest-behind-decoys', {
        character: [['baaaaaaaaaa', 'winner.png', 'png'], ...many(40, index => `aaaaaaaaaa${index}`)], maxDifference: 1, names: ['aaaaaaaaaa'],
    }),
    lookups('closer-one-later', {
        character: [['abcdxx', 'two.png', 'png'], ['abcdex', 'one.png', 'png'], ['abcdey', 'one-later.png', 'png'], ['abcdef', 'none.png', 'png']],
        maxDifference: 4, names: ['abcdeq', 'ab cd-ef', 'abcdx', 'zzzz', 'q'],
    }),
    lookups('extensions-off-the-name', {
        character: [['portrait.jpg.png', 'portrait.png', 'png'], ['song.wav.ogg', 'song.ogg', 'ogg'], ['odd.png.webp', 'odd.webp', 'webp']],
        maxDifference: 0, names: ['portrait', 'song', 'song.ogg', 'odd', 'odd.webp', 'odd.png'],
    }),
    lookups('name-of-separators', {
        character: [['--- ...', 'separators.png', 'png'], ['!"#$%&\'()*+,-.', 'signs.png', 'png']], maxDifference: 0, names: ['_', '', ' ', '/'],
    }),
    lookups('similar-then-exact', {
        character: [['hero.png', 'first.png', 'png'], ['hero.png', 'second.png', 'png'], ['villain', 'villain.png', 'png']],
        modules: [[['Hero.png', 'module.png', 'png']]],
        maxDifference: 0, names: ['hero.png', 'hero', 'hero.png', 'HERO.PNG', 'villain'],
    }),
    lookups('similar-of-another-extension-then-exact', {
        character: [['hero.png', 'first.webp', 'webp'], ['hero.png', 'second.png', 'png'], ['HERO.png', 'third.webp', 'webp']],
        maxDifference: 2, names: ['her', 'hero.png', 'heroes', 'hero.png'],
    }),
    lookups('fractional-difference', {
        character: [['ab', 'length-2.png', 'png'], ['abcd', 'length-4-first.png', 'png'], ['abce', 'length-4-second.png', 'png'], ['abcdef', 'length-6.png', 'png']],
        maxDifference: 1.5, names: ['abc', 'abcx', 'abcde', 'a', 'abcdefgh'],
    }),
    lookups('letters-outside-ascii', {
        character: [['행복.png', 'happy.png', 'png'], ['ÉCLAIR', 'eclair.png', 'png'], ['😀 smile', 'emoji.png', 'png'], ['\u00a0 spaced \ufeff', 'spaced.png', 'png']],
        maxDifference: 1, names: ['행복', '행운', 'éclair', 'eclair', 'smile', '😀smile', '😁smile', 'spaced'],
    }),
    lookups('nothing-stored', { names: ['hero', ':hero', ''] }),
]

const ids = new Set()
for (const entry of cases) { if (ids.has(entry.id)) throw new Error(`duplicate ${entry.id}`); ids.add(entry.id) }
const text = `{"schema": 1, "cases": [\n${cases.map(entry => JSON.stringify(entry)).join(',\n')}\n]}\n`
if (text.includes('\r')) throw new Error('CR in cases')
writeFileSync(join(dir, 'lookups.cases.json'), text)
console.log('lookups', cases.length)
