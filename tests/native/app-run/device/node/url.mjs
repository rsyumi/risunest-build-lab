export const fileURLToPath = url => new URL(url).pathname
export const pathToFileURL = path => new URL(`file://${path}`)
const own = globalThis.URL
export { own as URL }
