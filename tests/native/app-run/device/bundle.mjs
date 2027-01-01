import { readFileSync, realpathSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

// Makes one script for the host in `host` of an entry and everything that it imports.
// node bundle.mjs <entry.mjs> <output.js> [<repository whose node_modules hold the bundler>]
const here = dirname(fileURLToPath(import.meta.url)), [entry, output, repository = join(here, '../../../..')] = process.argv.slice(2)
const fromVite = createRequire(realpathSync(resolve(repository, 'node_modules/vite/package.json')))
const { rolldown } = await import(pathToFileURL(fromVite.resolve('rolldown')))
const own = name => join(here, 'node', `${name}.mjs`)
const modules = { assert: 'assert', 'assert/strict': 'assert', child_process: 'child_process', crypto: 'crypto', events: 'events', fs: 'fs', http: 'http', net: 'net', path: 'path', 'timers/promises': 'timers-promises', url: 'url', util: 'util', zlib: 'zlib' }
// What belongs to computers, to Apple's phones, to the emulator and to the exported files.
const elsewhere = /(?:\/apple\/(?:device\/)?app|\/linux\/app|\/syncChecks|\/files|\/support\/androidTarget)\.mjs$/
const code = await (await rolldown({
    input: 'start', platform: 'neutral', treeshake: { moduleSideEffects: id => /globals|client/.test(id) || undefined },
    plugins: [{
        name: 'phone',
        resolveId(id) {
            if (id === 'start') return '\0start'
            if (id.startsWith('node:')) return own(modules[id.slice(5)] ?? 'rest')
            return elsewhere.test(id) ? own('rest') : undefined
        },
        load: id => id === '\0start' ? [own('globals'), own('client'), resolve(entry)].map(path => `import ${JSON.stringify(path)}`).join('\n') : undefined,
    }],
    transform: { define: { 'import.meta.url': '"file:///data/local/tmp/app-run/bundle.mjs"' } },
})).generate({ format: 'esm', codeSplitting: false, comments: false }).then(({ output: [{ code }] }) => code)
if (/^(?:import|export) (?!\{\s*\};?$)/m.test(code)) throw new Error('the bundle still imports something')
writeFileSync(output, `(async () => {\n${code.replace(/^export \{\s*\};?$/m, '')}\n})().then(() => process.exit(), error => { console.error(error); process.exit(1) })\n`)
console.log(`${output}: ${Math.round(readFileSync(output).length / 1024)} KB`)
