-- The globals a main-thread Wasmoon 1.16 engine created with injectObjects adds (Promise, Error, null), print,
-- `require` for the mounted files, and the parts of the standard libraries this VM does not open.
--
-- Promise values are held as JS holds them: undefined is nil, null is the null userdata, a table is the copy `to_js`
-- made when it entered JS, and any other Lua value stays as it was until it reaches Lua again, where `into_lua` converts
-- it as Wasmoon's pushValue would. A Lua function JS calls runs in a Lua thread of its own and may wait there.
local make_metatable, new_userdata, new_array, js_text, decline, is_entry, host_error, loaders, wait_until,
    engine_ms, read_date, elapsed, traceback, used_memory, packed, prepare_json = ...
local type, rawequal, rawget, select, tostring, tonumber, error, next, setmetatable =
    type, rawequal, rawget, select, tostring, tonumber, error, next, setmetatable
local math_type, tointeger, floor, fmod, huge = math.type, math.tointeger, math.floor, math.fmod, math.huge
local create, status, yield, close = coroutine.create, coroutine.status, coroutine.yield, coroutine.close
local sub, rep, find, gsub, gmatch, concat = string.sub, string.rep, string.find, string.gsub, string.gmatch, table.concat
local unpack = table.unpack
local weak = { __mode = 'k' }

-- Wasmoon's heap grows where this VM meets its memory limit, so an allocation failure is declined wherever Lua code
-- could catch it.
local make_error
-- An error a host function raised is the JS Error it threw.
local function lua_error(reason)
    local out_of_memory, message = host_error(reason)
    if out_of_memory then decline('lua-memory') end
    if message then return make_error(message) end
    return reason
end
local function caught(ok, ...)
    if ok then return ok, ... end
    return ok, lua_error((...))
end
local function loaded(chunk, ...)
    if chunk == nil then return chunk, lua_error((...)) end
    return chunk, ...
end
-- Each wrapped function is called through a local of its own name, which an argument error names.
local pcall = (function(pcall) return function(...) return caught(pcall(...)) end end)(pcall)
_G.pcall = pcall
xpcall = (function(xpcall)
    return function(...)
        local run, handler = ...
        if type(handler) ~= 'function' then return caught(xpcall(...)) end
        return caught(xpcall(run, function(reason) return handler(lua_error(reason)) end, select(3, ...)))
    end
end)(xpcall)
local resume = (function(resume) return function(...) return caught(resume(...)) end end)(coroutine.resume)
coroutine.resume = resume
load = (function(load) return function(...) return loaded(load(...)) end end)(load)

local null_meta = make_metatable('js_null')
local null_value = new_userdata('js_null')
null_meta.__index = function() return null_value end
null_meta.__tostring = function() return 'null' end
null_meta.__eq = function(left, right) return rawequal(left, right) end
null = null_value

-- Arrays JS built, with their length, and its plain objects.
local js_arrays = setmetatable({}, weak)
local js_objects = setmetatable({}, weak)

-- Wasmoon makes an Array of a table whose keys enumerate as 1..n, and of any other table an object with its keys as
-- text. Metatables stay behind, and `seen` keeps what one value holds twice.
local function copied(value, seen)
    local copy = seen[value]
    if copy then return copy end
    copy = {}
    seen[value] = copy
    local count, listed = 0, true
    for key in next, value do
        count = count + 1
        if key ~= count then listed = false break end
    end
    if listed and count > 0 then
        js_arrays[copy] = count
        for index = 1, count do
            local item = value[index]
            copy[index] = type(item) == 'table' and copied(item, seen) or item
        end
        return copy
    end
    local names = {}
    count, listed = 0, true
    for key in next, value do
        count = count + 1
        local name = tostring(key)
        names[count] = find(name, '[^\1-\127]') and js_text(name) or name
        if name ~= tostring(count) then listed = false end
    end
    listed = listed and count > 0
    if listed then js_arrays[copy] = count else js_objects[copy] = true end
    local at = 0
    for _, item in next, value do
        at = at + 1
        if type(item) == 'table' then item = copied(item, seen) end
        copy[listed and at or names[at]] = item
    end
    return copy
end

-- An argument as JS receives it: a missing one is undefined, a nil one is null.
local function to_js(present, value)
    if not present then return nil end
    if value == nil then return null_value end
    if type(value) == 'table' then return copied(value, {}) end
    return value
end

local function falsy(value)
    if value == nil or value == false or rawequal(value, null_value) then return true end
    local kind = type(value)
    if kind == 'number' then return value == 0 or value ~= value end
    if kind == 'string' then return js_text(value) == '' end
    return false
end

local into_lua

local error_meta = make_metatable('js_error')
-- Each Error's message, as it entered JS.
local messages = setmetatable({}, weak)
error_meta.__index = function(self, key)
    if key == 'message' then return into_lua(messages[self]) end
    return null_value
end
error_meta.__tostring = function(self) return into_lua(messages[self]) end
function make_error(message)
    local value = new_userdata('js_error')
    messages[value] = message
    return value
end
-- A JS function that throws raises its Error in Lua.
local function throw(message) error(make_error(message), 0) end

Error = {
    create = function(...)
        local message = to_js(select('#', ...) > 0, (...))
        if not falsy(message) and type(message) ~= 'string' then throw('message must be a string') end
        -- `new Error(message)`: String(message), and '' for undefined.
        if message == nil then return make_error('') end
        if type(message) == 'string' then return make_error(message) end
        if rawequal(message, null_value) then return make_error('null') end
        if message == false then return make_error('false') end
        if message ~= message then return make_error('NaN') end
        return make_error('0')
    end,
}

local promise_meta = make_metatable('js_promise')
-- Each crossing into Lua makes a new userdata; equality compares the promise it refers to.
local records = setmetatable({}, weak)
local function wrap(record)
    local value = new_userdata('js_promise')
    records[value] = record
    return value
end
local function record_of(value) return type(value) == 'userdata' and records[value] or nil end

-- lua_tonumberx, then lua_pushinteger(BigInt(value)) when Number.isInteger(value).
local function number_into_lua(value)
    if math_type(value) == 'integer' then value = value + 0.0 end
    if value ~= value or value == huge or value == -huge or value ~= floor(value) then return value end
    -- A 64-bit integer keeps the low bits.
    if value < -2 ^ 63 or value >= 2 ^ 63 then
        value = fmod(value, 2 ^ 64)
        if value >= 2 ^ 63 then value = value - 2 ^ 64 elseif value < -2 ^ 63 then value = value + 2 ^ 64 end
    end
    return tointeger(value)
end

local called_through_js
function into_lua(value, seen)
    local kind = type(value)
    if kind == 'nil' or kind == 'boolean' then return value end
    if kind == 'number' then return number_into_lua(value) end
    if kind == 'string' then return js_text(value) end
    if kind == 'userdata' then
        if rawequal(value, null_value) then return value end
        local record = records[value]
        if record then return wrap(record) end
        local message = messages[value]
        if message ~= nil then return make_error(message) end
    elseif kind == 'table' then
        seen = seen or {}
        if seen[value] then return seen[value] end
        local count = js_arrays[value]
        local made = new_array(count or 0)
        seen[value] = made
        if count then
            for index = 1, count do made[index] = into_lua(value[index], seen) end
        else
            for name, field in next, value do made[name] = into_lua(field, seen) end
        end
        return made
    elseif kind == 'function' then
        return called_through_js(value)
    end
    return value
end

-- A Lua error reaching JS: an Error with the error value's text as its message.
local function error_value(reason)
    local ok, message = pcall(tostring, reason)
    return make_error(ok and message or '(error object is a ' .. type(reason) .. ' value)')
end

local queue, head, tail = {}, 1, 0
local function enqueue(job) tail = tail + 1; queue[tail] = job end
local function new_record() return { state = 'pending', reactions = {} } end

local function settle(record, state, value)
    local reactions = record.reactions
    record.state, record.value, record.reactions = state, value, nil
    for index = 1, #reactions do
        local reaction = reactions[index]
        enqueue(function() reaction(state, value) end)
    end
end

local function subscribe(record, reaction)
    if record.state == 'pending' then
        record.reactions[#record.reactions + 1] = reaction
    else
        local state, value = record.state, record.value
        enqueue(function() reaction(state, value) end)
    end
end

-- The resolving function as Lua code calls it.
local function js_function(callback)
    return function(...) callback(to_js(select('#', ...) > 0, (...))) end
end

-- The timers `sleep` started in this invocation, each with its due time and the promise it settles with true.
local timers, timer_count = {}, 0
local function add_timer(due, yielded)
    local record = new_record()
    timer_count = timer_count + 1
    timers[timer_count] = { due = due, record = record, yielded = yielded }
    return record
end

-- What JS reads when the Lua thread of a call has ended: the first result, or the Error it throws.
local function finished(thread, ok, result)
    if not ok then close(thread)
    -- A key's `__tostring` may fail.
    else ok, result = pcall(to_js, true, result) end
    if ok then return true, result end
    return false, error_value(result)
end

local resolving
-- A Lua function called from JS with arguments already converted for Lua: its first result as JS reads it, a promise of
-- that when the function waits, or the Error JS receives when it throws.
local function call_from_js(callback, ...)
    local thread = create(callback)
    local ok, result = resume(thread, ...)
    if status(thread) == 'dead' then return finished(thread, ok, result) end
    local record = new_record()
    local resolve, reject = resolving(record)
    local function wait(yielded)
        -- JS goes on once the promise the thread yielded is settled, and in a later task when it yielded none.
        subscribe(record_of(yielded) or add_timer(engine_ms(), true), function(state, value)
            if state == 'rejected' then return reject(value) end
            local ok, result = resume(thread)
            if status(thread) ~= 'dead' then return wait(result) end
            ok, result = finished(thread, ok, result)
            if ok then resolve(result) else reject(result) end
        end)
    end
    wait(result)
    return true, wrap(record)
end

local function adopt(record, value)
    local other = record_of(value)
    if other == record then
        settle(record, 'rejected', make_error('Chaining cycle detected for promise #<Promise>'))
    elseif other then
        -- NewPromiseResolveThenableJob, then the reaction it registers.
        enqueue(function()
            local resolve, reject = resolving(record)
            subscribe(other, function(state, result)
                if state == 'fulfilled' then resolve(result) else reject(result) end
            end)
        end)
    elseif js_objects[value] and type(value['then']) == 'function' then
        enqueue(function()
            local resolve, reject = resolving(record)
            local ok, reason = call_from_js(value['then'], js_function(resolve), js_function(reject))
            if not ok then reject(reason) end
        end)
    else
        settle(record, 'fulfilled', value)
    end
end

function resolving(record)
    local done = false
    return function(value)
        if done then return end
        done = true
        adopt(record, value)
    end, function(reason)
        if done then return end
        done = true
        settle(record, 'rejected', reason)
    end
end

-- A 'user' handler is Lua code JS calls. Any other belongs to this file, and takes and returns values as JS holds them.
local function chain(record, on_fulfilled, on_rejected, mode)
    local derived = new_record()
    local resolve, reject = resolving(derived)
    subscribe(record, function(state, value)
        local handler
        if state == 'fulfilled' then handler = on_fulfilled else handler = on_rejected end
        if type(handler) ~= 'function' then
            if state == 'fulfilled' then resolve(value) else reject(value) end
            return
        end
        local ok, result
        if mode == 'user' then ok, result = call_from_js(handler, into_lua(value))
        else ok, result = pcall(handler, value) end
        if ok then resolve(result) else reject(result) end
    end)
    return derived
end

-- PromiseResolve.
local function resolved(value)
    local record = record_of(value)
    if record then return record end
    record = new_record()
    adopt(record, value)
    return record
end

local function finally(record, on_finally)
    if type(on_finally) ~= 'function' then return chain(record, on_finally, on_finally, 'user') end
    local function after(value, rejected)
        local ok, result = call_from_js(on_finally)
        if not ok then error(result, 0) end
        return wrap(chain(resolved(result), function()
            if rejected then error(value, 0) end
            return value
        end))
    end
    return chain(record, function(value) return after(value, false) end, function(reason) return after(reason, true) end)
end

-- A Lua function that went through JS: a call copies its arguments and its first result, and returns a promise.
function called_through_js(callback)
    return function(...)
        local arguments, count = { ... }, select('#', ...)
        for index = 1, count do arguments[index] = into_lua(to_js(true, arguments[index])) end
        local ok, result = call_from_js(callback, unpack(arguments, 1, count))
        if ok then return wrap(resolved(result)) end
        local record = new_record()
        settle(record, 'rejected', result)
        return wrap(record)
    end
end

local function self_record(self)
    local record = record_of(self)
    if record then return record end
    local given = to_js(true, self)
    if js_objects[given] and type(given['then']) == 'function' then return resolved(given) end
    throw('promise method called without self instance')
end

local run_next
promise_meta.__index = {
    next = function(self, on_fulfilled, on_rejected) return wrap(chain(self_record(self), on_fulfilled, on_rejected, 'user')) end,
    catch = function(self, on_rejected) return wrap(chain(self_record(self), nil, on_rejected, 'user')) end,
    finally = function(self, on_finally) return wrap(finally(self_record(self), on_finally)) end,
    await = function(self)
        local record = self_record(self)
        local state, value
        local awaiting = chain(chain(record, function(result) state, value = 'fulfilled', result end), nil,
            function(reason) state, value = 'rejected', reason end)
        if is_entry() then
            -- Source that is still loading waits here.
            while state == nil do run_next() end
        else
            yield(wrap(awaiting))
            while state == nil do yield() end
        end
        if state == 'rejected' then
            if falsy(value) then value = make_error('promise rejected with no error') end
            error(into_lua(value), 0)
        end
        return into_lua(value)
    end,
}
promise_meta.__eq = function(left, right)
    local record = records[left]
    return record ~= nil and record == records[right]
end

Promise = {
    create = function(...)
        local callback = to_js(select('#', ...) > 0, (...))
        if type(callback) ~= 'function' then
            -- V8 names the value in its TypeError.
            local named = 'undefined'
            if type(callback) == 'table' then named = js_arrays[callback] and '[object Array]' or '#<Object>'
            elseif callback ~= nil then named = tostring(into_lua(callback)) end
            throw('Promise resolver ' .. named .. ' is not a function')
        end
        local record = new_record()
        local resolve, reject = resolving(record)
        local ok, reason = call_from_js(callback, js_function(resolve), js_function(reject))
        if not ok then reject(reason) end
        return wrap(record)
    end,
    all = function(...)
        local list = to_js(select('#', ...) > 0, (...))
        local count = js_arrays[list]
        if not count then throw('argument must be an array of promises') end
        local result = new_record()
        local resolve, reject = resolving(result)
        local values, remaining = {}, count
        js_arrays[values] = count
        for index = 1, count do
            subscribe(resolved(list[index]), function(state, value)
                if state ~= 'fulfilled' then return reject(value) end
                values[index] = value
                remaining = remaining - 1
                if remaining == 0 then resolve(values) end
            end)
        end
        return wrap(result)
    end,
    resolve = function(...) return wrap(resolved(to_js(select('#', ...) > 0, (...)))) end,
}

-- The rest of the standard library as Wasmoon runs it, without its file system and its process.
local function bad_argument(index, name, message, level)
    error('bad argument #' .. index .. " to '" .. name .. "' (" .. message .. ')', level or 3)
end
-- luaL_checkinteger.
local function checked_integer(value, count, index, name)
    local number = tonumber(value)
    if not number then bad_argument(index, name, 'number expected, got ' .. (index > count and 'no value' or type(value)), 4) end
    return tointeger(number) or bad_argument(index, name, 'number has no integer representation', 4)
end

-- A read the host leaves unanswered has no zone to answer from.
local function date(read, value)
    local result = read_date(read, value)
    if result == nil then error('the clock is not available here', 0) end
    return result
end
local function now() return floor(date('now') / 1000) end
local day_ms <const> = 86400000.0

-- The days from the epoch to the first of a month, 0 for January.
local function day_number(year, month)
    year, month = year + month // 12, month % 12
    if month < 2 then year = year - 1 end
    local of_era = year % 400
    return year // 400 * 146097 + of_era * 365 + of_era // 4 - of_era // 100 + (153 * ((month + 10) % 12) + 2) // 5 - 719468
end
-- `struct tm` of an instant whose zone is `offset` milliseconds ahead of UTC, with a year of four digits.
local function broken_down(instant, offset)
    -- The getters of an invalid Date are NaN, which the C fields hold as 0.
    if instant ~= instant then return { year = 1900, month = 0, day = 0, hour = 0, min = 0, sec = 0, wday = 0, yday = 0, offset = 0 } end
    local seconds = floor((instant + offset) / 1000)
    local days, second = seconds // 86400, seconds % 86400
    local shifted = days + 719468
    local of_era = shifted % 146097
    local year = (of_era - of_era // 1460 + of_era // 36524 - of_era // 146096) // 365
    local of_year = of_era - (365 * year + year // 4 - year // 100)
    local month = (5 * of_year + 2) // 153
    local day = of_year - (153 * month + 2) // 5 + 1
    year = year + shifted // 146097 * 400 + (month < 10 and 0 or 1)
    return { year = year, month = (month + 2) % 12, day = day, hour = second // 3600, min = second // 60 % 60, sec = second % 60,
        wday = (days + 4) % 7, yday = days - day_number(year, 0), offset = offset }
end
-- `new Date(year, month, day, 0, 0, seconds)`.
local function local_instant(year, month, day, seconds)
    if year >= 0 and year <= 99 then year = year + 1900 end
    local written = (day_number(year, month) + day - 1) * day_ms + seconds * 1000.0
    if written > 8.65e15 or written < -8.65e15 then return 0 / 0 end
    return date('instant', written)
end
local function offset_at(instant) return instant == instant and date('offset', instant) or 0 end
-- The offsets of a year's January and July, the larger one first.
local function year_offsets(year)
    local january, july = offset_at(local_instant(year, 0, 1, 0)), offset_at(local_instant(year, 6, 1, 0))
    if january < july then return july, january end
    return january, july
end
local function local_time(instant)
    local tm = broken_down(instant, offset_at(instant))
    local summer, winter = year_offsets(tm.year)
    tm.isdst = summer ~= winter and tm.offset == summer
    return tm
end
local function set_fields(target, tm)
    target.year, target.month, target.day = tm.year, tm.month + 1, tm.day
    target.hour, target.min, target.sec = tm.hour, tm.min, tm.sec
    target.yday, target.wday, target.isdst = tm.yday + 1, tm.wday + 1, tm.isdst
end

local function padded(value, width, fill)
    local text = tostring(value)
    return rep(fill or '0', width - #text) .. text
end
-- The Monday that starts the first ISO week of a year.
local function first_week(year)
    local fourth = day_number(year, 0) + 3
    return fourth - (fourth + 3) % 7
end
local function week_year(tm)
    local day = day_number(tm.year, 0) + tm.yday
    if day < first_week(tm.year) then return tm.year - 1 end
    return day < first_week(tm.year + 1) and tm.year or tm.year + 1
end
local months = { 'January', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', 'October', 'November', 'December' }
local weekdays = { 'Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday' }
-- The conversions of Emscripten's `strftime`, which has its own readings of `%z` and `%Ec`. A string holds other conversions.
local conversions = {
    a = function(tm) return sub(weekdays[tm.wday + 1], 1, 3) end,
    A = function(tm) return weekdays[tm.wday + 1] end,
    b = function(tm) return sub(months[tm.month + 1], 1, 3) end,
    B = function(tm) return months[tm.month + 1] end,
    c = '%a %b %d %H:%M:%S %Y', D = '%m/%d/%y', F = '%Y-%m-%d', h = '%b', r = '%I:%M:%S %p', R = '%H:%M', T = '%H:%M:%S',
    x = '%m/%d/%y', X = '%H:%M:%S',
    C = function(tm) return padded(tm.year // 100, 2) end,
    d = function(tm) return padded(tm.day, 2) end,
    e = function(tm) return padded(tm.day, 2, ' ') end,
    g = function(tm) return sub(tostring(week_year(tm)), 3) end,
    G = week_year,
    H = function(tm) return padded(tm.hour, 2) end,
    I = function(tm) return padded((tm.hour + 11) % 12 + 1, 2) end,
    j = function(tm) return padded(tm.yday + 1, 3) end,
    m = function(tm) return padded(tm.month + 1, 2) end,
    M = function(tm) return padded(tm.min, 2) end,
    n = function() return '\n' end,
    p = function(tm) return tm.hour < 12 and 'AM' or 'PM' end,
    S = function(tm) return padded(tm.sec, 2) end,
    t = function() return '\t' end,
    u = function(tm) return tm.wday == 0 and 7 or tm.wday end,
    U = function(tm) return padded((tm.yday + 7 - tm.wday) // 7, 2) end,
    V = function(tm)
        return padded((day_number(tm.year, 0) + tm.yday - first_week(week_year(tm))) // 7 + 1, 2)
    end,
    w = function(tm) return tm.wday end,
    W = function(tm) return padded((tm.yday + 7 - (tm.wday + 6) % 7) // 7, 2) end,
    y = function(tm) return sub(tostring(tm.year), 3) end,
    Y = function(tm) return tm.year end,
    z = function(tm)
        local minutes = floor(tm.offset / 60000)
        local size = minutes < 0 and -minutes or minutes
        return (minutes < 0 and '-' or '+') .. sub('0000' .. size * 100 // 60 + size % 60, -4)
    end,
    Z = function() return 'GMT' end,
    ['%'] = function() return '%' end,
    Ec = function() return '%c' end,
}
for modifier, options in next, { E = 'CxXyY', O = 'deHImMSuUVwWy' } do
    for option in gmatch(options, '.') do conversions[modifier .. option] = conversions[option] end
end
local function converted(tm, conversion)
    if type(conversion) == 'function' then return conversion(tm) end
    return (gsub(conversion, '%%(%a)', function(option) return converted(tm, conversions[option]) end))
end

os = {
    clock = elapsed,
    time = function(parts)
        if parts == nil then return now() end
        if type(parts) ~= 'table' then bad_argument(1, 'time', 'table expected, got ' .. type(parts)) end
        local function field(name, default, delta)
            local value = parts[name]
            local number = tointeger(tonumber(value))
            if not number then
                if value ~= nil then error("field '" .. name .. "' is not an integer", 3) end
                return default or error("field '" .. name .. "' missing in date table", 3)
            end
            if number - delta > 2147483647 or number < delta - 2147483648 then error("field '" .. name .. "' is out-of-bound", 3) end
            return number
        end
        local year, month, day = field('year', nil, 1900), field('month', nil, 1), field('day', nil, 0)
        local hour, minute, second, isdst = field('hour', 12, 0), field('min', 0, 0), field('sec', 0, 0), parts.isdst
        local instant = local_instant(year, month - 1, day, hour * 3600 + minute * 60 + second)
        local tm = local_time(instant)
        if isdst ~= nil then
            isdst = not not isdst
            local summer, winter = year_offsets(tm.year)
            if isdst ~= (tm.offset == summer) then
                instant = instant + tm.offset - (isdst and summer or winter)
                tm = local_time(instant)
            end
            tm.isdst = isdst
        end
        set_fields(parts, tm)
        if instant ~= instant or instant == -1000 then error('time result cannot be represented in this installation', 2) end
        return floor(instant / 1000)
    end,
    date = function(...)
        local count, format, time = select('#', ...), ...
        if format == nil then format = '%c'
        elseif type(format) == 'number' then format = tostring(format)
        elseif type(format) ~= 'string' then bad_argument(1, 'date', 'string expected, got ' .. type(format)) end
        time = time == nil and now() or checked_integer(time, count, 2, 'date')
        local instant = time * 1000.0
        if instant > 8.64e15 or instant < -8.64e15 then instant = 0 / 0 end
        local tm
        if sub(format, 1, 1) == '!' then
            format, tm = sub(format, 2), broken_down(instant, 0)
            tm.isdst = false
        else
            tm = local_time(instant)
        end
        if format == '*t' then
            local parts = {}
            set_fields(parts, tm)
            return parts
        end
        local parts, count, at = {}, 0, 1
        while true do
            local start = find(format, '%', at, true)
            parts[count + 1] = sub(format, at, (start or 0) - 1)
            if not start then return concat(parts) end
            local option = sub(format, start + 1, start + 1)
            if option == 'E' or option == 'O' then option = sub(format, start + 1, start + 2) end
            local conversion = conversions[option]
            if not conversion then bad_argument(1, 'date', "invalid conversion specifier '%" .. sub(format, start + 1) .. "'") end
            parts[count + 2] = converted(tm, conversion)
            count, at = count + 2, start + 1 + #option
        end
    end,
    difftime = function(...)
        local count, left, right = select('#', ...), ...
        return checked_integer(left, count, 1, 'difftime') - checked_integer(right, count, 2, 'difftime') + 0.0
    end,
    -- The page's runtime makes these up.
    getenv = function(name)
        return ({ HOME = '/home/web_user', LOGNAME = 'web_user', PATH = '/', PWD = '/', USER = 'web_user' })[name]
    end,
}

-- Output goes where `print` writes.
local output = {}
local function write(first, ...)
    for index = 1, select('#', ...) do
        local kind = type((select(index, ...)))
        if kind ~= 'string' and kind ~= 'number' then bad_argument(index, 'write', 'string expected, got ' .. kind) end
    end
    return first
end
output.write = function(...) return write(...) end
output.flush = function() return output end
io = {
    stdout = output, stderr = output, write = function(...) return write(output, ...) end,
    -- The page's file system starts empty. A file a script writes there lives as long as its engine, and is not kept here.
    open = function(name) return nil, tostring(name) .. ': No such file or directory', 2 end,
}

debug = {
    traceback = function(...)
        local message, level = ...
        if type(message) == 'thread' then message, level = select(2, ...) end
        if message ~= nil and type(message) ~= 'string' and type(message) ~= 'number' then return message end
        local trace = traceback((tointeger(tonumber(level)) or 1) + 1)
        return message == nil and trace or message .. '\n' .. trace
    end,
}
-- Text-only chunks: raise Lua's error for a function it cannot dump.
if not packed then string.dump = function() error('unable to dump given function', 0) end end

-- The memory limit needs the collector, so only its reports follow the other options.
local collect = collectgarbage
local collector = { mode = 'incremental', running = true, setpause = 200, setstepmul = 100 }
collectgarbage = function(option, value)
    if option == nil or option == 'collect' then return collect('collect') end
    if option == 'count' then return used_memory() / 1024 end
    if option == 'step' then collect('collect') return true end
    if option == 'isrunning' then return collector.running end
    if option == 'stop' or option == 'restart' then
        collector.running = option == 'restart'
        return 0
    end
    if option == 'incremental' or option == 'generational' then
        local previous = collector.mode
        collector.mode = option
        return previous
    end
    if option == 'setpause' or option == 'setstepmul' then
        local previous = collector[option]
        -- Lua keeps a quarter of the value.
        collector[option] = (tointeger(tonumber(value)) or 0) // 4 * 4
        return previous
    end
    if type(option) ~= 'string' then bad_argument(1, 'collectgarbage', 'string expected, got ' .. type(option)) end
    bad_argument(1, 'collectgarbage', "invalid option '" .. option .. "'")
end

-- The files Wasmoon mounts are the only ones.
local function mounted(name) return type(name) == 'string' and loaders[gsub(name, '%.lua$', '')] end
loadfile = function(name)
    local loader = mounted(name)
    if loader then return loader end
    return nil, 'cannot open ' .. tostring(name) .. ': No such file or directory'
end
dofile = function(name)
    local loader, message = loadfile(name)
    if not loader then error(message, 0) end
    return loader()
end
local loaded = { _G = _G, coroutine = coroutine, debug = debug, io = io, math = math, os = os, string = string, table = table, utf8 = utf8 }
local preload = {}
package = { loaded = loaded, preload = preload, path = './?.lua', cpath = '' }
loaded.package = package
require = function(name)
    if type(name) == 'number' then name = tostring(name) end
    if type(name) ~= 'string' then bad_argument(1, 'require', 'string expected, got ' .. type(name)) end
    if loaded[name] then return loaded[name] end
    local loader = preload[name] or loaders[name]
    if not loader then
        error("module '" .. name .. "' not found:\n\tno field package.preload['" .. name .. "']\n\tno file './" .. gsub(name, '%.', '/') .. ".lua'", 2)
    end
    -- The engine itself answers the ordinary calls of this library.
    local prepared = loader == loaders.json and prepare_json()
    local module = loader(name)
    if prepared then prepare_json(module) end
    if module ~= nil then loaded[name] = module elseif loaded[name] == nil then loaded[name] = true end
    return loaded[name]
end

print = function(...)
    for index = 1, select('#', ...) do tostring((select(index, ...))) end
end

local function host_promise(value, rejected)
    if not rejected then return wrap(resolved(value)) end
    if rejected == 'error' then value = make_error(value) end
    local record = new_record()
    settle(record, 'rejected', value)
    return wrap(record)
end

local function timer(due) return wrap(add_timer(due)) end

-- The owner has started these calls. Lua observes the replies only once the current jobs have run.
local interactions = {}
local function interaction(id)
    if interactions[id] then decline('lua-host-duplicate') end
    local record = new_record()
    interactions[id] = record
    return wrap(record)
end

-- A table the host built holds a JS array, or an object by its field names.
local function from_host(value)
    if type(value) ~= 'table' then return end
    if type(next(value)) == 'string' then js_objects[value] = true else js_arrays[value] = #value end
    for _, item in next, value do from_host(item) end
end

local function answer(id, value, rejected)
    local record = interactions[id]
    if not record then decline('lua-host-reply') end
    interactions[id] = nil
    if rejected == 'error' then value = make_error(value) end
    from_host(value)
    settle(record, rejected and 'rejected' or 'fulfilled', value)
end

-- Wait for a reply or the earliest timer, equal timers in start order.
local function run_pending()
    local earliest
    for index, entry in next, timers do
        local current = earliest and timers[earliest]
        if not current or entry.due < current.due or (entry.due == current.due and index < earliest) then earliest = index end
    end
    local pending = next(interactions) ~= nil
    if not earliest and not pending then return false end
    local entry = timers[earliest]
    local id, value, rejected
    if pending or not entry.yielded then id, value, rejected = wait_until(entry and entry.due, pending) end
    if id then
        answer(id, value, rejected)
    else
        timers[earliest] = nil
        settle(entry.record, 'fulfilled', true)
    end
    return true
end

local function run_job()
    local job = queue[head]
    queue[head] = nil
    head = head + 1
    job()
end

function run_next()
    if head > tail and not run_pending() then throw('the script waits for a promise that nothing settles') end
    if head <= tail then run_job() end
end

local function run_jobs()
    while head <= tail do run_job() end
end

-- Jobs that the loaded source left run before the first handler. A call that an earlier run left open gets no answer any more.
local function run_loaded()
    interactions = {}
    run_jobs()
end

-- The owner answers a call only while the run that started it lasts, so a source ends with the answers to the calls it left
-- open and to those that start behind them. The count ends a source that starts one behind every answer.
local function end_source()
    for _ = 1, 256 do
        if next(interactions) == nil then return end
        run_jobs()
        answer(wait_until(nil, true))
        run_jobs()
    end
end

-- TS `await` of what `call_from_js` returned. The invocation ends once that is settled, and what still waits is lost.
local function awaited(ok, result)
    local record = ok and record_of(result)
    if record then
        ok, result = pcall(function()
            while record.state == 'pending' do run_next() end
            if record.state == 'rejected' then error(record.value, 0) end
            return record.value
        end)
    end
    queue, head, tail = {}, 1, 0
    timers, timer_count = {}, 0
    interactions = {}
    -- A kept engine must not hold what one long conversation left behind.
    if used_memory() > 32 * 1024 * 1024 then collect('collect') end
    if not ok then error(result, 0) end
    return result
end

-- TS `await func(mode, key, value, meta)` for the four edit modes.
local function listen(mode, key, value, meta)
    run_loaded()
    -- `getFunction` reads the global into JS and calls it when truthy.
    local listener = callListenMain
    if falsy(listener) then return nil end
    if type(listener) ~= 'function' then error('callListenMain is not a function') end
    local outcome = awaited(call_from_js(listener, mode, key, value, meta))
    if outcome == nil or rawequal(outcome, null_value) then return nil end
    local kind = type(outcome)
    if kind == 'string' then return outcome end
    if kind == 'number' or kind == 'boolean' then return tostring(into_lua(outcome)) end
    throw('callListenMain must return text')
end

-- TS `res = await func(key, ...)` for a handler `runScripted` reads by its global name (`onStart`, a manual name):
-- nothing when the global is falsy, otherwise the settled first result, of which the host reads only a primitive.
local function handle(name, ...)
    run_loaded()
    local handler = _ENV[name]
    if falsy(handler) then return nil end
    -- JS throws calling a value that is not a function, and runScripted logs it.
    if type(handler) ~= 'function' then error('handler is not a function') end
    local outcome = awaited(call_from_js(handler, ...))
    local kind = type(outcome)
    if kind == 'boolean' or kind == 'number' or kind == 'string' then return outcome end
    return nil
end

return listen, handle, end_source, host_promise, timer, interaction
