-- The shared wrapper calls this once, before any script code. Keep the public JSON functions for raw reads and overrides.
return function(originals)
    local env, get, equal, getmeta, kind = _G, rawget, rawequal, getmetatable, type
    local one, recent, full = __chatValue, __recentValues, __fullValues
    __chatValue, __recentValues, __fullValues, __installHistory = nil, nil, nil, nil
    local oneMain, recentMain, fullMain = getChatMain, getRecentChatsMain, getFullChatMain
    local readOne, readRecent, readFull = getChat, getRecentChats, getFullChat
    local strings, tables, numbers, original, decode = string, table, math, json, json.decode
    local meta = getmeta('')
    local index = meta.__index

    local function scalar(value)
        local t = kind(value)
        return t == 'nil' or t == 'string' or t == 'number' or t == 'boolean'
    end

    local function direct(id, arg)
        -- Converting a table or looking up a decoder dependency can run script code and replace the decoder.
        if not scalar(id) or not scalar(arg) or getmeta(env) ~= nil then return false end
        if not equal(string, strings) or not equal(table, tables) or not equal(math, numbers) then return false end
        if getmeta(strings) ~= nil or getmeta(tables) ~= nil or getmeta(numbers) ~= nil or getmeta(original) ~= nil then return false end
        if not equal(json, original) or json.decode ~= decode then return false end
        if not equal(getmeta(''), meta) or not equal(get(meta, '__index'), index) then return false end
        local current = {string.byte, string.find, string.sub, string.match, string.format, string.char, math.floor,
            tonumber, tostring, error, type, pairs, table.insert, table.concat}
        for i = 1, #originals do
            if current[i] ~= originals[i] then return false end
        end
        return true
    end

    function getChat(id, index)
        if get(env, 'getChatMain') == oneMain and direct(id, index) then return one(id, index) end
        return readOne(id, index)
    end

    function getFullChat(id)
        if get(env, 'getFullChatMain') == fullMain and direct(id) then return full(id) end
        return readFull(id)
    end

    function getRecentChats(id, count)
        if get(env, 'getRecentChatsMain') == recentMain and direct(id, count) then return recent(id, count) end
        return readRecent(id, count)
    end
end
