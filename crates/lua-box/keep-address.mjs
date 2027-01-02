// The translator keeps the size of the memory in a local variable and reads it again after whatever may grow the memory. Here
// the address is kept with it. An old address lies outside the box, so the build ends where one of those places does not read.
// usage: keep-address.mjs <folder of the generated C>
import { readFileSync, readdirSync, writeFileSync } from 'node:fs'

const folder = process.argv[2]
const size = 'wasm_rt_local_memory_size = (&instance->w2c_memory)->size;'
const address = 'wasm_rt_local_memory_base = (&instance->w2c_memory)->data;'
const change = (name, edit) => writeFileSync(`${folder}/${name}`, edit(readFileSync(`${folder}/${name}`, 'utf8')))
let places = 0
for (const name of readdirSync(folder).filter(name => /^guest_\d+\.c$/.test(name))) change(name, text => {
  let kept = false, due = false, tries = []
  return text.split('\n').map((line, index) => {
    const code = line.trim(), indent = line.length - line.trimStart().length
    const wrong = why => { throw new Error(`${name}:${index + 1}: ${why}: ${code}`) }
    if (code === `uint8_t* const ${address}`) { kept = true; return line.replace(' const', '') }
    if (line === '}') { if (due || tries.length) wrong('the function ends too early'); kept = false; return line }
    if (due && code === size) { due = false; places += 1; return `${line} ${address}` }
    // Between such a place and the reading. A try that hands an exception on leaves for another catch or function.
    const passes = !code || code.startsWith('#') || /^(\w+_catch:;|wasm_rt_segue_write_base\(.*\);|wasm_rt_set_unwind_target\(\w+\);)$/.test(code)
    if (due && /^(goto \w+_catch|wasm_rt_throw\(\));$/.test(code)) due = false
    else if (due && !passes) wrong('the address is not read again')
    if (!due && /^\w+_catch:;$/.test(code)) wrong('a jump into a catch that does not read')
    if (code.includes('wasm_rt_local_memory_base') && !kept && !code.startsWith('#')) wrong('an address of another kind')
    if (/^if \(!wasm_rt_try\(/.test(code)) tries.push(indent)
    else if (code === '} else {' && tries.at(-1) === indent) { tries.pop(); due = true }
    else if (kept && /\b(w2c_\w+|CALL_INDIRECT|wasm_rt_grow_memory)\(/.test(code)) {
      if (!/^(\w+ = )?(w2c_\w+|CALL_INDIRECT|wasm_rt_grow_memory)\(.*\);$/.test(code)) wrong('a call of another form')
      due = true
    }
    return line
  }).join('\n')
})
const only = 'WASM_RT_USE_LOCAL_MEMORY_BASE_SIZE && WASM_RT_USE_MMAP &&'
change('guest-impl.h', text => {
  if (text.split(only).length !== 2) throw new Error('The translator keeps the address under another condition')
  return text.replace(only, 'WASM_RT_USE_LOCAL_MEMORY_BASE_SIZE &&')
})
console.log(`The address of the memory is read again in ${places} places`)
