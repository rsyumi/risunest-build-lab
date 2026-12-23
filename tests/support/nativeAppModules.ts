import type { Plugin } from 'vite'
import { nativeSiblingPlugin, nativeSiblings } from '../../scripts/nativeSiblings.mjs'

const coreStandIn = /\/src\/ts\/text\/textCore\.testSupport\.ts$/
const engine = '?engine'

/**
 * Loads the modules that the app ships. The stand-in for the app core answers with the TypeScript engine, so it and
 * the engine's own modules keep the ones of the web build, as instances apart from the page's.
 */
export function nativeAppModules(): Plugin[] {
    const replaced = new Map([...nativeSiblings()].map(([module, sibling]) => [sibling, module]))
    return [{
        name: 'core-stand-in-engine',
        enforce: 'pre',
        async resolveId(source, importer, options) {
            if (!importer || !(importer.endsWith(engine) || coreStandIn.test(importer))) return null
            const resolved = await this.resolve(source, importer, { ...options, skipSelf: true })
            const module = resolved && replaced.get(resolved.id)
            return module ? module + engine : resolved
        },
    }, nativeSiblingPlugin()]
}
