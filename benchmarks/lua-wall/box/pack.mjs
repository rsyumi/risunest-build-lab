// Packs changed C in the form that the build of the box unpacks. usage: pack.mjs <folder> <file>
import { readFileSync, readdirSync, writeFileSync } from 'node:fs'
import { brotliCompressSync, constants } from 'node:zlib'
const [folder, file] = process.argv.slice(2), names = readdirSync(folder).sort(), parts = names.map(name => readFileSync(`${folder}/${name}`))
const head = Buffer.from(names.map((name, index) => `${name} ${parts[index].length}`).join(' ') + '\n')
writeFileSync(file, brotliCompressSync(Buffer.concat([head, ...parts]), { params: { [constants.BROTLI_PARAM_QUALITY]: 2, [constants.BROTLI_PARAM_LGWIN]: constants.BROTLI_MAX_WINDOW_BITS } }))
