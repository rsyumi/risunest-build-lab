/** Synthetic cards, chats and a reply for `regexMeasure.mjs` and the task `written` of `baselineMeasure.mjs`. Every rule list ends with a rule that turns `[[end:n]]` into `«n»`, which tells that a text went through all of them. */
const start = Date.UTC(2026, 0, 1)
const rule = (source, out, flag = 'g', type = 'editdisplay') => ({ comment: '', type, in: source, out, flag, ableFlag: true })

// One round of these holds something for each of the 30 rules below.
const pieces = [
    '창밖으로 비가 내리고 있었다. 그녀는 젖은 우산을 접어 문 옆에 세워 두었다. ',
    '"오늘도 늦었네, 길이 많이 막혔어?" ',
    '*피곤한 눈으로 천천히 바라본다.* ',
    'She turned her head a little and looked at the harbour, then at the lantern. ',
    '<status>HP: 40 MP: 12 조금 피곤함</status>\n\n',
    '[img:smile_12] ',
    '**중요한 말**은 언제나 마지막에 나온다 - 그렇게 배웠다. ',
    '(문은 아직 잠겨 있지 않다) ',
    '\n\n- 밧줄\n- 등불 두 개\n- the **second** key\n\n',
    '{{user}}와 {{char}}는 19:45에 다시 만났다. ',
    "'It was never about the compass,' she thought. ",
    '[status|HP:73|MP:18|Place:Harbour]\n\n',
    '<memo>작가 메모: 다음 장면은 항구에서 시작한다.</memo>',
    '이름: 하늘, 기분은 %mood%, 상대는 %user%. ',
    '정말로…… 그럴까~~~ ',
    '\n\n# 저녁의 항구\n\n',
    '[turn] 표를 사는 데 3500원이 들었다. ',
    '||아무도 모르는 이야기|| ',
    '[[aff:+3]] ♥♥♥ ',
    '[choice:문을 연다] [choice:기다린다]\n\n',
    '그날의 날씨는 [좋음]  이라고 적혀 있었다.<br> ',
    '@keeper_of_keys 에게 편지를 보냈다. ',
    'Nothing on the shelf had moved since the last storm except the brass compass. ',
    '그는 대답 대신 창문을 닫았다. 바람이 멎자 방 안은 다시 조용해졌다. ',
]
/** Whole pieces up to about this many characters. `variant` begins at another one, so that no two texts are equal. */
export function text(size, variant) {
    let value = `Text ${variant}. `
    for (let index = variant; value.length < size - 20; index++) value += pieces[index % pieces.length]
    return `${value}[[end:${variant}]]`
}

const matching = [
    rule('<status>([\\s\\S]*?)</status>', '<div class=rx-status><b>{{char}}</b> $1</div>'),
    rule('\\[status\\|HP:(\\d+)\\|MP:(\\d+)\\|Place:([^\\]]+)\\]', '<div class=rx-box><div>{{char}}</div><div>HP $1 / MP $2</div><div>$3, {{getvar::mood}}</div></div>'),
    rule('"([^"\\n]+)"', '<span class=rx-spoken>“$1”</span>'),
    rule('(?<!\\*)\\*([^*\\n]+)\\*(?!\\*)', '<em class=rx-thought>$1</em>'),
    rule('\\[img:([a-z]+)_(\\d+)\\]', '<span class=rx-img>$1 $2</span>'),
    rule('\\(([^)\\n]+)\\)', '<small>($1)</small>'),
    rule('%mood%', '{{#if {{equal::{{getvar::mood}}::calm}}}}calm{{/if}}'),
    rule('\\[turn\\]', '<small>{{lastmessageid}}</small>'),
    rule('<memo>[\\s\\S]*?</memo>', ''),
    rule('\\[choice:([^\\]]+)\\]', '<button class=rx-choice>$1</button>'),
    rule('이름:\\s*([가-힣]+)', '<b>$1</b>'),
    rule('([가-힣]+)\\s([가-힣]+)다\\.', '$1 $2다.'),
    rule('~{2,}', '~'),
    rule('…+', '…'),
    rule('^#\\s*(.+)$', '<h4>$1</h4>', 'gm'),
    rule('(?:HP|MP): ?(\\d+)', '<b>$1</b>', 'gi'),
    rule('(\\d{2}):(\\d{2})', '<b>$1:$2</b>'),
    rule('(harbour|lantern|compass)', '<i>$1</i>', 'gi'),
    rule('\\|\\|([^|\\n]+)\\|\\|', '<span class=rx-hidden>$1</span>'),
    rule("'([^'\\n]+)'", '<span class=rx-inner>‘$1’</span>'),
    rule('\\[\\[aff:([+-]?\\d+)\\]\\]', '<div>{{? $1 * 2}}</div>'),
    rule('♥+', '<span class=rx-heart>♥</span>'),
    rule(' {2,}', ' '),
    rule('<br\\s*/?>', '\n', 'gi'),
    rule('\\[(좋음|나쁨)\\]', '<b>$1</b>'),
    rule('@([A-Za-z_]+)', '<u>$1</u>'),
    rule('(\\d+)원', '<b>$1</b>원'),
    rule(' - ', ' – '),
    rule('%user%', '{{user}}'),
]
const ended = rule('\\[\\[end:(\\d+)\\]\\]', '«$1»')
/** Shapes that cards use, each made for a name that no text has. One of the fourteen looks around. */
const missing = [
    n => rule(`\\[img:item_${n}\\]`, `<img alt=${n}>`),
    n => rule(`<tag${n}>([\\s\\S]*?)</tag${n}>`, '<div>$1</div>'),
    n => rule(`\\{state${n}\\|(.+?)\\}`, '<b>$1</b>'),
    n => rule(`이름${n}`, `<span>{{char}} ${n}</span>`),
    n => rule(`<panel${n}>(.|\\n)*?</panel${n}>`, '', 'gi'),
    n => rule(`"([^"\\n]*?)항목${n}([^"\\n]*?)"`, '<q>$1$2</q>'),
    n => rule(`(?:HP|MP): ?(\\d+)-${n}`, '$1', 'gi'),
    n => rule(`\\[\\[card${n}:([^\\]]*)\\]\\]`, '<div>$1 {{getvar::mood}}</div>'),
    n => rule(`^\\s*#${n}\\s+(.*)$`, '<h4>$1</h4>', 'gm'),
    n => rule(`(?<!\\\\)\\$item${n}\\$`, '<i>item</i>'),
    n => rule(`^<page${n}>\\n([\\s\\S]+)\\n</page${n}>$`, '$1'),
    n => rule(`(\\w+)_${n}\\((.*?)\\)`, '$1: $2'),
    n => rule(`<note${n}>\\n?([\\s\\S]*?)\\n?</note${n}>`, '<aside>$1</aside>'),
    n => rule(`\\b(Mon|Tue|Wed|Thu|Fri|Sat|Sun)${n}\\b`, '<b>$1</b>', 'gi'),
]
const unmatched = (count, shapes = missing.length) => Array.from({ length: count }, (_, index) => missing[index % shapes](100 + index))
/** Puts the rules that match between the others, as they stand in a card. */
const mixed = (few, many) => many.flatMap((value, index) => index % Math.floor(many.length / few.length) ? [value] : [few[index / Math.floor(many.length / few.length)], value].filter(Boolean))
const others = (process, rest) => [
    rule('<memo>[\\s\\S]*?</memo>', '', 'g', 'editprocess'), ...unmatched(process - 1).map(value => ({ ...value, type: 'editprocess' })),
    ...unmatched(rest).map(value => ({ ...value, type: 'editinput' })), ...unmatched(rest).map(value => ({ ...value, type: 'editoutput' })),
]
/** 240 display rules of which 30 match, with 24 for the request and 4 each for the input and the output. 20 of which 8 match, with 3 and 1 each. Or none. */
export const rules = {
    240: [...mixed(matching, unmatched(210)), ended, ...others(24, 4)],
    20: [...mixed(matching.slice(0, 7), unmatched(12, 8)), ended, ...others(3, 1)],
    0: [],
}

const chat = (id, message) => ({ id, name: id, note: '', fmIndex: -1, localLore: [], scriptstate: { $mood: 'calm' }, message })
const message = (id, index, data) => ({ role: index % 2 ? 'char' : 'user', chatId: `${id}-${index}`, time: start + index * 60_000, data })
const card = (chaId, customscript, chats) => ({
    type: 'character', chaId, name: `Card ${chaId}`, chatPage: 0, desc: 'A card with rules.', firstMessage: 'Greeting. [[end:0]]', bias: [],
    globalLore: [], customscript, triggerscript: [], chats, chatFolders: [],
})
/** Every card has texts of its own, so that nothing kept for one helps another. The steps are whole rounds of the pieces. */
const from = { 240: 240_000, 20: 480_000, 0: 720_000 }
/** A chat of 2,000 messages: 120 characters for a question, 900 for an answer. */
const long = count => card(`rx-long-${count}`, rules[count], [chat(`rx-long-${count}-chat`,
    Array.from({ length: 2000 }, (_, index) => message(`rx-long-${count}`, index, text(index % 2 ? 900 : 120, from[count] + index))))])
export const sizes = [2000, 8000, 40000]
export const variants = [1, 2, 3, 4, 5]
/** Chats of one message, five texts of each size. */
const single = count => card(`rx-single-${count}`, rules[count], [chat(`rx-single-${count} start`, [message(`rx-single-${count}-start`, 1, 'A short text. [[end:0]]')]),
    ...sizes.flatMap(size => variants.map(variant => chat(`rx-single-${count} s${size}v${variant}`, [message(`rx-single-${count}-s${size}v${variant}`, 1, text(size, from[count] + variant))])))])
/** Two texts of the middle size, for a start in which no other card has rules. */
const fresh = count => card(`rx-fresh-${count}`, rules[count], ['a', 'b'].map((name, index) => chat(`rx-fresh-${count} ${name}`, [message(`rx-fresh-${count}-${name}`, 1, text(8000, from[count] + 5000 + index))])))

const lines = ['The harbour lamps went out one after another while the tide kept pushing at the wall.', 'She folded the map twice and left it under the blue cup before the others came down.',
    'Nothing on the shelf had moved since the last storm except the brass compass.', 'We can still take the long road if the weather holds until the evening.']
/** A card of ordinary messages with one badly written rule, or none. `final` is what its last message shows at the end, `each` what every one shows by then. */
const badly = (name, bad, texts) => ({ final: `«${texts.length - 1}»`, each: '«\\d+»',
    card: card(`rx-bad-${name}`, [...(bad ? [bad] : []), ended], [chat(`rx-bad-${name}-chat`, texts.map((value, index) => message(`rx-bad-${name}`, index, `${value} [[end:${index}]]`)))]) })
/** A card of one message of 40,000 characters. */
const wide = (count, variant) => ({ final: `${count ? '«' : 'end:'}${variant}`,
    card: card(`rx-wide-${variant}`, rules[count], [chat(`rx-wide-${variant}-chat`, [message(`rx-wide-${variant}`, 1, text(40_000, variant))])]) })
const nested = rule('^(\\w+\\s?)+$', '<b>$&</b>'), unclosed = rule('<status>(.|\\n)*?</status>', '')
// Looks at the whole text before and after every line break. Some engines of the page need a thousand times longer for it than for the 240 rules above.
const around = rule('(?<=<note>[\\s\\S]*)\\n(?=[\\s\\S]*</note>)', '<br>')
// The same behind a lookahead, which leaves no quicker way.
const ahead = rule('^(?!\\*)(\\w+\\s?)+$', '<b>$&</b>')
const open = `<status>${text(8000, 3).replaceAll(/<\/?status>|\[\[end:\d+\]\]/g, '')}`
/** What `baselineMeasure.mjs` opens as `written`. */
export const written = {
    plain: badly('plain', undefined, lines),
    // 30 letters in six words before the first comma: 2^24 ways.
    clause: badly('clause', nested, ['Nobody answered the old keeper today, so she knocked again.']),
    nested: badly('nested', nested, lines),
    aheadClause: badly('aheadClause', ahead, ['Nobody answered the old keeper today, so she knocked again.']),
    aheadNested: badly('aheadNested', ahead, lines),
    unclosed: badly('unclosed', unclosed, [open]),
    around: badly('around', around, [text(8000, 2).replace(/\[\[end:\d+\]\]/, '')]),
    'long without rules': wide(0, 249_000),
    'long with 240 rules': wide(240, 249_240),
    // By now only the text is new.
    'another long with 240 rules': wide(240, 249_480),
}

const counts = [240, 20, 0]
export const cards = {
    open: () => [...counts.map(long), single(240), single(0)],
    first: () => [fresh(240), fresh(0)],
    chat: () => counts.map(long),
    exact: () => counts.map(long),
}

/** A reply of about 8,000 characters in parts of about 25. A mark such as `w0012` begins every piece; `marks` says which part completes it. */
export function reply(label) {
    const parts = [`${label} `], marks = []
    let size = 0
    for (let index = 0; size < 8000; index++) {
        const piece = `w${String(index).padStart(4, '0')} ${pieces[index % pieces.length]}`
        marks.push(parts.length)
        for (let at = 0; at < piece.length; at += 25) parts.push(piece.slice(at, at + 25))
        size += piece.length
    }
    return { parts: [...parts, '[[end:9999]]'], marks }
}
