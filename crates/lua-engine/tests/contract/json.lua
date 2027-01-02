-- Compares the JSON library that `require` gives with the same file loaded as any other chunk. The engine may answer calls of
-- the first one itself, and never those of the second. The script may replace each function below, so all of them are kept.
local type, ipairs, tostring, pcall, error, assert, select, next, rawlen = type, ipairs, tostring, pcall, error, assert, select, next, rawlen
local concat, format, gmatch, char, rep, sub = table.concat, string.format, string.gmatch, string.char, string.rep, string.sub
local math_type, huge, collectgarbage, setmetatable = math.type, math.huge, collectgarbage, setmetatable
local globals, require, loadfile = _G, require, loadfile
local engine, library = require('json'), loadfile('json.lua')()

-- All that a script can find out about a value: also the order of `pairs`, and the length of a list with holes.
local function look(value, out, depth)
    local kind = type(value)
    if kind == 'table' and depth < 200 then
        out[#out + 1] = '{#' .. rawlen(value)
        for key, item in next, value do
            out[#out + 1] = ' '
            look(key, out, depth + 1)
            out[#out + 1] = '='
            look(item, out, depth + 1)
        end
        out[#out + 1] = '}'
    elseif kind == 'number' then
        out[#out + 1] = math_type(value) .. ' ' .. format('%a', value)
    elseif kind == 'string' then
        out[#out + 1] = format('%q', value)
    else
        out[#out + 1] = (kind == 'boolean' or kind == 'nil') and tostring(value) or kind
    end
end
local function shown(...)
    local out = {}
    for i = 1, select('#', ...) do look((select(i, ...)), out, 0) out[#out + 1] = ';' end
    return concat(out)
end

local function differ(name, seen, wanted)
    if seen ~= wanted then error(name .. ': ' .. sub(seen, 1, 400) .. '\n instead of ' .. sub(wanted, 1, 400), 0) end
end
-- `make` makes the value anew for each library, as a call can change what `#` finds later. Returns whether both gave a result.
local function compare(name, method, make)
    local ours, theirs = make(), make()
    local ok, result = pcall(engine[method], ours)
    differ(name, shown(ok, result), shown(pcall(library[method], theirs)))
    differ(name .. ', afterwards', shown(ours), shown(theirs))
    return ok
end

-- How many bytes a call leaves behind. With so much in use no collection is due before the call ends. The call before it
-- brings the stack to its size.
in_use = rep('x', 1 << 23)
local function left(call, make)
    pcall(call, make())
    local value = make()
    collectgarbage()
    local before = collectgarbage('count')
    pcall(call, value)
    return (collectgarbage('count') - before) * 1024
end
-- Whether the engine answers. Then the tables are missing that the library makes for its work.
local function answered(method, make) return left(library[method], make) - left(engine[method], make) > 2000 end

-- Values that make the library leave much behind, whatever stands before them.
local function padded(make)
    return function()
        local list = { make() }
        for i = 1, 50 do list[#list + 1] = { i } end
        return list
    end
end
local function escapes(text) return function() return '[' .. text .. rep(',"\\n"', 50) .. ']' end end

local function nested(depth, value)
    for _ = 1, depth do value = { value } end
    return value
end
local function filled(table, ...)
    for i = 1, select('#', ...), 2 do table[select(i, ...)] = (select(i + 1, ...)) end
    return table
end
local every = {}
for byte = 0, 255 do every[#every + 1] = char(byte) end
every = concat(every)

-- The engine answers these.
local plain_values = {
    ['nothing'] = function() return {} end,
    ['booleans'] = function() return { true, false } end,
    ['integers'] = function() return { 0, -0, 7, -7, 99999999999999, -99999999999999, 100000000000000, -100000000000000,
        123456789012345678, math.maxinteger, math.mininteger, 1 << 53 } end,
    ['floats'] = function() return { 0.0, -0.0, 1.0, -1.0, 1.5, 0.1, 1 / 3, 1e14, 1e15, 99999999999999.0, 99999999999999.5, 1e100, 5e-324,
        2^63, -2^63, 1.7976931348623157e308, 123456789.123456789 } end,
    ['every byte'] = function() return every end,
    ['a zero byte'] = function() return 'a\0b' end,
    ['short texts'] = function() return { '', 'a', '"', '\\', '/', '\127', '\255\254', '가😀' } end,
    ['a long text'] = function() return rep('a "quoted" line\n', 5000) end,
    ['an escape at each place of eight'] = function()
        local list = {}
        for _, odd in ipairs({ '\n', '\31', '"', '\\' }) do
            for length = 1, 17 do for place = 1, length do list[#list + 1] = rep('a', place - 1) .. odd .. rep('\200', length - place) end end
        end
        return list
    end,
    ['an object'] = function() return { b = 1, a = { 1, 2 }, ['a key with "quotes"'] = 'x', [''] = {} } end,
    ['many keys'] = function()
        local object = {}
        for i = 1, 300 do object['key ' .. i] = i end
        for i = 1, 300, 3 do object['key ' .. i] = nil end
        return object
    end,
    ['a list grown from its end'] = function()
        local list = {}
        for i = 40, 1, -1 do list[i] = i end
        return list
    end,
    ['a list that was longer'] = function()
        local list = {}
        for i = 1, 40 do list[i] = i end
        for i = 40, 9, -1 do list[i] = nil end
        return list
    end,
    ['a table twice'] = function() local twice = { 1 } return { twice, twice, { twice } } end,
    ['100 tables in each other, with the list around them'] = function() return nested(99, 1) end,
}
local plain_texts = {
    ['literals'] = 'true,false,null,{"a":true,"b":null},[null,1,null]',
    ['integers'] = '0,-0,00,007,-7,123456789012345678,-123456789012345678,1234567890123456789,9223372036854775807,9223372036854775808,'
        .. '-9223372036854775808,-9223372036854775809,000000000000000000000000000000000001',
    ['floats'] = '0.0,-0.0,1.5,1e3,1E+3,1e-3,0.1,123456789.123456789,1e400,-1e400,5e-324,1.',
    ['numbers as Lua writes them'] = '0x10,0xA.8p1,-0x1,0xffffffffffffffffff,1\v',
    ['a number of 63 bytes'] = rep('1', 63),
    ['texts'] = '"","a","가😀","\127\128\255","' .. rep('long ', 5000) .. '"',
    ['escapes'] = [["\"\\\/\b\f\n\r\t","a\nb","\u0000\u0041\u00e9\u00E9\uac00\uffff","\ud83d\ude00\uD83D\uDE00"]],
    ['halves of a pair'] = [["\ud800","\udc00","\ud83d!","\ude00\ud83d","\ud83d\n","\udc00\u0041"]],
    ['an escape at each place of eight'] = (function()
        local list = {}
        for length = 1, 17 do for place = 1, length do list[#list + 1] = '"' .. rep('a', place - 1) .. '\\t' .. rep('b', length - place) .. '"' end end
        return concat(list, ',')
    end)(),
    ['a long text with escapes'] = '"' .. rep('a \\"quoted\\" line\\n', 20000) .. '","\\n"',
    ['commas at the end'] = '[1,],{"a":1,},[[],],{}',
    ['spaces'] = ' \t\r\n[ 1 , 2 ] , { "a" : 1 , "b" : [ ] } \n',
    ['a key twice'] = '{"a":1,"b":2,"a":3},{"a":1,"a":null},{"a":null,"a":1}',
    ['objects of each size'] = (function()
        local objects, members = {}, {}
        for i = 1, 20 do
            members[i] = '"name ' .. i .. '":' .. i
            objects[i] = '{' .. concat(members, ',') .. '}'
        end
        return concat(objects, ',')
    end)(),
    ['many keys'] = (function()
        local list = {}
        for i = 1, 200 do list[i] = '"key ' .. i % 150 .. '":' .. (i % 7 == 0 and 'null' or i) end
        return '{' .. concat(list, ',') .. '}'
    end)(),
    ['lists with holes'] = (function()
        local lists = {}
        for length = 1, 40 do
            local list = {}
            for i = 1, length do list[i] = (i * i + length) % 3 == 0 and 'null' or i end
            lists[length] = '[' .. concat(list, ',') .. ']'
        end
        return concat(lists, ',')
    end)(),
    ['100 tables in each other, with the list around them'] = rep('[', 99) .. rep(']', 99),
}

-- The library gets these.
local key_table, key_function = {}, print
local odd_values = {
    ['a circle'] = function() local circle = {} circle[1] = circle return circle end,
    ['a circle of two'] = function() local a, b = {}, {} a.b, b.a = b, a return a end,
    ['150 tables in each other'] = function() return nested(150, 1) end,
    ['a metatable'] = function() return setmetatable({ 1, 2 }, {}) end,
    ['a metatable with __index'] = function() return setmetatable({ 1 }, { __index = { 1, 2, 3 } }) end,
    ['a metatable with __pairs'] = function() return setmetatable({ a = 1 }, { __pairs = function() return next, { b = 2 } end }) end,
    ['a metatable with __len'] = function() return setmetatable({ 1, 2 }, { __len = function() return 7 end }) end,
    ['a hole'] = function() return { 1, nil, 3 } end,
    ['a list and a name'] = function() return { 1, 2, a = 3 } end,
    ['a list from zero'] = function() return filled({}, 0, 'a', 1, 'b', 2, 'c') end,
    ['a list with a negative key'] = function() return filled({}, 1, 'a', -1, 'b') end,
    ['a hole and a key before the list'] = function() return filled({ 'a', nil, 'b' }, -1, 'c') end,
    ['a list as long as its last number, with holes'] = function() return filled({ 'a', nil, 'b' }, 7, 'c') end,
    ['a list with a fraction'] = function() return filled({}, 1, 'a', 1.5, 'b') end,
    ['a list with a far key'] = function() return filled({}, 1, 'a', 1 << 40, 'b') end,
    ['no first place'] = function() return filled({}, 2, 'a', 3, 'b') end,
    ['a name and a number'] = function() return filled({}, 'a', 1, 7, 2) end,
    ['a boolean key'] = function() return filled({}, true, 1) end,
    ['a table key'] = function() return filled({}, key_table, 1) end,
    ['a function'] = function() return key_function end,
    ['a thread'] = function() return coroutine.create(key_function) end,
    ['a userdata'] = function() return null end,
    ['NaN'] = function() return 0 / 0 end,
    ['infinity'] = function() return huge end,
    ['minus infinity'] = function() return -huge end,
}
local odd_texts = {
    ['not a number'] = '-', ['another number'] = '1-1', ['a number and more'] = '1 12', ['no number'] = '.5', ['a word'] = 'nul',
    ['a longer word'] = 'nulls', ['a word in capitals'] = 'True', ['no value'] = ',', ['two commas'] = '[1,,2]', ['a zero byte'] = '1\0',
    ['a space that is none'] = '\v1', ['a number of 64 bytes'] = rep('1', 64), ['a word of infinity'] = '-inf',
    ['no key'] = '{1:2}', ['a key without its first quote'] = '{1a":2}', ['no colon'] = '{"a" 1}', ['no value after the colon'] = '{"a":}', ['a comma in an object'] = '{,}',
    ['the other bracket'] = '[1}', ['the other brace'] = '{"a":1]', ['150 tables in each other'] = rep('[', 150) .. rep(']', 150),
    ['no comma in an object'] = '{"a":true 1"b":2}', ['another sign than the colon'] = '{"a" 11}',
    ['a control character'] = '"a\nb"', ['a control character for the end'] = '"a\n', ['a zero byte in a text'] = '"a\0b"', ['a control character after an escape'] = '"\\na\1"',
    ['an unknown escape'] = '"\\x"', ['a short escape'] = '"\\u12"', ['no digits'] = '"\\u12G4"', ['a pair of other things'] = '"\\ud83d\\u0041"',
    ['a pair of two first halves'] = '"\\ud83d\\ud83d"', ['a pair with a wrong second half'] = '"\\ud800\\ue000"',
}
local whole_texts = { '', ' ', '[', '[1', '[1,', '{', '{"a"', '{"a":', '{"a":1', '"', '"a', '"\\', '"\\u', '"\\"', 'x', '1 x', '[] []', ']', '\0', '\239\187\191[]' }

local function constant(value) return function() return value end end
function plain()
    for name, make in next, plain_values do
        assert(compare(name, 'encode', make), name)
        compare(name .. ', in a list', 'encode', padded(make))
        assert(answered('encode', padded(make)), name .. ': the library has encoded it')
    end
    -- What `#` finds in a list that was longer, and gets one or two holes after the call.
    for length = 1, 16 do for cut = 1, length do
        for hole = 1, cut do for another = hole, cut do
            local found = {}
            for i, either in ipairs({ engine, library }) do
                local list = {}
                for place = 1, length do list[place] = place end
                for place = length, cut + 1, -1 do list[place] = nil end
                either.encode(list)
                list[hole], list[another] = nil, nil
                found[i] = #list
            end
            differ(format('a list of %d, cut to %d, without %d and %d', length, cut, hole, another), shown(found[1]), shown(found[2]))
        end end
    end end
    for name, text in next, plain_texts do
        assert(compare(name, 'decode', escapes(text)), name)
        assert(answered('decode', escapes(text)), name .. ': the library has decoded it')
        for value in gmatch(text, '[^,]+') do compare(value, 'decode', constant(value)) end
    end
    for _, value in ipairs({ true, 7, 'text', 1.5 }) do compare('a value alone', 'encode', constant(value)) end
    compare('nil', 'encode', constant(nil))
    return true
end
function odd()
    for name, make in next, odd_values do
        compare(name, 'encode', make)
        compare(name .. ', in a list', 'encode', padded(make))
        assert(not answered('encode', padded(make)), name .. ': the engine has encoded it')
    end
    for name, text in next, odd_texts do
        compare(name, 'decode', constant(text))
        compare(name .. ', in a list', 'decode', escapes(text))
        assert(not answered('decode', escapes(text)), name .. ': the engine has decoded it')
    end
    for _, text in ipairs(whole_texts) do compare(format('%q', text), 'decode', constant(text)) end
    for _, value in ipairs({ 7, true, {}, print }) do compare('no text', 'decode', constant(value)) end
    compare('no text', 'decode', constant(nil))
    return true
end

-- Values and texts by chance, most of them with something odd in few of their places.
local seed = 0
local function random(n)
    seed = (seed * 1103515245 + 12345) % 2147483648
    return (seed >> 8) % n + 1
end
local pieces = { 'a', 'word ', ' ', '\\"', '\\\\', '\\/', '\\b', '\\f', '\\n', '\\r', '\\t', '\\u0041', '\\u00e9', '\\uAC00', '\\ud83d\\ude00',
    '\\ud800', '\\udc00', '\\u0000', '가', '😀', '\127', '\255', '{', ']', ',', ':', 'long enough for eight' }
local odd_pieces = { '\\ud83d\\u0041', '\\u12', '\\x', '\\', '\0', '\1', '\31', '\n', '"' }
local scalars = { '0', '-1', '1.5', '1e3', '-0', '-0.0', '12345678901234567890', '0x10', '1.', 'true', 'false', 'null', 'null', '[]', '{}' }
local odd_scalars = { '.5', 'nul', '+1', '-', '', 'inf', '1e', "'a'" }
local marks = { '"', '\\', '{', '}', '[', ']', ',', ':', ' ', 'u', '0', '\0', '\31', '\200' }
local function one(list, others, odds) return odds > 0 and random(odds) == 1 and others[random(#others)] or list[random(#list)] end
local function made_text(odds)
    local parts = {}
    for i = 1, random(6) - 1 do parts[i] = one(pieces, odd_pieces, odds) end
    return '"' .. concat(parts) .. '"'
end
local function space() return random(6) == 1 and one({ ' ', '\n', '\t', '\r', '  ' }, nil, 0) or '' end
local function text_of_value(depth, odds)
    local kind = random(depth > 3 and 2 or 5)
    if kind == 1 then return made_text(odds) end
    if kind == 2 then return one(scalars, odd_scalars, odds) end
    local items = {}
    for i = 1, random(7) - 1 do
        local item = text_of_value(depth + 1, odds)
        items[i] = space() .. (kind < 5 and item or '"' .. char(96 + random(4)) .. '"' .. space() .. ':' .. space() .. item) .. space()
    end
    local comma = #items > 0 and random(8) == 1 and ',' or ''
    return (kind < 5 and '[' or '{') .. concat(items, ',') .. comma .. (kind < 5 and ']' or '}')
end
local function changed(text)
    local place, action = random(#text + 1), random(3)
    if action == 1 then return sub(text, 1, place - 1) .. sub(text, place + 1) end
    return sub(text, 1, place - 1) .. marks[random(#marks)] .. sub(text, action == 2 and place or place + 1)
end
local numbers = { 0, 1, -1, 255, 1 << 40, math.mininteger, 0.0, -0.0, 0.5, 1e14, 1e15, 1e300, -2.5e-7 }
local strings = { '', 'a', 'key', 'a longer text with "quotes" and\nlines', '\0', '\31', '가', '\255', '\\' }
local odd_things = { 0 / 0, huge, -huge, key_function, null }
local function made_value(depth, odds)
    local kind = random(depth > 3 and 3 or 6)
    if kind == 1 then return one(numbers, odd_things, odds) end
    if kind == 2 then return strings[random(#strings)] end
    if kind == 3 then return random(2) == 1 end
    local made, count = {}, random(8) - 1
    for i = 1, count do
        local key = kind < 6 and i or strings[random(#strings)] .. random(5)
        if odds > 0 and random(odds) == 1 then key = one({ 0, -1, 1.5, i + 2, 'name', true }, nil, 0) end
        made[key] = made_value(depth + 1, odds)
    end
    for _ = 1, random(4) - 1 do made[kind < 6 and #made or strings[random(#strings)] .. random(5)] = nil end
    if odds > 0 and random(odds * 2) == 1 then setmetatable(made, {}) end
    return made
end
function by_chance()
    local good, bad = 0, 0
    for i = 1, 3000 do
        -- Every second one has nothing odd.
        local odds = i % 2 * 20
        local function value() seed = i return made_value(0, odds) end
        seed = i
        local text = text_of_value(0, odds)
        if odds > 0 and random(3) == 1 then text = changed(text) end
        for _, ok in ipairs({ compare('value ' .. i, 'encode', value), compare('text ' .. i, 'decode', constant(text)) }) do
            if ok then good = good + 1 else bad = bad + 1 end
        end
    end
    return good > 1000 and bad > 300
end

-- All that the library looks up while it works, and an input that makes it do so.
local texts_of = getmetatable('')
local looked_up = {
    { globals, 'type', 'encode', { 1 } }, { globals, 'rawget', 'encode', { 1 } }, { globals, 'next', 'encode', { a = 1 } },
    { globals, 'pairs', 'encode', { 1 } }, { globals, 'pairs', 'encode', { a = 1 } }, { globals, 'ipairs', 'encode', { 1 } },
    { table, 'insert', 'encode', { 1 } }, { table, 'concat', 'encode', { 1 } }, { string, 'gsub', 'encode', 'a' }, { string, 'byte', 'encode', '\1' },
    { string, 'format', 'encode', '\1' }, { string, 'format', 'encode', 5 }, { globals, 'error', 'encode', print },
    { string, 'sub', 'decode', '1' }, { string, 'find', 'decode', '"a"' }, { string, 'byte', 'decode', '"a"' }, { table, 'concat', 'decode', '"\\n"' },
    { string, 'match', 'decode', '"\\u0041"' }, { globals, 'tonumber', 'decode', '1' }, { globals, 'tonumber', 'decode', '"\\u0041"' },
    { math, 'floor', 'decode', '"\\u00e9"' }, { string, 'char', 'decode', '"\\u0041"' }, { globals, 'error', 'decode', 'x' },
}
function replaced()
    for _, case in ipairs(looked_up) do
        local place, name, method, input = case[1], case[2], case[3], case[4]
        local original, calls = place[name], 0
        local function counted(library)
            calls = 0
            local ok, result = pcall(library[method], input)
            return calls .. ' calls, ' .. shown(ok, result)
        end
        place[name] = function(...) calls = calls + 1 return original(...) end
        local seen, wanted = counted(engine), counted(library)
        place[name] = original
        assert(sub(wanted, 1, 2) ~= '0 ', name .. ' is not looked up')
        differ(name .. ' of ' .. method, seen, wanted)
    end

    -- Other values, and other places to look in.
    local function changed(name, place, key, value)
        local original = place[key]
        place[key] = value
        local outcomes = {}
        for i, library in ipairs({ engine, library }) do
            outcomes[i] = shown(pcall(library.encode, { 1, 'a\1', { a = true } })) .. shown(pcall(library.decode, '[1,{"a\\u00e9":true}]'))
        end
        place[key] = original
        differ(name, outcomes[1], outcomes[2])
    end
    changed('a small math.huge', math, 'huge', 1)
    for _, name in ipairs({ 'type', 'next', 'tonumber', 'table', 'string', 'math' }) do changed('no ' .. name, globals, name, nil) end
    changed('another string', globals, 'string', { format = function() return 'own' end, char = function() return 'own' end })
    changed('another math', globals, 'math', { huge = huge, floor = function() return 7 end })
    changed('another table', globals, 'table', setmetatable({}, { __index = function(_, name) return function() return name end end }))
    changed('texts without methods', texts_of, '__index', nil)
    changed('texts with a function', texts_of, '__index', function(_, name) return function() return name == 'byte' and 34 or name end end)
    changed('texts with other methods', texts_of, '__index', { gsub = function() return 'own' end, sub = function() return '1' end })
    local original = type
    globals.type = nil
    setmetatable(globals, { __index = function(_, name) return name == 'type' and function() return 'nil' end or nil end })
    local seen, wanted = shown(pcall(engine.encode, { 1 })), shown(pcall(library.encode, { 1 }))
    setmetatable(globals, nil)
    globals.type = original
    differ('globals with a metatable', seen, wanted)

    -- What the library keeps when it is loaded.
    for name, value in next, { tostring = function() return 'own' end, pairs = function() return function() end end,
        select = function(n, ...) return n == '#' and 0 or select(n, ...) end } do
        local before = globals[name]
        globals[name] = value
        package.loaded.json = nil
        local again, plain = require('json'), loadfile('json.lua')()
        globals[name] = before
        for _, input in ipairs({ '[true,false]', '"\\n"', ' 1 ' }) do
            differ('loaded with another ' .. name, shown(pcall(again.decode, input)), shown(pcall(plain.decode, input)))
        end
        differ('loaded with another ' .. name, shown(pcall(again.encode, { true })), shown(pcall(plain.encode, { true })))
    end
    -- `json` is a table like any other.
    local encode = engine.encode
    engine.encode = function(value) return 'own ' .. encode(value) end
    differ('another encode', engine.encode({ 1 }), 'own [1]')
    engine.encode = encode
    package.loaded.json = engine
    assert(answered('encode', padded(constant(1))) and answered('decode', escapes('1')), 'the engine does not answer again')
    return true
end

-- Calls `work` in a finalizer, as soon as garbage is collected again. Only some allocations do that. The growth of a table does
-- not, but it counts: the first allocation after much of it collects everything.
local function soon(work)
    in_use = nil
    collectgarbage()
    setmetatable({}, { __gc = work })
end
local GROWTH = 1 << 18

-- A finalizer that uses the library too, and changes the list that is being encoded.
function finalizers_in_encode()
    local long = rep('a long text ', 200)
    local function encode(count, type_too)
        local victim, calls, after = {}, 0, nil
        for i = 1, count do victim[i] = { 'item ' .. i } end
        local before = library.encode(victim)
        soon(function()
            engine.decode(engine.encode({ 1, long .. '\n' }))
            for i = 1, count do victim[i] = { 'another ' .. i } end
            after = library.encode(victim)
            if type_too then globals.type = function(value) calls = calls + 1 return type(value) end end
        end)
        local grown = {}
        for i = 1, GROWTH do grown[i] = i end
        local encoded = engine.encode(victim)
        globals.type = type
        assert(after, 'no finalizer ran')
        return encoded, before, after, calls
    end
    -- The text of a short list is ready before anything is allocated.
    local encoded, before = encode(5)
    differ('a short list', encoded, before)
    -- Before a long one is read to its end, something is. Then everything that the finalizer did counts.
    local encoded, _, after = encode(200)
    differ('a long list', encoded, after)
    local encoded, _, after, calls = encode(200, true)
    differ('a long list and another type', encoded, after)
    assert(calls > 0, 'the other type is not noticed')
    return true
end

-- A finalizer that decodes while a text with escapes is decoded, between two of its parts.
function finalizers_in_decode()
    local function part(letter) return rep(letter, 3000) end
    local outer = '["' .. part('a') .. '\\n",' .. rep('1,', GROWTH) .. '"' .. part('b') .. '\\n","' .. part('c') .. '\\n"]'
    local inner, kept = '["\\n' .. part('e') .. '"' .. rep(',"' .. part('d') .. '"', 100) .. ']', nil
    soon(function() kept = engine.decode(inner) end)
    local decoded = engine.decode(outer)
    assert(kept, 'no finalizer ran')
    for i, wanted in next, { part('a') .. '\n', 1, [GROWTH + 1] = 1, [GROWTH + 2] = part('b') .. '\n', [GROWTH + 3] = part('c') .. '\n' } do
        differ('part ' .. i, shown(decoded[i]), shown(wanted))
    end
    differ('decoded in the finalizer', shown(kept), shown(library.decode(inner)))
    return true
end
