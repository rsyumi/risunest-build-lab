import { fileURLToPath } from 'node:url'
import { runnerImport } from 'vite'

// The language files import their parts without a file extension, which Node does not resolve.
const root = fileURLToPath(new URL('../../../', import.meta.url))
export const { languageEnglish } = (await runnerImport('./src/lang/en.ts', { root, configFile: false, logLevel: 'error' })).module
