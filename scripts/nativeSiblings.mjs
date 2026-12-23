import { existsSync, readdirSync } from 'node:fs'
import { basename, dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')

// `1` builds the frontend with the native siblings and `0` without them. Unset, a frontend built for the app follows
// `onByDefault`, and the web build never uses them.
export const nativeSiblingsVariable = 'RISUNEST_NATIVE_SIBLINGS'
const onByDefault = true

// The Tauri CLI sets TAURI_ENV_PLATFORM for the dev server and the frontend build it starts.
export function usesNativeSiblings(env = process.env) {
  const value = env[nativeSiblingsVariable]
  return value ? value === '1' : onByDefault && !!env.TAURI_ENV_PLATFORM
}

// The environment for a Vite run that builds the app's frontend without the Tauri CLI around it.
export function appFrontendEnv(env = process.env) {
  return { ...env, [nativeSiblingsVariable]: env[nativeSiblingsVariable] || (onByDefault ? '1' : '0') }
}

const slashes = path => path.replaceAll('\\', '/')

/** Maps each `X.ts` that has a sibling `X.native.ts` to it, as absolute paths with forward slashes. */
export function nativeSiblings(source = join(root, 'src')) {
  const siblings = new Map()
  for (const entry of readdirSync(source, { recursive: true })) {
    if (!entry.endsWith('.native.ts')) continue
    const sibling = join(source, entry)
    const module = sibling.replace(/\.native\.ts$/, '.ts')
    // A moved module would otherwise stay in the app bundle without anyone noticing.
    if (!existsSync(module)) throw new Error(`${slashes(entry)} has no module to replace`)
    siblings.set(slashes(module), slashes(sibling))
  }
  return siblings
}

/**
 * Answers an import of `X.ts` with `X.native.ts`.
 * @returns {import('vite').Plugin}
 */
export function nativeSiblingPlugin(siblings = nativeSiblings()) {
  const names = [...siblings.keys()].map(module => basename(module, '.ts').replaceAll('.', '\\.'))
  return {
    name: 'risunest-native-siblings',
    enforce: 'pre',
    resolveId: {
      // Imports mix relative, `src/` and extensionless paths, so the filter only narrows by file name.
      filter: { id: new RegExp(`(?:^|[\\\\/])(?:${names.join('|')})(?:\\.ts)?$`) },
      async handler(source, importer, options) {
        const resolved = await this.resolve(source, importer, { ...options, skipSelf: true })
        const sibling = resolved && siblings.get(slashes(resolved.id))
        if (!sibling) return null
        if (importer && slashes(importer).split('?')[0] === sibling) {
          this.error(`${basename(sibling)} imports the module it replaces. Only its types can be imported.`)
        }
        return sibling
      },
    },
  }
}
