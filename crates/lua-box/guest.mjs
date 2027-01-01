// The sources of the guest and its packed form in guest/packed.
//   guest.mjs make           makes the packed form anew with make-guest.sh, on Windows in WSL
//   guest.mjs check          fails when the packed form does not belong to the sources
//   guest.mjs stage <dir>    copies the sources for make-guest.sh
//   guest.mjs pack <dir> <tool>...   packs what make-guest.sh has built there
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from 'node:fs'
import path from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { brotliCompressSync, constants } from 'node:zlib'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')
const guest = 'crates/lua-box/guest'
const script = 'crates/lua-box/make-guest.sh'
const keepAddress = 'crates/lua-box/keep-address.mjs'
const archive = `${guest}/packed/guest.br`
const list = `${guest}/packed/guest.json`

const sha256 = bytes => createHash('sha256').update(bytes).digest('hex')
// A checkout may have either line ending.
const source = file => Buffer.from(readFileSync(file, 'latin1').replaceAll('\r\n', '\n'), 'latin1')

function files(directory) {
  return readdirSync(directory, { withFileTypes: true }).flatMap(entry => {
    const name = path.posix.join(directory, entry.name)
    if (!entry.isDirectory()) return [name]
    return ['target', 'packed'].includes(entry.name) ? [] : files(name)
  }).sort()
}

// The guest's folder and every folder that a manifest reaches by path.
function packages(from) {
  const found = [guest]
  for (const folder of found) {
    const manifest = readFileSync(path.posix.join(from, folder, 'Cargo.toml'), 'utf8')
    for (const [, relative] of manifest.matchAll(/\bpath\s*=\s*"(\.\.\/[^"]+)"/g)) {
      const next = path.posix.join(folder, relative)
      if (!found.includes(next)) found.push(next)
    }
  }
  return found.sort()
}

// The build of Lua takes every C file that it finds.
const cFiles = (from, folder) => files(`${from}/${folder}`).filter(file => /\.[ch]$/.test(file)).map(file => path.posix.relative(from, file))

function stage(to) {
  const from = root.replaceAll('\\', '/')
  for (const file of packages(from).flatMap(folder => files(`${from}/${folder}`))) {
    const copy = path.posix.join(to, path.posix.relative(from, file))
    mkdirSync(path.posix.dirname(copy), { recursive: true })
    writeFileSync(copy, source(file))
  }
}

// What went into the guest: the files that the compiler lists, the C files of the packages it has read, manifests, lock file, script.
function used(work) {
  const from = `${work}/source`
  const read = new Set([script, keepAddress, `${guest}/Cargo.lock`])
  for (const list of files(`${work}/target`).filter(file => file.endsWith('.d'))) {
    for (const [, file] of readFileSync(list, 'utf8').matchAll(/^(\S+):$/gm)) {
      const name = path.posix.relative(from, path.posix.resolve(from, guest, file))
      if (!name.startsWith('../')) read.add(name)
    }
  }
  for (const folder of packages(from).filter(folder => [...read].some(name => name.startsWith(`${folder}/`)))) {
    read.add(`${folder}/Cargo.toml`)
    for (const name of cFiles(from, folder)) read.add(name)
  }
  return [...read].sort()
}

function pack(work, tools) {
  const names = readdirSync(`${work}/c`).sort()
  const parts = names.map(name => readFileSync(`${work}/c/${name}`))
  const bytes = Buffer.concat([Buffer.from(names.map((name, index) => `${name} ${parts[index].length}`).join(' ') + '\n'), ...parts])
  const packed = brotliCompressSync(bytes, { params: {
    [constants.BROTLI_PARAM_MODE]: constants.BROTLI_MODE_TEXT,
    [constants.BROTLI_PARAM_LGWIN]: constants.BROTLI_MAX_WINDOW_BITS,
    [constants.BROTLI_PARAM_SIZE_HINT]: bytes.length,
  } })
  const sources = Object.fromEntries(used(work).map(name => [name, sha256(source(`${root}/${name}`))]))
  mkdirSync(path.dirname(`${root}/${archive}`), { recursive: true })
  writeFileSync(`${root}/${archive}`, packed)
  writeFileSync(`${root}/${list}`, JSON.stringify({ tools: [...tools, `node ${process.version}`], packed: sha256(packed), sources }, null, 2) + '\n')
  console.log(`${archive}: ${packed.length} bytes of ${bytes.length}, ${Object.keys(sources).length} sources`)
}

export function stale() {
  const { packed, sources } = JSON.parse(readFileSync(`${root}/${list}`, 'utf8'))
  const changed = Object.entries(sources).filter(([name, hash]) => !existsSync(`${root}/${name}`) || sha256(source(`${root}/${name}`)) !== hash)
  const folders = Object.keys(sources).filter(name => name.endsWith('/Cargo.toml')).map(name => path.posix.dirname(name))
  const added = folders.flatMap(folder => cFiles(root.replaceAll('\\', '/'), folder)).filter(name => !sources[name])
  return [...changed.map(([name]) => name), ...added, ...(sha256(readFileSync(`${root}/${archive}`)) === packed ? [] : [archive])]
}

function make() {
  const command = process.platform === 'win32' ? ['wsl.exe', '--cd', root, '--', 'bash', script] : ['bash', `${root}/${script}`]
  const { error, status } = spawnSync(command[0], command.slice(1), { stdio: 'inherit' })
  if (error) throw error
  process.exitCode = status ?? 1
}

if (process.argv[1] && pathToFileURL(path.resolve(process.argv[1])).href === import.meta.url) {
  const [task, ...rest] = process.argv.slice(2)
  if (task === 'make') make()
  else if (task === 'stage') stage(rest[0])
  else if (task === 'pack') pack(rest[0], rest.slice(1))
  else if (task === 'check') {
    const changed = stale()
    if (changed.length) throw new Error(`The packed Lua guest is stale; run pnpm lua:build-box. Changed: ${changed.join(', ')}`)
    console.log('The packed Lua guest belongs to its sources')
  } else throw new Error('Expected make, check, stage or pack')
}
