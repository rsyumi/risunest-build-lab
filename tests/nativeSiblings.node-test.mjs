import assert from 'node:assert/strict'
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, relative } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { build } from 'vite'
import { appFrontendEnv, nativeSiblingPlugin, nativeSiblings, usesNativeSiblings } from '../scripts/nativeSiblings.mjs'
import { missingSiblingImports } from './nativeSiblingImports.mjs'

async function withModules(files, run) {
  const root = realpathSync.native(mkdtempSync(join(tmpdir(), 'risunest-native-siblings-')))
  try {
    mkdirSync(join(root, 'src'))
    for (const [name, code] of Object.entries(files)) writeFileSync(join(root, 'src', name), code)
    const siblings = nativeSiblings(join(root, 'src'))
    const bundle = async () => {
      const result = await build({
        root, configFile: false, envFile: false, logLevel: 'silent', plugins: [nativeSiblingPlugin(siblings)],
        build: { write: false, minify: false, rolldownOptions: { input: join(root, 'src/main.ts') } },
      })
      return result.output.map(({ code }) => code).join('\n')
    }
    return await run({ bundle, missing: () => missingSiblingImports(join(root, 'src/main.ts'), siblings) })
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
}

const engine = "export const kept = () => 'from the engine'\nexport const engineOnly = () => 'engine only'\n"
const sibling = "import type { kept as Kept } from './engine.svelte'\nexport const kept: typeof Kept = () => 'from the sibling'\n"

test('a bundle holds the sibling in place of the module, however it is imported', () => withModules({
  'main.ts': "import { kept } from './engine.svelte'\nconsole.log(kept())\nvoid import('./engine.svelte.ts').then(({ kept }) => console.log(kept()))\n",
  'engine.svelte.ts': engine, 'engine.svelte.native.ts': sibling,
}, async ({ bundle, missing }) => {
  const code = await bundle()
  assert.match(code, /from the sibling/)
  assert.doesNotMatch(code, /from the engine/)
  assert.deepEqual(missing(), [])
}))

test('a static import of an export the sibling lacks fails the build', () => withModules({
  'main.ts': "import { engineOnly } from './engine.svelte'\nconsole.log(engineOnly())\n",
  'engine.svelte.ts': engine, 'engine.svelte.native.ts': sibling,
}, async ({ bundle, missing }) => {
  await assert.rejects(bundle(), /engineOnly/)
  assert.deepEqual(missing().map(({ name, dynamic }) => ({ name, dynamic })), [{ name: 'engineOnly', dynamic: false }])
}))

test('a dynamic import of an export the sibling lacks is reported, and a type is not', () => withModules({
  'main.ts': "import type { engineOnly } from './engine.svelte'\nexport const run = async (): Promise<ReturnType<typeof engineOnly>> => {\n  const { engineOnly } = await import('./engine.svelte')\n  return engineOnly() + (await import('./engine.svelte')).engineOnly()\n}\n",
  'engine.svelte.ts': engine, 'engine.svelte.native.ts': sibling,
}, async ({ bundle, missing }) => {
  await bundle()
  assert.deepEqual(missing().map(({ name, dynamic }) => ({ name, dynamic })), [
    { name: 'engineOnly', dynamic: true }, { name: 'engineOnly', dynamic: true },
  ])
}))

test('a sibling cannot run the module it replaces, or outlive it', async () => {
  await withModules({
    'main.ts': "import { kept } from './engine.svelte'\nconsole.log(kept())\n",
    'engine.svelte.ts': engine, 'engine.svelte.native.ts': "export { kept } from './engine.svelte'\n",
  }, ({ bundle }) => assert.rejects(bundle(), /imports the module it replaces/))
  await assert.rejects(withModules({ 'main.ts': '', 'moved.native.ts': 'export {}\n' }, () => {}), /has no module to replace/)
})

test('the app build uses the siblings, the web build never does, and the variable decides over both', () => {
  const name = 'RISUNEST_NATIVE_SIBLINGS'
  assert.equal(usesNativeSiblings({}), false)
  assert.equal(usesNativeSiblings({ TAURI_ENV_PLATFORM: 'windows' }), true)
  assert.equal(usesNativeSiblings(appFrontendEnv({})), true)
  assert.equal(usesNativeSiblings({ [name]: '1' }), true)
  assert.equal(usesNativeSiblings({ [name]: '0', TAURI_ENV_PLATFORM: 'windows' }), false)
  assert.equal(usesNativeSiblings(appFrontendEnv({ [name]: '1' })), true)
})

test('the type check ties every sibling to the module it replaces', () => {
  const source = fileURLToPath(new URL('../src/ts/', import.meta.url))
  const tied = readFileSync(join(source, 'nativeSiblings.types.ts'), 'utf8')
  for (const [module, file] of nativeSiblings()) {
    const path = file => `./${relative(source, file).replaceAll('\\', '/').replace(/\.ts$/, '')}`
    assert.ok(tied.includes(`Differing<typeof import('${path(file)}'), typeof import('${path(module)}')>`), path(file))
  }
})
