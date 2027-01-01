// Random patterns on the regex engine of this tree, with the memory of failed attempts, against the engine of an older
// commit and against V8.
//
//   node benchmarks/rust-regex-compat/attempts.mjs --base <commit or its crates directory> [--seeds 2000] [--first 0]
//     [--jobs 4] [--steps 200000] [--v8-every 8]
//
// A seed is one pattern with its texts. Each text is searched from every place, with one memory for all its searches that
// is on from the first step, and replaced with the memory from the start, after one step for each unit and with the normal
// patience. What the older engine does not find within --steps is not compared.
// V8 judges every result that differs, and all results of one seed in --v8-every. The run fails where V8 finds something
// else than a result that differs, where the memory changes what the engine of this tree finds without it, where a search
// needs more than ten times as many steps with it, and where only one of the two engines accepts a pattern. Some
// differences stay open: V8 takes too long, or the search begins inside a surrogate pair under the flag u or v ("inside"),
// which V8 moves to the pair.
//
// Under u and v a search of V8 also goes on from inside a pair, as /(?<!\ud83d)/u does in "\ud83d\u{1f600}". The
// specification goes on by whole characters, so there V8 is asked for one character after the other.
import { execFileSync, spawn } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import readline from 'node:readline'
import { fileURLToPath } from 'node:url'
import { parseArgs } from 'node:util'
import vm from 'node:vm'

const script = fileURLToPath(import.meta.url)
const root = path.resolve(path.dirname(script), '../..')
const test = 'crates/core/regex/tests/attempts'
const CHUNK = 200
const TEMPLATE = '[$&|$1]'

const text = units => {
    let result = ''
    for (let at = 0; at < units.length; at += 1000) result += String.fromCharCode(...units.slice(at, at + 1000))
    return result
}
const show = value => [...value].map(c => c >= ' ' && c <= '~' ? c : `<${c.codePointAt(0).toString(16)}>`).join('')

/** What V8 says to the lines of one chunk. V8 itself takes too long for some: a search of it ends after 200 ms. */
async function judge(file) {
    const box = vm.createContext({})
    const exec = new vm.Script('found = pattern.exec(text)'), replace = new vm.Script(`found = text.replace(pattern, ${JSON.stringify(TEMPLATE)})`)
    // Both with a sticky pattern, which looks at one place only.
    vm.runInContext(`
        const next = (text, at) => at + (text.codePointAt(at) > 0xffff ? 2 : 1)
        function execStepped(pattern, text, at) {
            for (; at <= text.length; at = next(text, at)) {
                pattern.lastIndex = at
                const found = pattern.exec(text)
                if (found) return found
            }
            return null
        }
        function replaceStepped(pattern, text) {
            let result = '', end = 0
            for (let found, at = 0; (found = execStepped(pattern, text, at));) {
                result += text.slice(end, found.index) + '[' + found[0] + '|' + (found.length > 1 ? found[1] ?? '' : '$1') + ']'
                end = found.index + found[0].length
                at = found[0] ? end : next(text, end)
            }
            return result + text.slice(end)
        }`, box)
    const execStepped = new vm.Script('found = execStepped(pattern, text, from)'), replaceStepped = new vm.Script('found = replaceStepped(pattern, text)')
    const run = (script, pattern, value, from = 0) => {
        Object.assign(box, { pattern, text: value, from })
        try { script.runInContext(box, { timeout: 200 }) } catch { return undefined }
        return box.found
    }
    const groups = found => found && JSON.stringify(Array.from(found.indices, range => range ?? null))
    const result = { answers: 0, slow: 0, corrected: [], open: [], rejected: [], other: [] }
    for await (const line of readline.createInterface({ input: fs.createReadStream(file) })) {
        const row = JSON.parse(line), source = text(row.pattern), input = text(row.text)
        const tell = (what, expected, actual) => ({ seed: row.seed, text: `/${show(source)}/${row.flags} ${what}: V8 ${expected}, native ${actual}, in ${show(input).slice(0, 200)}` })
        const checks = []
        try {
            const [global, sticky] = ['dg', 'dy'].map(flags => new RegExp(source, row.flags + flags))
            const byCharacter = /[uv]/.test(row.flags)
            for (const [start, isSticky, native] of row.found) {
                const pattern = isSticky ? sticky : global
                pattern.lastIndex = start
                const found = groups(byCharacter && !isSticky ? run(execStepped, sticky, input, start) : run(exec, pattern, input))
                checks.push([`from ${start}${isSticky ? ' sticky' : ''}`, found, JSON.stringify(native), found === undefined])
                // The other searches in this text likely take as long.
                if (found === undefined) break
            }
            if (row.replaced) {
                const replaced = byCharacter ? run(replaceStepped, new RegExp(source, row.flags + 'y'), input) : run(replace, new RegExp(source, row.flags + 'g'), input)
                checks.push(['replaced', replaced && show(replaced), show(text(row.replaced)), replaced === undefined])
            }
        } catch (error) { checks.push(['compiled', String(error.message), 'accepted', false]) }
        for (const [what, expected, native, slow] of checks) {
            if (slow) { result.slow++; if (row.differs) result.open.push(tell(what, 'too slow', native)); continue }
            result.answers++
            const same = String(expected) === String(native)
            if (row.differs) (same ? result.corrected : result.rejected).push(tell(what, expected, native))
            else if (!same) result.other.push(tell(what, expected, native))
        }
    }
    return result
}

/** Builds the test of a tree and returns its program under another name. */
function build(tree, name) {
    const args = ['test', '--no-run', '--locked', '--message-format=json', '--manifest-path', path.join(tree, 'crates/core/Cargo.toml'), '-p', 'risunest-regex', '--test', 'attempts',
        '--profile', 'attempts', '--config', 'profile.attempts.inherits="release"', '--config', 'profile.attempts.debug-assertions=true', '--config', 'profile.attempts.overflow-checks=true']
    const output = execFileSync('cargo', args, { encoding: 'utf8', maxBuffer: 1 << 28, stdio: ['ignore', 'pipe', 'inherit'] })
    const found = output.split('\n').filter(line => line.startsWith('{')).map(line => JSON.parse(line)).find(message => message.executable && message.target.name === 'attempts')
    const program = path.join(tree, name + path.extname(found.executable))
    fs.copyFileSync(found.executable, program)
    fs.chmodSync(program, 0o755)
    return program
}

/** Cargo takes the crates of two trees for the same and builds them again only where a file is newer than the last build. */
function touch(tree) {
    const now = new Date()
    for (const entry of fs.readdirSync(tree, { recursive: true, withFileTypes: true })) if (entry.isFile()) fs.utimesSync(path.join(entry.parentPath, entry.name), now, now)
}

const start = (program, args, env) => new Promise((resolve, reject) => {
    const child = spawn(program, args, { env: { ...process.env, ...env }, stdio: ['ignore', 'pipe', 'inherit'] })
    let output = ''
    child.stdout.setEncoding('utf8').on('data', data => { output += data })
    child.on('error', reject).on('close', code => code === 0 ? resolve(output) : reject(new Error(`${path.basename(program)} ended with ${code}\n${output}`)))
})

async function main() {
    const { values } = parseArgs({ options: { base: { type: 'string' }, seeds: { type: 'string', default: '2000' }, first: { type: 'string', default: '0' },
        jobs: { type: 'string', default: String(Math.min(4, os.availableParallelism())) }, steps: { type: 'string', default: '200000' }, 'v8-every': { type: 'string', default: '8' } } })
    if (!values.base) throw new Error('--base needs a commit or a directory')
    const work = fs.mkdtempSync(path.join(os.tmpdir(), 'regex-attempts-'))
    try {
        const [base, tree] = ['base', 'tree'].map(name => path.join(work, name))
        for (const directory of [base, tree]) fs.mkdirSync(directory)
        if (fs.existsSync(values.base)) fs.cpSync(values.base, path.join(base, 'crates'), { recursive: true })
        else {
            execFileSync('git', ['-C', root, 'archive', '--format=tar', '-o', path.join(work, 'base.tar'), values.base, 'crates'], { stdio: 'inherit' })
            execFileSync('tar', ['-xf', '../base.tar'], { cwd: base, stdio: 'inherit' })
        }
        fs.rmSync(path.join(base, test), { recursive: true, force: true })
        fs.mkdirSync(path.join(base, test), { recursive: true })
        for (const file of ['cases.rs', 'results.rs']) fs.copyFileSync(path.join(root, test, file), path.join(base, test, file))
        fs.writeFileSync(path.join(base, test, 'main.rs'), 'mod cases;\nmod results;\n')
        touch(base)
        const older = build(base, 'older')
        const files = execFileSync('git', ['-C', root, 'ls-files', '-z', '--cached', '--others', '--exclude-standard', 'crates'], { encoding: 'utf8', maxBuffer: 1 << 26 }).split('\0').filter(Boolean)
        for (const file of files) {
            if (!fs.existsSync(path.join(root, file))) continue
            fs.mkdirSync(path.dirname(path.join(tree, file)), { recursive: true })
            fs.copyFileSync(path.join(root, file), path.join(tree, file))
        }
        touch(tree)
        const newer = build(tree, 'newer')

        const [first, seeds, jobs] = [values.first, values.seeds, values.jobs].map(Number)
        const chunks = Array.from({ length: Math.ceil(seeds / CHUNK) }, (_, index) => ({ from: first + index * CHUNK, count: Math.min(CHUNK, seeds - index * CHUNK) }))
        const sum = {}, lists = { differences: [], limited: [], wrong: [], corrected: [], open: [], rejected: [], other: [] }
        const add = result => {
            for (const [name, value] of Object.entries(result)) {
                if (Array.isArray(value)) lists[name].push(...value); else sum[name] = (sum[name] ?? 0) + value
            }
        }
        await Promise.all(Array.from({ length: jobs }, async () => {
            for (let chunk; (chunk = chunks.shift());) {
                const [record, lines] = ['record', 'lines'].map(name => path.join(work, `${name}-${chunk.from}`))
                const env = { ATTEMPTS_FIRST: String(chunk.from), ATTEMPTS_COUNT: String(chunk.count), ATTEMPTS_STEPS: values.steps, ATTEMPTS_V8_EVERY: values['v8-every'], ATTEMPTS_BASE: record, ATTEMPTS_LINES: lines }
                await start(older, ['--ignored', '--exact', 'results::record'], env)
                const output = await start(newer, ['--ignored', '--exact', '--nocapture', 'compare'], env)
                add(JSON.parse(/RESULT (\{.*\})/.exec(output)[1]))
                add(JSON.parse(await start(process.execPath, [script, '--judge', lines], {})))
                for (const file of [record, lines]) fs.rmSync(file)
            }
        }))
        const tell = (title, list) => {
            const seeds = Map.groupBy(list, ({ seed }) => seed)
            if (list.length) console.log([`${title}: ${list.length} results of ${seeds.size} patterns`, ...[...seeds].slice(0, 20).map(([seed, [{ text }]]) => `${seed}: ${text.slice(0, 600)}`)].join('\n  '))
        }
        tell('Different from the older engine, confirmed by V8', lists.corrected)
        tell('Different from V8, as the older engine', lists.other)
        tell('Different from the older engine, and too slow in V8', lists.open)
        tell('Different from the older engine and from V8', lists.rejected)
        for (const line of lists.limited) console.log(`Too long only with a memory: ${line}`)
        for (const line of lists.wrong) console.log(`Changed by the memory: ${line}`)
        console.log(JSON.stringify({ node: process.version, ...sum, ...Object.fromEntries(Object.entries(lists).map(([name, list]) => [name, list.length])) }))
        if (lists.rejected.length || lists.limited.length || lists.wrong.length || lists.differences.some(difference => difference.includes('refused'))) process.exitCode = 1
    } finally { fs.rmSync(work, { recursive: true, force: true }) }
}

if (process.argv[2] === '--judge') console.log(JSON.stringify(await judge(process.argv[3])))
else await main()
