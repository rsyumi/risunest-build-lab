// Writes the synthetic cases of the Lua promise oracle (tests/fixtures/rust-core/lua/promises.cases.json). Add cases
// here, run `node benchmarks/rust-core-oracles/lua-promises.cases.mjs`, then regenerate the expected file with
// RUST_CORE_ORACLE_WRITE=1.
import { writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const text = String.raw

// `show` writes any Lua value as text that does not depend on the order or the address of anything.
const helper = text`
local function plain(value)
    return (tostring(value):gsub('[^%g ]', function(char) return ('\\%02x'):format(char:byte()) end))
end
local function key_text(key)
    local kind = type(key)
    if kind == 'string' then return 's:' .. plain(key) end
    if key ~= key then return 'nan' end
    if math.type(key) == 'integer' then return 'i:' .. ('%d'):format(key) end
    if kind == 'number' then return 'f:' .. ('%.17g'):format(key) end
    return kind .. ':' .. (kind == 'boolean' and tostring(key) or '')
end
function show(value, met)
    local kind = type(value)
    if kind == 'string' then return "'" .. plain(value) .. "'" end
    if kind == 'number' then return key_text(value) end
    if kind == 'userdata' then
        if value == null then return 'null' end
        if value == Promise.resolve(value) then return 'promise' end
        return 'error(' .. plain(value.message) .. ')'
    end
    if kind ~= 'table' then return kind == 'boolean' and tostring(value) or kind end
    met = met or { count = 0 }
    if met[value] then return '#' .. met[value] end
    met.count = met.count + 1
    met[value] = met.count
    local keys, names = {}, {}
    for key in next, value do
        local name = key_text(key)
        names[#names + 1] = name
        keys[name] = key
    end
    table.sort(names)
    for at, name in ipairs(names) do
        names[at] = '[' .. name .. ']=' .. show(rawget(value, keys[name]), met)
    end
    return (getmetatable(value) and 'object' or '') .. '{' .. table.concat(names, ' ') .. '}'
end
local function try(route, run)
    local ok, first, second = pcall(run)
    seen(route .. ' ' .. (ok and show(first) or 'raised ' .. show(first)) .. (second ~= nil and ' and ' .. show(second) or ''))
end
function routes(make)
    try('async', function() return async(make)():await() end)
    try('create', function() return Promise.create(function(resolve) resolve(make()) end):await() end)
    try('resolve', function() return Promise.resolve(make()):await() end)
    try('next', function() return Promise.resolve(1):next(function() return make() end):await() end)
    try('argument', function() return Promise.resolve(1):next(function() return make() end):next(function(value) return show(value) end):await() end)
    try('all', function() return Promise.all({ async(make)(), 'other' }):await()[1] end)
end
function failures(make)
    try('error', function() return async(function() error(make()) end)():await() end)
    try('reject', function() return Promise.create(function(resolve, reject) reject(make()) end):await() end)
    try('catch', function() return Promise.create(function(resolve, reject) reject(make()) end):catch(function(reason) return show(reason) end):await() end)
end
`

const cases = [{ id: 'helper', code: helper }]
/** `value` is a Lua expression, or statements that end with a `return` of their own. */
const make = value => /^(return|local)\b/.test(value) ? value : `return ${value}`
const value = (id, expression) => cases.push({ id: `value-${id}`, code: `onStart = async(function(id) routes(function() ${make(expression)} end) end)` })
const failure = (id, expression) => cases.push({ id: `failure-${id}`, code: `onStart = async(function(id) failures(function() ${make(expression)} end) end)` })
const script = (id, code) => cases.push({ id, code })
const handler = (id, body, head = '') => script(id, `${head}\nonStart = async(function(id)\n${body}\nend)`)
const plain = (id, body, head = '') => script(id, `${head}\nfunction onStart(id)\n${body}\nend`)

value('list', `{ 'a', 'b', 'c' }`)
value('map', `{ a = 1, b = 'x', c = true, d = false }`)
value('mixed', `{ 1, 2, a = 3 }`)
value('nested', `{ a = { b = { 1, { c = 2 } } }, list = { { x = 1 }, { x = 2 } } }`)
value('empty', `{}`)
value('empty-inside', `{ a = {}, list = { {}, {} } }`)
value('text-keys', `{ ['1'] = 'a' }`)
value('both-keys', `{ 'a', ['1'] = 'b' }`)
value('backwards', `local t = {} t[3] = 'c' t[2] = 'b' t[1] = 'a' return t`)
value('backwards-long', `local t = {} for i = 40, 1, -1 do t[i] = i end return t`)
value('forwards-long', `local t = {} for i = 1, 40 do t[i] = i end return t`)
value('removed', `local t = { 1, 2, 3, 4 } t[4] = nil t[2] = nil return t`)
value('holes', `{ 1, nil, 3 }`)
value('leading-nil', `{ nil, 2 }`)
value('trailing-nil', `{ 1, 2, nil }`)
value('from-zero', `{ [0] = 'a' }`)
value('one-high-key', `{ [3] = 'c' }`)
value('other-keys', `{ [1.5] = 'half', [true] = 'yes' }`)
value('float-key', `{ [1e300] = 'large', [0.1] = 'tenth', [-1] = 'below' }`)
value('large-keys', `{ [9007199254740993] = 'odd', [1e15] = 'round' }`)
value('shared', `local s = { n = 1 } return { a = s, b = s }`)
value('cyclic', `local s = { n = 1 } s.self = s return s`)
value('cyclic-list', `local s = {} s[1] = { s } return s`)
value('metatable', `return setmetatable({ hp = 5 }, { __index = { name = 'ada' }, __tostring = function() return 'hero' end })`)
value('key-metatable', `return { [setmetatable({}, { __tostring = function() return 'named' end })] = 1 }`)
value('functions', `{ f = function() return 1 end, n = 1 }`)
value('function', `return function() return 1 end`)
value('null', `null`)
value('null-inside', `{ a = null, list = { 1, null } }`)
value('json-null', `json.decode('{"a":null,"list":[1,null,3],"n":1.0}')`)
value('json-list', `json.decode('[1,2.5,"x",[],{}]')`)
value('nil', `nil`)
value('nothing', `return`)
value('several', `return 1, 2, 3`)
value('integers', `{ 1, 0, -1, 9007199254740992, 9007199254740993 }`)
value('whole-floats', `{ 1.0, 1e15, -0.0, 2.0 ^ 53 }`)
value('floats', `{ 2.5, 0.1, 1e-300, 1 / 3 }`)
value('integer-ends', `{ math.maxinteger - 1023, math.mininteger }`)
value('integer-end', `math.maxinteger`)
value('large-number', `1e300`)
value('large-number-inside', `{ damage = 1e19, less = -1e19 }`)
value('not-finite', `{ 1 / 0, -1 / 0 }`)
value('not-a-number', `{ 0 / 0 }`)
value('text-with-zero', text`{ 'a\0b', ['k\0x'] = 1 }`)
value('text-with-zero-alone', text`'a\0b'`)
value('broken-text', text`{ a = 'x\xffyzab', b = '\xc3(', c = '\xed\xa0\x80!', d = '\xf5\x80\x80\x80!', e = 'x\xc3' }`)
value('text', `{ name = '가나다', face = '😀', lines = 'a\\nb' }`)
value('long-text', `(('가나다라마바사'):rep(8) .. 'end')`)
value('long-cut-text', `('가나다라마바사'):rep(8):sub(2, 100)`)
value('coroutine', `coroutine.create(function() end)`)
value('promise-inside', `{ p = Promise.resolve(3) }`)
value('error-inside', `{ e = Error.create('inside') }`)
value('error', `Error.create('alone')`)
value('thenable', `{ ['then'] = function(resolve) resolve('given') end }`)
value('then-text', `{ ['then'] = 'later' }`)

failure('table', `{ code = 7, list = { 1 } }`)
failure('empty-table', `{}`)
failure('text', `'plain'`)
failure('number', `5`)
failure('zero', `0`)
failure('nil', `nil`)
failure('false', `false`)
failure('true', `true`)
failure('named', `return setmetatable({ code = 7 }, { __tostring = function() return 'named' end })`)
failure('error', `Error.create('made')`)

// What a copy still shares, and what it no longer does.
handler('copy-is-separate', `local kept = { n = 1 } local got = Promise.resolve(kept):await() got.n = 2 seen(show(kept) .. show(got) .. tostring(kept == got))`)
handler('copy-is-taken-at-once', `local kept = { n = 1 } local p = Promise.create(function(resolve) resolve(kept) end) kept.n = 2 seen(show(p:await()))`)
handler('copy-twice', `local p = Promise.resolve({ n = 1 }) local a, b = p:await(), p:await() a.n = 2 seen(show(b) .. tostring(a == b))`)
handler('shared-in-all', `local s = { n = 1 } local r = Promise.all({ s, s, { s } }):await() seen(show(r))`)
handler('all-in-all', `local r = Promise.all({ Promise.all({ 1, { 2 } }), Promise.resolve({}) }):await() seen(show(r))`)
handler('all-with-names', `seen(show({ pcall(Promise.all, { a = 1 }) }))`)
handler('all-empty', `seen(show({ pcall(Promise.all, {}) }))`)
handler('all-rejects', `local ok, e = pcall(function() return Promise.all({ 1, async(function() error({ code = 3 }) end)() }):await() end) seen(tostring(ok) .. show(e))`)
handler('returns-of-await', `seen(tostring(select('#', async(function() return 1, 2, 3 end)():await())) .. tostring(select('#', async(function() end)():await())))`)
handler('methods-are-lost', `local h = make():await() seen(tostring(h.name) .. tostring(h.hp)) local ok, e = pcall(function() return h:name() end) seen(tostring(ok) .. show(e))`,
    `local Hero = {} Hero.__index = Hero function Hero:name() return 'ada' end
local make = async(function() return setmetatable({ hp = 1 }, Hero) end)`)
handler('method-inside', `local h = make():await() local r = h.name(h) if type(r) == 'userdata' then r = r:await() end seen(show(r))`,
    `local make = async(function() return { hp = 1, name = function(self) return { 'ada', self.hp } end } end)`)
handler('function-result', `local f = make():await() seen(show(f(1, 2)))`, `local make = async(function() return function(a, b) return a + b end end)`)
handler('function-result-awaited', `local f = make():await() seen(show(f(1, 2):await()))`, `local make = async(function() return function(a, b) return a + b end end)`)
handler('function-arguments', `local f = make():await() local own = { n = 1 } wait(f(own, nil, 2.0)) seen(show(own))`,
    `function wait(r) if type(r) == 'userdata' and r ~= null then return r:await() end return r end
local make = async(function() return function(given, none, number) given.n = 2 seen(show(given) .. show(none) .. show(number)) end end)`)
handler('function-that-fails', `local f = make():await() local ok, e = pcall(function() local r = f() if type(r) == 'userdata' then r = r:await() end return r end) seen(tostring(ok) .. show(e))`,
    `local make = async(function() return function() error('inside') end end)`)

// Coroutines inside coroutines.
const inner = `local inner = async(function(n) return { value = n } end)`
handler('helper-in-helper', `local r = outer(2):await() seen(show(r))`, `${inner}
local outer = async(function(n) local one = inner(n):await() local two = inner(one.value + 1):await() return { one, two, last = two.value } end)`)
handler('helper-that-waits', `local r = outer(2):await() seen(show(r))`, `${inner}
local outer = async(function(n) local word = answer('word'):await() return { word = word, one = inner(n):await() } end)`)
handler('wrapped-coroutine', `local step = coroutine.wrap(function() local r = inner(4):await() coroutine.yield(r) return 'end' end)
local first = step() seen(type(first)) local second = step() seen(show(second)) seen(show(step()))`, inner)
handler('yield-to-a-helper', `local r = outer():await() seen(show(r))`, `local outer = async(function() local a = coroutine.yield({ 1 }) local b = coroutine.yield() return { tostring(a), tostring(b) } end)`)
handler('loop-of-helpers', `local sum = 0 for i = 1, 20 do sum = sum + inner(i):await().value end seen(tostring(sum))`, inner)
handler('await-in-protected-call', `local ok, r = pcall(function() return inner(1):await() end) seen(tostring(ok) .. show(r))`, inner)

// A handler that is not wrapped, and functions a promise calls, may wait in the app's own engine.
plain('plain-await', `local r = inner(3):await() seen(show(r))`, inner)
plain('plain-host-await', `local r = answer('word'):await() seen(show(r)) seen('after')`)
plain('plain-two-awaits', `seen(answer('one'):await()) seen(answer('two'):await())`)
plain('plain-await-fails', `seen('before') bad():await() seen('after')`, `local bad = async(function() error('inside') end)`)
plain('plain-await-table-failure', `local ok, e = pcall(function() return bad():await() end) seen(tostring(ok) .. show(e))`, `local bad = async(function() error({ code = 7 }) end)`)
plain('plain-returns-promise', `return answer('word'):next(function(word) seen(word) return false end)`)
plain('plain-returns-table', `seen('ran') return { 1 }`)
plain('plain-returns-false', `seen('ran') return false`)
plain('plain-await-in-coroutine', `local r = coroutine.wrap(function() return inner(1):await() end)() seen(type(r))`, inner)
plain('plain-await-in-sort', `local t = { 3, 1, 2 } local ok, e = pcall(table.sort, t, function(a, b) return less(a, b):await() end) seen(tostring(ok) .. show(e))`,
    `local less = async(function(a, b) return a < b end)`)
plain('plain-await-in-gsub', `local ok, e = pcall(string.gsub, 'ab', '.', function(c) return inner(c):await().value .. '!' end) seen(tostring(ok) .. show(e))`, inner)
plain('plain-yield', `coroutine.yield() seen('resumed')`)
plain('plain-create', `local r = Promise.create(function(resolve) resolve(inner(1):await()) end):await() seen(show(r))`, inner)
plain('plain-create-late', `local r = Promise.create(function(resolve) local word = answer('late'):await() resolve(word) end):await() seen(show(r))`)
handler('next-awaits', `seen(show(inner(1):next(function(v) return inner(v.value + 1):await() end):await()))`, inner)
handler('next-host-awaits', `seen(show(answer('a'):next(function(v) return v .. answer('b'):await() end):await()))`)
handler('catch-awaits', `seen(show(bad():catch(function() return answer('b'):await() end):await()))`, `local bad = async(function() error('inside') end)`)
handler('finally-awaits', `local r = inner(5):finally(function() seen('start') answer('b'):await() seen('end') end):await() seen(show(r))`, inner)
handler('create-awaits', `seen(show(Promise.create(function(resolve) resolve({ answer('c'):await() }) end):await()))`)
handler('create-fails', `local ok, e = pcall(function() return Promise.create(function() error('broken') end):await() end) seen(tostring(ok) .. show(e))`)
handler('resolver-is-kept', `local open local p = Promise.create(function(resolve) open = resolve end) open({ 1 }) seen(show(p:await()))`)

// Promises nobody waits for.
const forgotten = `local inner = async(function() return 1 end)
local outer = async(function(id) seen('early') inner():await() seen('late') end)`
handler('forgotten-helper', `outer(id) seen('end')`, forgotten)
plain('forgotten-helper-plain', `outer(id) seen('end')`, forgotten)
handler('forgotten-helper-then-await', `outer(id) answer('x'):await() seen('end')`, forgotten)
handler('forgotten-next', `inner():next(function() seen('late') end) seen('end')`, forgotten)
handler('forgotten-host', `answer('x'):next(function(word) seen(word) end) seen('end')`)
handler('forgotten-host-await', `async(function() local word = answer('x'):await() seen(word) end)() seen('end')`)
handler('forgotten-failure', `async(function() error('unseen') end)() seen('end')`)
handler('forgotten-many', `for i = 1, 5 do outer(id) end seen('end')`, forgotten)

// Mistakes, which must not end more than the script.
handler('create-without-function', `local ok, e = pcall(Promise.create) seen(tostring(ok) .. type(e)) ok, e = pcall(Promise.create, 'x') seen(tostring(ok) .. type(e))`)
handler('resolve-without-value', `seen(show(Promise.resolve():await())) seen(show(Promise.resolve(nil):await()))`)
handler('next-without-function', `seen(show(inner(1):next():await())) seen(show(inner(1):next('x'):await()))`, inner)
handler('create-without-function-text', `local t = {} for _, given in ipairs({ 'x', 5, true, {}, { 1 } }) do local ok, e = pcall(Promise.create, given) t[#t + 1] = show(e) end
local ok, e = pcall(Promise.create) t[#t + 1] = show(e) ok, e = pcall(Promise.create, nil) t[#t + 1] = show(e) seen(table.concat(t, '|'))`)
handler('await-of-a-value', `local ok, e = pcall(function() local v = 5 return v:await() end) seen(tostring(ok))`)
handler('await-called-with-a-table', `local await = inner(1).await local ok, e = pcall(await, {}) seen(tostring(ok) .. show(e))`, inner)
handler('never-settles', `seen('before') Promise.create(function() end):await() seen('after')`)
script('await-while-loading', `seen(show(answer('top'):await())) seen('loaded')\nonStart = async(function() seen('ran') end)`)
script('helper-while-loading', `${inner}\nlocal kept = inner(9):await() seen(show(kept))\nonStart = async(function() seen(show(kept)) end)`)
script('helper-forgotten-while-loading', `${forgotten}\nouter() seen('loaded')\nonStart = async(function() seen('ran') end)`)

// Nested protected calls end at the limit of nested C calls, in the top-level code and in a handler.
script('nested-protected-calls', `local deepest, sum = 0, 0
local function deeper(level) deepest = level for i = 1, 50 do sum = sum + i end pcall(deeper, level + 1) end
local function ended() deeper(1) return deepest > 150 and deepest < 250 and 'ended' or tostring(deepest) end
seen(ended())
onStart = async(function() seen(ended()) end)`)

writeFileSync(fileURLToPath(new URL('../../tests/fixtures/rust-core/lua/promises.cases.json', import.meta.url)),
    `${JSON.stringify({ schema: 1, cases }, null, 1)}\n`)
