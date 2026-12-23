// Times and records regex rules on V8 for the native engine to repeat.
import { writeFileSync } from 'node:fs'
import { performance } from 'node:perf_hooks'
import { moreRules, moreTexts } from './probe-regex-more.mjs'
const sentence = 'The old lantern flickered, and "I told you to wait," she said, *pulling the coat closer.* Nobody **answered** her; the rain kept falling on the roof. '
const korean = '그녀는 창문을 바라보며 "오늘은 비가 오네"라고 말했다. *한숨을 쉰다.* 나는 고개를 끄덕였다. '
const prose = (size) => { let out = '', i = 0; while (out.length < size) { out += (i % 3 === 2 ? korean : sentence); if (++i % 3 === 0) out += '\n\n' } return out.slice(0, size) }
const lines = (size) => { let out = '', i = 0; while (out.length < size) out += `${++i}. item number ${i} with a value\n`; return out.slice(0, size) }
const html = (size) => { let out = ''; while (out.length < size) out += `<div class="card" style="color:red"><p>${sentence}</p></div>\n`; return out }
const status = '\n<status>\nname: Synthetic\nhp: 10/20\nplace: "the inn"\n</status>\n[HP: 10/20] [MP: 5/9]\n[a|b|c]\n'
const texts = {
  ...moreTexts(prose),
  prose, lines, html,
  proseStatus: (n) => prose(n) + status, thoughts: (n) => `<Thoughts>${prose(n / 2)}</Thoughts>\n` + prose(n / 2),
  oneLine: (n) => prose(n).replace(/\n/g, ' '),
}
const rules = [
  ['quotes', '"([^"]+)"', 'g', '<q>$1</q>', 'prose'], ['bold', '\\*\\*(.+?)\\*\\*', 'g', '<b>$1</b>', 'prose'],
  ['italic', '(?<!\\*)\\*(?!\\*)(.+?)(?<!\\*)\\*(?!\\*)', 'g', '<i>$1</i>', 'prose'],
  ['thoughts', '<Thoughts>[\\s\\S]*?<\\/Thoughts>', 'g', '', 'thoughts'], ['thoughts-missing', '<Thoughts>[\\s\\S]*?<\\/Thoughts>', 'g', '', 'prose'],
  ['anchored-think', '^[\\s\\S]*?<\\/think>', 'g', '', 'prose'], ['lead-lazy-missing', '[\\s\\S]*?<\\/think>', 'g', '', 'prose'],
  ['lead-greedy-missing', '([\\s\\S]*)<END>', 'g', '$1', 'prose'], ['lead-greedy-dot-s', '(.*)<status>(.*)', 'gs', '$1', 'prose'],
  ['lead-lazy-status', '([\\s\\S]*?)<status>([\\s\\S]*?)<\\/status>', 'g', '$1<b>$2</b>', 'proseStatus'],
  ['lead-lazy-status-missing', '([\\s\\S]*?)<status>([\\s\\S]*?)<\\/status>', 'g', '$1<b>$2</b>', 'prose'],
  ['lead-dot-line', '(.*?)\\[(.*?)\\|(.*?)\\|(.*?)\\]', 'g', '$1<$2>', 'proseStatus'], ['lead-dot-oneline', '(.*?)\\[(.*?)\\|(.*?)\\|(.*?)\\]', 'g', '$1<$2>', 'oneLine'],
  ['hp', '\\[HP:\\s*(\\d+)\\/(\\d+)\\]\\s*\\[MP:\\s*(\\d+)\\/(\\d+)\\]', 'g', '$1-$2-$3-$4', 'proseStatus'], ['newlines', '\\n{3,}', 'g', '\n\n', 'prose'],
  ['trim-end', '\\s+$', 'g', '', 'prose'], ['trim-lines', '^\\s+|\\s+$', 'gm', '', 'lines'], ['blank-groups', '(?:\\s*\\n\\s*){2,}', 'g', '\n', 'prose'],
  ['lookbehind-container', '(?<=<content>[\\s\\S]*)\\n(?=[\\s\\S]*<\\/content>)', 'g', '<br>', 'prose'],
  ['lookbehind-tag', '(?<!<[^>]*)"([^"]*)"(?![^<]*>)', 'g', '<q>$1</q>', 'html'], ['outside-tag', '"([^"]*)"(?![^<]*>)', 'g', '<q>$1</q>', 'html'],
  ['tempered', '((?:(?!<status>)[\\s\\S])*)<status>', 'g', '$1', 'prose'], ['tempered-anchored', '^((?:(?!<status>)[\\s\\S])*)<status>', 'g', '$1', 'prose'],
  ['fields', '<status>\\s*(?:name:\\s*(.*?)\\n)?(?:hp:\\s*(.*?)\\n)?([\\s\\S]*?)<\\/status>', 'g', '<b>$1|$2|$3</b>', 'proseStatus'],
  ['particles', '([가-힣]+)(은|는|이|가)\\s', 'g', '$1[$2]', 'prose'], ['each-line', '^(.*)$', 'gm', '<p>$1</p>', 'lines'], ['pairs', '(.+)\\n(.+)', 'g', '$2\n$1', 'lines'],
  ['novice-lazy', '<status>(.|\\n)*?<\\/status>', 'g', '', 'proseStatus'], ['novice-greedy', '(.|\\n)*<\\/status>', 'g', '', 'proseStatus'],
  ['novice-greedy-missing', '(.|\\n)*<\\/none>', 'g', '', 'prose'], ['novice-lazy-missing', '(.|\\n)*?<\\/none>', 'g', '', 'prose'],
  ['emoji', '\\p{Extended_Pictographic}', 'gu', '', 'prose'], ['named', '(?<name>[^:\\n]+):\\s*(?<text>.+)', 'g', '$<text>=$<name>', 'proseStatus'],
  ['ignore-case', 'lantern|coat|roof', 'gi', '[$&]', 'prose'], ['nested-tags', '<(\\w+)[^>]*>([\\s\\S]*?)<\\/\\1>', 'g', '$2', 'html'],
  ['after-last', '[\\s\\S]*\\n\\n([\\s\\S]+)$', '', '$1', 'prose'], ['last-paragraph', '([\\s\\S]*)\\n([^\\n]+)$', 'g', '$2', 'prose'],
  ['question-lines', '^(?=.*\\?).*$', 'gm', '?', 'lines'], ['word-space', '(\\w+\\s+)*:', 'g', '', 'prose'],
  ['html-strip', '<[^>]+>', 'g', '', 'html'], ['any', '.*', 'gs', 'x', 'prose'], ['first-char-class', '[^<]*<b>', 'g', '', 'prose'],
  ...moreRules,
  ['two-sections', '([\\s\\S]*?)\\n---\\n([\\s\\S]*)', '', '<div>$1</div><div>$2</div>', 'prose'], ['split-image', '(.*)(<img[^>]*>)(.*)', 'gs', '$2$1$3', 'prose'],
]
const out = []
for (const [name, pattern, flags, replacement, kind] of rules) for (const size of [2000, 8000, 20000, 60000, 200000]) {
  if (out.at(-1)?.name === name && out.at(-1).ms > 1500) break
  const input = texts[kind](size), regex = new RegExp(pattern, flags)
  let ms = Infinity, output
  for (let run = 0; run < 2; run++) {
    regex.lastIndex = 0
    const start = performance.now(); output = input.replace(regex, replacement); ms = Math.min(ms, performance.now() - start)
    if (ms > 2000) break
  }
  out.push({ name, pattern, flags, replacement, size, input, output, ms })
}
writeFileSync(process.argv[2], JSON.stringify(out))
