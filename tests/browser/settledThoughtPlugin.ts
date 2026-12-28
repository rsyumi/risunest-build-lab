import { resolve } from 'node:path'
import type { Plugin } from 'vite'
import { stubbed } from './autoStubPlugin'

const root = resolve(import.meta.dirname, '../..').replaceAll('\\', '/')
const adapter = resolve(import.meta.dirname, 'settledThoughtAdapters.ts').replaceAll('\\', '/')
const boundaries = new Set([
    'database.svelte', 'stores.svelte', 'globalApi.svelte',
    'chatVar.svelte', 'scripts', 'nativeDisplayScripts', 'infunctions', 'util', 'inlays',
    'inlayRenderSource', 'modules', 'lang', 'modellist', 'cbs', 'alert', 'translator',
])
const owners = new Set([
    'src/ts/parser/parser.svelte.ts', 'src/ts/parser/displaySink.ts', 'src/ts/parser/displayAssets.svelte.ts',
    'src/ts/parser/displayMarkdown.svelte.ts', 'src/lib/ChatScreens/ChatBody.svelte',
].map(file => `${root}/${file}`))

export function settledThoughtBoundaries(): Plugin {
    return {
        name: 'synthetic-settled-thought-boundaries', enforce: 'pre',
        async resolveId(source, importer, options) {
            if (!importer || !owners.has(importer.replaceAll('\\', '/'))) return null
            const file = source.replaceAll('\\', '/').split('/').at(-1)!
            return boundaries.has(file) ? stubbed(this, adapter, source, importer, options) : null
        },
    }
}
