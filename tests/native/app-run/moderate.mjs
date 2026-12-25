/** A card as people use it: 500 messages of about 1 KB, ten display rules and one Lua listener. It takes the place and the ids of `scripted`. */
const sentences = [
    'The harbour lamps went out one after another while the tide kept pushing at the wall.',
    'She folded the map twice, then once more, and left it under the blue cup.',
    '"We can still take the long road," he said, *not quite believing it himself*.',
    'Nothing on the shelf had moved since the last storm except the brass compass.',
    '(The second key is still missing, and nobody has asked for it.)',
    'Rain came in from the west and **everyone** pretended not to notice.',
    "'It was never about the lantern,' she thought, and closed the door.",
]
const rule = (comment, source, out, flag = 'g') => ({ comment, type: 'editdisplay', in: source, out, flag, ableFlag: true })
export function moderate(character, count = 500) {
    const long = character.chats.find(({ id }) => id === 'scripted-long')
    long.message = long.message.slice(0, count).map((message, index) => {
        const lines = []
        for (let at = 0, length = 0; length < 950; at++) { const line = sentences[(index + at * 3) % sentences.length]; lines.push(line); length += line.length }
        const text = `D${String(index).padStart(4, '0')}z ${lines.slice(0, 5).join(' ')}\n\n${lines.slice(5).join(' ')}`
        return { ...message, data: message.role === 'char' ? `${text}\n\n[status|HP:${50 + index % 50}|MP:${index % 30}|Place:Harbour]` : text }
    })
    long.scriptstate = { $mood: 'calm' }
    character.customscript = [
        rule('status', '\\[status\\|HP:(\\d+)\\|MP:(\\d+)\\|Place:([^\\]]+)\\]', '<div class="status-box"><div class="status-name">{{char}}</div><div>HP $1 / MP $2</div><div>$3, {{getvar::mood}}</div></div>'),
        rule('spoken', '"([^"\\n]+)"', '<span class="spoken">"$1"</span>'),
        rule('thought', "(^|\\s)'([^'\\n]+)'", "$1<span class=\"thought\">'$2'</span>"),
        rule('aside', '\\(([^)\\n]+)\\)', '<span class="aside">($1)</span>'),
        rule('dash', ' - ', ' \u2013 '),
        rule('user', '\\{\\{user\\}\\}', '{{user}}'),
        rule('image', '\\[image:(\\w+)\\]', '<div class="picture">$1</div>'),
        rule('choice', '\\[choice:([^\\]]+)\\]', '<button class="choice">$1</button>'),
        rule('hidden', '<memo>[\\s\\S]*?</memo>', ''),
        rule('turn', '\\[turn\\]', '<small>{{lastmessageid}}</small>'),
    ]
    character.triggerscript = [{ comment: '', type: 'start', conditions: [], effect: [{ type: 'triggerlua', code: `listenEdit("editDisplay", function(id, value, meta)
    local mood = getChatVar(id, "mood")
    return (value:gsub("%[mood%]", mood))
end)` }] }]
    character.backgroundHTML = '<style>.status-box { border: 1px solid #888; padding: 8px; border-radius: 6px } .spoken { color: #e0c070 } .thought { color: #90b0e0 } .aside { opacity: 0.7 }</style>'
    return character
}
