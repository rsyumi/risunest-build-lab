// Messages of a script, a plugin or a tool that no conversation holds: another role, no content, or a content list.
const png = 'data:image/png;base64,AAAA'
const picture = [{ type: 'text', text: 'Look.' }, { type: 'image_url', image_url: { url: png } }]
const system = { role: 'system', content: 'Be brief.' }
const user = { role: 'user', content: 'Hi' }
const reply = { role: 'assistant', content: 'Hey.' }
const again = { role: 'user', content: 'Again' }
const tool = { role: 'tool', content: 'Sunny.', tool_call_id: 'call_1' }
const developer = { role: 'developer', content: 'Aside.' }
const call = { role: 'assistant', content: null, tool_calls: [{ id: 'call_1', type: 'function', function: { name: 'lookup', arguments: '{}' } }] }

export const foreignMessages = {
    'foreign-roles': [system, user, call, tool, developer, again],
    'foreign-role-first': [developer, user],
    'foreign-role-last': [system, user, reply, tool],
    'content-lists': [system, { role: 'user', content: picture }, reply, { role: 'user', content: [{ type: 'text', text: 'And?' }] }],
    'content-lists-merged': [system, user, { role: 'user', content: picture }, { role: 'assistant', content: picture }, reply,
        { role: 'system', content: picture }, again],
    'content-list-first': [{ role: 'system', content: picture }, user],
}
