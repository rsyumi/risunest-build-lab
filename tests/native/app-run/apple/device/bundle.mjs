import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { build } from 'vite'

// Makes one script of the driver for the test runner on a phone. node bundle.mjs <file>
const here = dirname(fileURLToPath(import.meta.url)), output = resolve(process.argv[2])
const { output: [chunk, ...others] } = await build({
    configFile: false, root: here, logLevel: 'warn', define: { 'import.meta.url': JSON.stringify('file:///driver.js'), 'import.meta.resolve': 'String' },
    ssr: { noExternal: true, target: 'webworker' },
    build: { ssr: join(here, 'main.mjs'), write: false, minify: false, target: 'esnext', rollupOptions: { output: { format: 'es', codeSplitting: false } } },
    plugins: [{
        name: 'node-of-the-phone', enforce: 'pre',
        resolveId: id => id.startsWith('node:') ? `\0${id}` : undefined,
        async load(id) {
            if (!id.startsWith('\0node:')) return undefined
            const name = id.slice(1), names = Object.keys(await import(name)).filter(value => value !== 'default' && value !== 'module.exports')
            return `import { absent, modules } from ${JSON.stringify(join(here, 'host.mjs').replaceAll('\\', '/'))}\nconst found = modules[${JSON.stringify(name)}] ?? {}\nexport default found.default ?? found\n${
                names.map(value => `export const ${value} = /* @__PURE__ */ (() => found.${value} ?? absent(${JSON.stringify(value)}))()`).join('\n')}`
        },
    }],
}).then(result => Array.isArray(result) ? result[0] : result)
const left = chunk.code.match(/^(?:import|export)\b.*$/gm)?.filter(line => line !== 'export {};' && line !== 'export { };') ?? []
if (others.length || left.length) throw new Error(`not one script: ${others.map(({ fileName }) => fileName)} ${left}`)
mkdirSync(dirname(output), { recursive: true })
// The engine of the runner takes scripts and no modules.
writeFileSync(output, `void (async () => {\n${chunk.code.replace(/^export \{ ?\};?$/gm, '')}\n})()\n`)
console.log(`${output}: ${chunk.code.length} characters`)
