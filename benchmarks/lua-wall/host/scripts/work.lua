json = require 'json'

function nothing() return 1 end

function arithmetic()
    local value = 0
    for i = 1, 1000000 do value = (value * 3 + i) % 1000003 end
    return value
end

-- A status window: a template with fields, filled for a list of people, and escaped.
local template = '<div class="row {{class}}"><span>{{name}}</span><progress value="{{hp}}" max="100"></progress><p>{{note}}</p></div>'
local escapes = { ['&'] = '&amp;', ['<'] = '&lt;', ['>'] = '&gt;', ['"'] = '&quot;' }
function html()
    local parts = {}
    for i = 1, 500 do
        local row = { class = i % 2 == 0 and 'even' or 'odd', name = 'Person ' .. i, hp = tostring(i % 101), note = 'likes "tea" & <b>cake</b> ' .. i }
        parts[#parts + 1] = (template:gsub('{{(%w+)}}', function(name) return (row[name]:gsub('[&<>"]', escapes)) end))
    end
    local page = table.concat(parts, '\n')
    local count = select(2, page:gsub('<div', '<section'))
    return #page + count
end

local record = { title = 'inventory', items = {} }
for i = 1, 400 do record.items[i] = { id = i, name = 'item "' .. i .. '"', price = i * 1.5, tags = { 'a', 'b', 'line\nbreak' }, kept = i % 3 == 0 } end
function json_case()
    local text = json.encode(record)
    local back = json.decode(text)
    return #text + #back.items
end

function calls()
    local total = 0
    for i = 1, 2500 do
        setChatVar('id', 'key' .. i % 10, tostring(i))
        total = total + tonumber((getChatVar('id', 'key' .. i % 10)))
    end
    return total
end

function states()
    local value, total = { name = 'state', list = { 1, 2, 3, 4, 5, 6, 7, 8 }, flags = { a = true, b = false }, text = ('x'):rep(200) }, 0
    for i = 1, 500 do value.turn = i; total = total + echoState('id', 'state', value).turn end
    return total
end

function full_chat()
    local rows = getFullChat('id')
    local size = 0
    for i = 1, #rows do size = size + #rows[i].data end
    return size
end

function one_chat()
    local size = 0
    for i = 0, 200 do size = size + #getChat('id', i).data end
    return size
end

local big = ('0123456789abcdef'):rep(65536)
function big_value()
    setChatVar('id', 'big', big)
    return #getChatVar('id', 'big')
end

function objects()
    local kept = {}
    for i = 1, 100000 do kept[i % 5000 + 1] = { i, name = 'n' .. i % 100, next = kept[i % 97 + 1] and true } end
    return #kept
end

function promises()
    local total = 0
    for i = 1, 100 do
        total = total + #(alertInput('id', 'question'):await())
        total = total + #(request('id', 'https://example.invalid/', {}):await())
    end
    return total
end

function matches()
    local text, count = ('The quick brown fox, 12 apples and 7 "pears"; '):rep(200), 0
    for word in text:gmatch('%a+') do count = count + #word end
    for _ = 1, 20 do if text:find('(%d+)%s+(%a+)s and') then count = count + 1 end end
    return count + select(2, text:gsub('%s+', ' '))
end

function seen()
    local function long() local sum = 0 for i = 1, 20000 do sum = sum + i end return sum end
    local entry, main = coroutine.running()
    local function state(co) return coroutine.status(co) .. (coroutine.isyieldable() and '+' or '-') end
    local seen = { tostring(main), state(entry) }
    local child
    child = coroutine.create(function(...)
        long()
        seen[#seen + 1] = state(entry) .. state(child) .. tostring(coroutine.running() == child) .. select('#', ...)
        local got = table.pack(coroutine.yield(long(), nil, 'two'))
        long()
        seen[#seen + 1] = state(child) .. got.n .. tostring(got[1])
        coroutine.wrap(function() long() seen[#seen + 1] = state(child) .. state(entry) end)()
        string.gsub('a', '.', function() long() seen[#seen + 1] = state(child) end)
        return long()
    end)
    local first = table.pack(coroutine.resume(child, 1, nil))
    long()
    seen[#seen + 1] = first.n .. tostring(first[1]) .. first[2] .. tostring(first[3]) .. first[4] .. state(child)
    local last = table.pack(coroutine.resume(child, 'back', nil, nil))
    seen[#seen + 1] = last.n .. tostring(last[1]) .. last[2] .. state(child)
    long()
    seen[#seen + 1] = state(entry) .. tostring(coroutine.running() == entry)
    return table.concat(seen, ' ')
end

function endless() while true do end end
function endless_child() local child = coroutine.create(endless); while true do coroutine.resume(child) end end
function endless_nested() coroutine.wrap(function() coroutine.wrap(endless)() end)() end
function endless_protected() while true do pcall(endless) end end
function endless_gsub() string.gsub('a', '.', endless) end
function endless_sort() table.sort({ 3, 2, 1 }, endless) end
function endless_index() return setmetatable({}, { __index = endless }).x end
function endless_finalizer() setmetatable({}, { __gc = endless }); collectgarbage() end
function endless_yield() while true do coroutine.yield() end end
function endless_match() local text = ('a'):rep(3000); while true do string.find(text, ('a-'):rep(8) .. 'b') end end
function endless_calls() while true do getChatVar('id', 'key') end end
function endless_memory() while true do local t = {}; for i = 1, 1000 do t[i] = { i } end end end

function use_up_memory()
    local kept = {}
    for i = 1, 1e9 do kept[i] = ('x'):rep(1000) .. i end
end
function recurse() return 1 + recurse() end
function recurse_protected()
    local function deeper(level) local good, value = pcall(deeper, level + 1); return good and value or level end
    return deeper(1) > 50 and 1 or 0
end
function recurse_replace()
    local function deeper(level) return (('x'):gsub('x', function() return deeper(level + 1) end)) end
    return deeper(1)
end
function recurse_coroutines()
    local function deeper(level) return coroutine.wrap(deeper)(level + 1) end
    return deeper(1)
end
function recurse_source() local made, message = load(('('):rep(100000) .. '1'); return made and 1 or message end
function recurse_sort()
    local function deeper(level) local list = { 3, 2, 1 }; table.sort(list, function(a, b) deeper(level + 1); return a < b end) end
    return deeper(1)
end

function deep_protected()
    local deepest, sum = 0, 0
    local function deeper(level) deepest = level for i = 1, 50 do sum = sum + i end pcall(deeper, level + 1) end
    deeper(1)
    return deepest
end
function deep_protected_error()
    local function deeper(level) local good, value = pcall(deeper, level + 1) return good and value or tostring(value) end
    return deeper(1)
end
function deep_index()
    local deepest, sum, meta = 0, 0, {}
    local thing = setmetatable({}, meta)
    meta.__index = function(_, level) deepest = level for i = 1, 50 do sum = sum + i end return thing[level + 1] end
    pcall(function() return thing[1] end)
    return deepest
end
function deep_coroutines()
    local deepest, sum = 0, 0
    local function deeper(level) deepest = level for i = 1, 50 do sum = sum + i end coroutine.wrap(deeper)(level + 1) end
    pcall(deeper, 1)
    return deepest
end
function deep_replace()
    local deepest, sum = 0, 0
    local function deeper(level) deepest = level for i = 1, 50 do sum = sum + i end string.gsub('x', 'x', function() deeper(level + 1) end) end
    pcall(deeper, 1)
    return deepest
end
function deep_calls()
    local deepest = 0
    local function deeper(level) deepest = level return 1 + deeper(level + 1) end
    pcall(deeper, 1)
    return deepest
end
function top_level() return top end
