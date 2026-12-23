// Texts, books and rule sets of the size that large cards and long chats have. Synthetic.
const cut = (parts, size) => { let out = ''; for (let index = 0; out.length < size; index++) out += parts[index % parts.length].replaceAll('#', String(index)); return out.slice(0, size) }
const paragraphs = {
    en: ['"Good evening," she says and *closes the heavy door*. The rain goes on.\n\n', 'He counts # steps to the **old tower**, then stops; the lamp is out.\n', '[HP: #/90] [MP: 3/9]\n', '- item #: rope\n- item: lantern\n\n',
        '<status>\nmood: calm\nplace: hall #\n</status>\n', '[Name1: Ann | Age: # | Mood: calm]\n', '`code #` and ~~struck~~ words, <img=pic#> follows.\n\n', '> She thought: "why me?"\n\n'],
    ko: ['“안녕하세요,” 그녀가 말했다. *무거운 문을 천천히 닫는다.* 밖에는 비가 계속 내리고 있었다.\n\n', '그는 낡은 탑까지 #걸음을 세고 멈췄다. 등불은 꺼져 있었다.\n', '[체력: #/90] [마나: 3/9]\n', '리나: "용은 어디에 있어?"\n카일: 저기 계단 위에.\n\n',
        '<상태>\n기분: 평온\n장소: 복도 #\n</상태>\n', '[이름1: 리나 | 나이: # | 기분: 평온]\n', '**중요한 단서 #** — ‘왜 나지?’라고 생각했다…\n\n', '<status>\nmood: 평온\nplace: 홀\n</status>\n'],
    ja: ['「こんばんは」と彼女は言って、*重い扉をゆっくりと閉めた*。外では雨が降り続いている。\n\n', '彼は古い塔まで#歩を数えて立ち止まった。灯りは消えていた。\n', '【体力:#/90】【魔力:3/9】\n', '『なぜ私が?』と思った……それでも階段を上り、赤い鍵を握りしめて、長い廊下の奥にある図書館へ向かって静かに歩いていった。\n\n',
        '<status>\nmood: 穏やか\nplace: 広間\n</status>\n', 'リナ:「竜はどこ?」\n'],
}
paragraphs.mix = [0, 1, 2, 3, 4, 5].flatMap(index => [paragraphs.en[index], paragraphs.ko[index], paragraphs.ja[index]])
export const prose = (kind, size) => cut(paragraphs[kind], size)

const rule = (type) => (input, out, flag) => ({ comment: '', type, in: input, out, ableFlag: flag !== undefined, ...(flag !== undefined && { flag }) })
export const ruleSets = (type) => {
    const r = rule(type)
    return {
        // What status panels, quote colors and cleanups of cards use.
        common: [
            r('<status>([\\s\\S]*?)</status>', '<div class="panel">$1</div>'), r('<상태>\\s*기분: (.*?)\\s*장소: (.*?)\\s*</상태>', '<b>$1</b> / $2'),
            r('\\[HP: (\\d+)/(\\d+)\\]', '<progress value="$1" max="$2"></progress> {{calc::$1*100/$2}}%'), r('\\[(체력|마나): (\\d+)\\/(\\d+)\\]', '$1 {{? $2 / $3 * 100}}%'),
            r('【(体力|魔力):(\\d+)/(\\d+)】', '($1 $2)'), r('\\[Name(\\d+): (.*?) \\| Age: (\\d+) \\| Mood: (.*?)\\]', '<table><tr><td>$2</td><td>$3</td><td>$4</td></tr></table>'),
            r('\\[이름(\\d+): (.*?) \\| 나이: (\\d+) \\| 기분: (.*?)\\]', '{{#if {{greater::$3::20}}}}<i>$2</i> 성인{{/if}}{{#if {{lessequal::$3::20}}}}$2 {{user}}{{/if}}'),
            r('"([^"\\n]+)"', '<q>$1</q>'), r('“([^”]+)”', '<mark>“$1”</mark>'), r('「([^」]+)」', '<mark>「$1」</mark>', 'g'), r('『(.+?)』', '<em>$1</em>'), r('‘([^’]*)’', '<small>$1</small>'),
            r('(?<!\\*)\\*([^*\\n]+)\\*(?!\\*)', '<i>$1</i>'), r('\\*\\*(.+?)\\*\\*', '<b>$1</b>'), r('^([^\\s:<\\[-]{1,20}): ?(.+)$', '<b>$1</b> $2', 'gm'), r('^- item(?: (\\d+))?: (.+)$', '* $2 ($1)', 'gmi'),
            r("<img=(pic\\d*)>", '<img src="$1">'), r('<(\\w+) class="panel">([\\s\\S]*?)</\\1>', '<section>$2</section>'), r('(…|\\.{3,}|……)', '&hellip;'), r('[ \\t]+$', '', 'gm'), r('\\n{3,}', '\\n\\n'),
            r('(\\r\\n|\\r|\\n){2,}', '\\n\\n', 'g'), r('(?<=mood: )\\w+', '[$&]'), r('[ァ-ヶー]{2,}', '<ruby>$&</ruby>', 'g'), r('\\p{Script=Hangul}{12,}', '<wbr>$&', 'gu'), r('[一-龠]{3,}', '<k>$&</k>', 'g'),
            r('(?:^|\\n)> (.*?)(?=\\n|$)', '\\n<blockquote>$1</blockquote>'), r('(\\d{1,3})(?=(\\d{3})+(?!\\d))', '$1,'), r('<Thoughts>[\\s\\S]*?</Thoughts>', ''), r('```(\\w*)\\n([\\s\\S]*?)```', '<pre>$2</pre>'),
        ],
        // Macros in the replacement and in the pattern.
        macros: [
            r('\\[HP: (\\d+)/(\\d+)\\]', '{{setvar::hp::$1}}{{#if {{greater::$1::40}}}}{{#if {{equal::{{getvar::mood}}::calm}}}}ok {{getvar::hp}}{{/if}}{{/if}}{{#if {{lessequal::$1::40}}}}low{{/if}}'),
            r('mood: (.+)', '{{#when::$1::is::calm}}CALM{{:else}}{{upper::$1}}{{/when}} {{addvar::seen::1}}{{getvar::seen}}'), r('place: (\\S+) ?(\\d*)', '{{replace::$1::hall::HALL}}{{#each ["a","b","$2"] as it}}<{{slot::it}}>{{/each}}'),
            r('item (\\d+)', '{{arrayelement::["rope","lamp","key"]::{{remaind::$1::3}}}} {{element::{"a":{"b":"$1"}}::a::b}}'), r('체력: (\\d+)', '체력 {{#if_pure {{? $1 > 45}}}}높음{{/if_pure}} {{round::{{calc::$1/9}}}}', 'g'),
            r('{{getvar::word}}', '<{{getvar::word}}>', 'g<cbs>'), r('({{user}}|{{char}}|리나)', '<b>$1</b>', 'gi<cbs>'), r('{{#if {{getvar::word}}}}lamp{{/if}}{{#if 0}}never{{/if}}', 'LAMP', 'g<cbs>'),
            r('She thought', '{{char}} thought {{chat_index}}|{{lastmessageid}}|{{role}}'),
        ],
        // Directives and flags.
        directives: [
            r('<status>[\\s\\S]*?</status>', '@@move_top <p>$&</p>', 'g'), r('\\[Name\\d+: (.*?) \\|[^\\]]*\\]', '@@move_bottom $1;', 'g'), r('lamp', '@@emo happy'), r('never in the text', '@@repeat_back end'), r('마나: \\d+', '@@repeat_back start_nl'),
            r('tower', 'TOWER', 'g<order 1>'), r('old tower', 'old keep', 'g<order 9>'), r('rain', 'snow', 'gi<no_end_nl>'), r('^- item: (.+)$', '$1', 'gm<move_bottom>'), r('「[^」]*」', '', 'g<move_top>'), r('struck', '<s>x</s>', 'g'),
        ],
        // Sixty rules of which most do not match, as a card with one panel for each name has.
        many: Array.from({ length: 240 }, (_, index) => [r(`<tag${index}>([\\s\\S]*?)</tag${index}>`, '<div>$1</div>'), r(`\\[인물${index}: (.*?) \\| (\\d+)\\]`, '<b>$1</b>'),
            r(`(?<![가-힣])단어${index}(?![가-힣])`, '<i>$&</i>'), r(`^#${index} (.+)$`, '<h1>$1</h1>', 'gm')][index % 4]),
    }
}
const kinds = ['en', 'ko', 'ja', 'mix']

export function displayCases() {
    const sets = ruleSets('editdisplay'), out = []
    const add = (id, text, character, extra = {}) => out.push({ id: `probe-${id}`, index: 1, text, character: { emotionImages: [['happy', 'emo-happy']], ...character }, conversation: { scriptstate: { $mood: 'calm', $word: 'tower' } }, ...extra })
    for (const size of [8000, 40000, 120000]) for (const kind of kinds) for (const [name, customscript] of Object.entries(sets)) {
        if (size > 40000 && (kind === 'en' || kind === 'ja')) continue
        add(`display-${name}-${kind}-${size}`, prose(kind, size), { customscript })
    }
    add('display-split-ko-40000', prose('ko', 40000), { customscript: sets.common.slice(0, 12) }, { root: { modules: [{ id: 'module-a', name: 'Alpha', description: '', namespace: 'alpha', lorebook: [], regex: sets.macros, trigger: [], assets: [] }] } })
    return out
}

export function replyCases() {
    const sets = ruleSets('editoutput'), out = []
    const history = [{ role: 'user', data: 'First question.', chatId: 'message-a', time: 100 }, { role: 'char', data: prose('ko', 3000), chatId: 'message-b', saying: 'character', time: 200 }, { role: 'user', data: 'Second question.', chatId: 'message-c', time: 300 }]
    const add = (id, values) => out.push({ id: `probe-${id}`, messages: history, conversation: { scriptstate: { $mood: 'calm', $word: 'tower' } }, preset: { maxContext: 10000000 }, ...values })
    const chunks = (text, count) => Array.from({ length: count }, (_, index) => text.slice(Math.floor(text.length * index / count), Math.floor(text.length * (index + 1) / count)))
    for (const size of [8000, 40000, 120000]) for (const kind of ['ko', 'mix']) for (const [name, customscript] of Object.entries(sets)) {
        add(`reply-${name}-${kind}-${size}`, { character: { customscript }, replies: [{ content: prose(kind, size).trim() }] })
    }
    for (const size of [8000, 40000]) for (const [name, customscript] of Object.entries(sets)) add(`stream-${name}-${size}`, { character: { customscript }, replies: [{ stream: chunks(prose('mix', size).trim(), 60) }] })
    const entry = (index, size) => ({ key: `place${index}`, secondkey: '', insertorder: 100, comment: `entry ${index}`, content: prose(index % 2 ? 'ko' : 'en', size), mode: 'normal', alwaysActive: false, selective: false })
    const book = (megabytes) => Array.from({ length: megabytes * 128 }, (_, index) => entry(index, index % 2 ? 4000 : 8000))
    for (const megabytes of [1, 4, 8, 16, 24]) add(`card-${megabytes}`, { character: { customscript: sets.common, globalLore: book(megabytes) }, replies: [{ content: prose('ko', 6000).trim() }] })
    const rows = (count, size) => Array.from({ length: count }, (_, index) => ({ role: index % 2 ? 'char' : 'user', data: prose(index % 3 ? 'ko' : 'en', size), chatId: `row-${index}`, time: 100 + index, ...(index % 2 && { saying: 'character' }) }))
    const readers = [...sets.common, { comment: '', type: 'editoutput', in: '리나', out: '{{lastmessage}}|{{lastmessageid}}', ableFlag: true, flag: '' }]
    for (const [count, size] of [[300, 3000], [1000, 3000], [3001, 3000], [301, 30000]]) add(`rows-${count}-${size}`, { messages: rows(count, size), character: { customscript: readers }, replies: [{ content: prose('ko', 6000).trim() }] })
    return out
}

export function sendCases() {
    const sets = ruleSets('editprocess'), out = []
    const random = Array.from({ length: 50 }, () => 0.5)
    const msg = (role, data, chatId) => ({ role, data, chatId })
    const rows = (kind, count, size) => Array.from({ length: count }, (_, index) => msg(index % 2 ? 'char' : 'user', `${index}. ${prose(kind, size)}`, `row-${index}`))
    const add = (id, values) => out.push({ id: `probe-size-${id}`, tokenizer: 'none', capture: 'replacer', now: 1767225600000, random, timeZone: 'Asia/Seoul', conversation: { scriptstate: { $mood: 'calm', $word: 'tower' } }, ...values,
        preset: { aiModel: 'gpt4o', maxContext: 10000000, ...values.preset } })
    for (const [name, customscript] of Object.entries(sets)) for (const kind of ['ko', 'mix']) add(`${name}-${kind}`, { messages: rows(kind, 60, 3000), character: { customscript, emotionImages: [['happy', 'e1']] } })
    const lore = (key, content, extra = {}) => ({ key, secondkey: '', insertorder: 100, comment: key, content, mode: 'normal', alwaysActive: false, selective: false, ...extra })
    const settings = { tokenBudget: 1000000, scanDepth: 30, recursiveScanning: true }
    const book = Array.from({ length: 300 }, (_, index) => [
        lore(`리나, 인물${index}`, `@@depth ${index % 9}\n{{char}}의 기록 ${index}. ${prose('ko', 1500)}`), lore(`/(탑|계단)까지 ${index}\\d*걸음/i`, prose('en', 1200), { useRegex: true }),
        lore(`place${index}, 등불`, `{{#if {{equal::{{getvar::mood}}::calm}}}}평온 ${index}{{/if}} ${prose('ko', 800)}`, { selective: true, secondkey: `용, dragon${index}`, insertorder: index }),
        lore(`図書館,tower ${index}`, `@@position after_desc\n${prose('ja', 900)}`), lore('', `@@role assistant\n@@depth 2\nalways ${index}`, { alwaysActive: index % 25 === 0 }),
        lore(`(?:rain|비가) .{0,40}${index % 7}`, 'plain key with signs'), lore(`/[\\s\\S]*체력: ${index}\\//`, `regex ${index}`, { useRegex: true }),
        lore(`상태`, `@@exclude_keys_all 없음,부재\n@@additional_keys 기분,mood\n@@scan_depth 4\n상태 ${index}`)][index % 8])
    add('book-ko', { messages: rows('ko', 60, 2500), character: { globalLore: book, loreSettings: settings } })
    add('book-mix', { messages: rows('mix', 60, 2500), character: { globalLore: book, loreSettings: settings } })
    add('book-full-word', { messages: rows('mix', 40, 2500), character: { globalLore: book, loreSettings: { ...settings, fullWordMatching: true } } })
    // A preset with several hundred toggles, and a status record that every macro reads.
    const state = JSON.stringify(Object.fromEntries(Array.from({ length: 400 }, (_, index) => [`key${index}`, { value: index, text: `기록 ${index} ${'가'.repeat(20)}` }])))
    const toggles = Array.from({ length: 700 }, (_, index) => `{{#if {{and::{{? {{getglobalvar::toggle_a}} = 1}}::{{? {{getvar::count}} >= ${index}}}}}}}\n## 규칙 ${index}\n${prose('ko', 200)}\n{{#when::${index % 3}::is::1}}{{addvar::count::1}}{{:else}}그 외 ${index}{{/when}}\n{{/if}}`).join('\n')
    const reads = Array.from({ length: 400 }, (_, index) => `{{element::{{getvar::state}}::key${index}::value}}`).join(',')
    const each = `{{#each {{split::${Array.from({ length: 2000 }, (_, index) => `단어${index}`).join(',')}::,}} as it}}{{slot::it}}-{{length::{{slot::it}}}};{{/each}}`
    const functions = `{{#func row a b}}[{{arg::1}}={{arg::0}}]{{/func}}${Array.from({ length: 300 }, (_, index) => `{{call::row::${index}::값}}`).join('')}`
    const values = { root: { globalChatVariables: { toggle_a: '1' } }, conversation: { scriptstate: { $count: '100', $state: state, $mood: 'calm' } }, messages: rows('ko', 10, 500) }
    for (const [name, text] of Object.entries({ toggles, reads, each, functions })) add(`macro-${name}`, { ...values, preset: { mainPrompt: text } })
    add('macro-sum', { ...values, preset: { mainPrompt: `${Array.from({ length: 3000 }, (_, index) => `{{addvar::n${index % 40}::${index}}}`).join('')}${Array.from({ length: 40 }, (_, index) => `{{getvar::n${index}}}`).join(',')}` } })
    add('macro-range', { ...values, preset: { mainPrompt: '{{#each {{range::[0,3000]}} as i}}{{? {{slot::i}} * 2}},{{/each}}{{sum::{{range::[1,100]}}}}' } })
    add('macro-long-text', { ...values, preset: { mainPrompt: `${prose('ko', 400000)}{{char}}{{#if 1}}${prose('mix', 300000)}{{/if}}` } })
    return out
}

// The whole display without scripts: Markdown, quotes, code, HTML of panels.
export function renderCases() {
    const out = [], add = (id, source, fields = {}) => out.push({ id: `probe-${id}`, kind: 'display', source, ...fields })
    for (const size of [8000, 40000, 120000]) for (const kind of kinds) add(`text-${kind}-${size}`, prose(kind, size))
    add('quotes-mix-40000', prose('mix', 40000), { settings: { customQuotes: true, customQuotesData: ['“', '”', '‘', '’'], blockquoteStyling: true } })
    add('unformat-mix-40000', prose('mix', 40000), { settings: { unformatQuotes: true } })
    add('one-line-ko-60000', prose('ko', 60000).replaceAll('\n', ' '))
    add('one-line-en-60000', prose('en', 60000).replaceAll('\n', ' '))
    const panel = (index) => `<div class="card c${index}" style="border:1px solid #ccc"><table><tr><td>체력 ${index}</td><td><b>40</b>/90</td></tr></table><details><summary>기록 ${index}</summary>\n\n**강조** 내용 "${index}"\n\n</details></div>\n`
    add('panels-600', Array.from({ length: 600 }, (_, index) => panel(index)).join(''))
    add('panels-one-line-600', Array.from({ length: 600 }, (_, index) => panel(index).replaceAll('\n', '')).join(''))
    add('style-panel', `<style>.card{color:red}\n.card .x{padding:1px}</style>\n${Array.from({ length: 40 }, (_, index) => panel(index)).join('')}`)
    add('fence-js-60000', `Before.\n\n\`\`\`js\n${Array.from({ length: 1500 }, (_, index) => `const value${index} = call(${index}) // note`).join('\n')}\n\`\`\`\n\nAfter.`)
    add('fence-plain-60000', `\`\`\`\n${prose('ko', 60000)}\n\`\`\`\n`)
    add('fence-open-40000', `Text\n\n\`\`\`\n${prose('mix', 40000)}`)
    add('fences-300', Array.from({ length: 300 }, (_, index) => `\`\`\`json\n{"key": ${index}}\n\`\`\`\n문장 ${index}.\n`).join(''))
    add('table-800', `| 이름 | 값 | 설명 |\n|---|---|---|\n${Array.from({ length: 800 }, (_, index) => `| 항목 ${index} | ${index} | **굵게** \`코드\` 설명 ${index} |`).join('\n')}\n`)
    add('list-deep', Array.from({ length: 40 }, (_, index) => `${'  '.repeat(index)}- level ${index}`).join('\n'))
    add('quote-deep', Array.from({ length: 60 }, (_, index) => `${'> '.repeat(index + 1)}level ${index}`).join('\n'))
    add('div-deep', `${'<div>'.repeat(200)}core${'</div>'.repeat(200)}\n\ntext`)
    add('open-brackets-4000', Array.from({ length: 4000 }, (_, index) => `[HP ${index} `).join(''))
    add('open-stars-4000', Array.from({ length: 4000 }, (_, index) => `*단어${index} `).join(''))
    add('mixed-stars-3000', Array.from({ length: 3000 }, (_, index) => `**a${index} *b* c_d_ __e`).join(' '))
    add('open-ticks-3000', Array.from({ length: 3000 }, (_, index) => `${'`'.repeat(index % 7 + 1)} x${index} `).join(''))
    add('open-tags-3000', Array.from({ length: 3000 }, (_, index) => `<b x${index} `).join(''))
    add('open-quotes-3000', Array.from({ length: 3001 }, (_, index) => `"w${index} 'v `).join(''))
    add('math-400', Array.from({ length: 400 }, (_, index) => `식 $x_${index}^2$ 와 $$y=${index}$$ 끝.\n`).join(''))
    add('links-1500', Array.from({ length: 1500 }, (_, index) => `[이름${index}](https://example.invalid/${index} "t") ![그림](a${index}.png) <https://example.invalid/${index}>\n`).join(''))
    for (const megabytes of [0.5, 2, 6]) add(`image-${megabytes}`, `글 앞.\n\n<img src="data:image/png;base64,${'iVBORw0KGgoA'.repeat(Math.round(megabytes * 1e6 / 12))}">\n\n글 뒤 *강조*.`)
    add('newlines-20000', `a${'\n'.repeat(20000)}b`)
    add('spaces-20000', `a${' '.repeat(20000)}b *c*`)
    add('thoughts-40000', `<Thoughts>\n${prose('ko', 40000)}\n</Thoughts>\n${prose('ko', 2000)}`)
    add('dashes-5000', `${'- '.repeat(5000)}\n${'='.repeat(5000)}\n${'_'.repeat(5000)}`)
    return out
}
