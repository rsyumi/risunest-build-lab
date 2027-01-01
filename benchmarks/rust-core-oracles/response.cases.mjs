// Writes tests/fixtures/rust-core/response/application.cases.json, the synthetic replies of the response oracle
// (`response.oracle.test.ts`). Each case overrides the Ollama baseline (`tests/fixtures/native-generation/ollama-text.json`):
// `root`, `preset`, `character` and `conversation` are merged into it and `messages` replaces its messages. `reply` is
// what the synthetic provider answers: `{ content }` from Ollama, `{ multiline }` as OpenAI choices of a `gpt` model
// with `genTime` 2 over plain fetch (an empty one as a NovelList reply without a line), or `{ stream }` as Ollama content chunks with streaming on in the `off` display mode.
// `finish` gives the finish reason of an OpenAI reply, one for each choice of `{ multiline }`, whose choices otherwise
// end with `stop`. With it a `gpt` model also sends `{ content }` and `{ stream }`.
// `hooks` registers that many `editoutput` plugin hooks, answered in call order by `replies`
// (`{ value }`, `{ suffix }` appended to the input, `{ null }`, `{ undefined }`, `{ throw }`); `listeners` registers
// `chatOutput` listeners, which run after what the Rust stage reproduces.
// It also writes tests/fixtures/rust-core/response/variants.cases.json, stored messages and values for
// `precomputedResponseVariants`. Add cases here, run `node benchmarks/rust-core-oracles/response.cases.mjs`, then
// regenerate the expected files with RUST_CORE_ORACLE_WRITE=1.
import { writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const cases = []
const add = (id, values) => cases.push({ id, ...values })
const script = (pattern, out, type = 'editoutput', flag) => ({
    comment: '', in: pattern, out, type, ...(flag === undefined ? {} : { flag, ableFlag: true }),
})
const message = (role, data, chatId) => ({ role, data, chatId })
const history = [
    message('user', ' First question. ', 'message-a'),
    message('char', '<Thoughts>Previous hidden thought.</Thoughts> First answer. ', 'message-b'),
    message('user', ' Second question. ', 'message-c'),
]
// A continued reply extends the last message, which the send leaves in place.
const continued = (data) => [...history, { role: 'char', data, chatId: 'continue-base', saying: 'character', time: 100 }]
const emotions = [['Happy', 'happy-asset'], ['Sad', 'sad-asset']]
// Prompt preparation reads the inlay instructions, which `updateInlayScreen` fills in the app.
const genData = (fields) => ({ prompt: '', negative: '', instructions: '', emotionInstructions: '', ...fields })
const emotionInlay = { inlayViewScreen: true, viewScreen: 'emotion', emotionImages: emotions, newGenData: genData({ emotionInstructions: 'Pick one of {{slot}}.' }) }

// Trimming and CBS.
add('plain-trim', { reply: { content: '  Synthetic reply.\n ' } })
add('plain-empty', { reply: { content: ' \n\t ' } })
add('cbs-char', { reply: { content: 'Hello {{char}}.' } })
add('cbs-getvar', { conversation: { scriptstate: { $mood: 'calm' } }, reply: { content: 'Mood: {{getvar::mood}}.' } })
add('cbs-setvar-pass', { reply: { content: 'Hello{{setvar::mood::happy}} there.' } })
add('cbs-emotion-literal', { reply: { content: 'Look {{emotion::Happy}}.' } })

// Regex scripts in editoutput mode.
add('script-escaped-buffered-reply', {
    character: { escapeOutput: true, customscript: [script('\uE9BAtag', '\uE9BAmatched')] },
    messages: continued('Prefix (unchanged): '),
    continue: true,
    reply: { content: '{{char}} (tag).' },
})

add('script-replace', {
    character: { customscript: [
        script('cat', 'dog', 'editoutput', 'g'), script('cat', 'cow', 'editinput', 'g'),
        script('cat', 'fish', 'editprocess', 'g'), script('cat', 'bird', 'editdisplay', 'g'),
    ] },
    reply: { content: ' A cat and a cat. ' },
})
add('script-order', { character: { customscript: [script('a', 'b', 'editoutput', 'g'), script('b', 'c', 'editoutput', 'g')] }, reply: { content: 'aab' } })
add('script-preset-first', {
    preset: { regex: [script('Hello', 'Hi', 'editoutput', 'g')] },
    character: { customscript: [script('Hi', 'Hey', 'editoutput', 'g')] },
    reply: { content: 'Hello there.' },
})
add('script-cbs-replacement', { character: { customscript: [script('NAME', '{{char}}', 'editoutput', 'g')] }, reply: { content: 'I am NAME.' } })
// CBS that a result holds is read again, up to five times, before the next rule.
const nested = { conversation: { scriptstate: { $mood: 'calm', $inner: '{{getvar::mood}}', $outer: '{{getvar::inner}}', $loop: 'x{{getvar::loop}}' } } }
add('script-cbs-again', { ...nested, character: { customscript: [script('NAME', '{{getvar::outer}}', 'editoutput', 'g'), script('calm', 'quiet', 'editoutput', 'g')] },
    reply: { content: '{{getvar::outer}}, I am NAME.' } })
add('script-cbs-again-limit', { ...nested, character: { customscript: [script('absent', 'A'), script('NAME', 'NAME')] }, reply: { content: '{{getvar::loop}} NAME.' } })
add('script-cbs-again-changed', { ...nested, character: { customscript: [script('NAME', 'name')] }, reply: { content: '{{getvar::loop}} NAME.' } })
add('script-cbs-again-move', { ...nested, character: { customscript: [script('NAME', '@@move_top {{getvar::outer}}')] }, reply: { content: 'I am NAME.' } })
add('stream-cbs-again', { ...nested, character: { customscript: [script('NAME', '{{getvar::outer}}', 'editoutput', 'g'), script('calm', 'quiet', 'editoutput', 'g')] },
    reply: { stream: ['I am NA', 'ME, ', '{{getvar::loop}}.'] } })
add('script-emo', {
    character: { emotionImages: emotions, customscript: [script('smile', '@@emo Happy')] },
    reply: { content: 'I smile.' },
})
add('script-emo-unknown', {
    character: { emotionImages: emotions, customscript: [script('smile', '@@emo Missing')] },
    reply: { content: 'I smile.' },
})
add('script-inject-new', { character: { customscript: [script('secret', '@@inject')] }, reply: { content: 'A secret word.' } })
add('script-repeat-back-new', { character: { customscript: [script('First', '@@repeat_back end')] }, reply: { content: 'Reply.' } })
add('script-move-bottom', { character: { customscript: [script('\\[note\\]', '@@move_bottom', 'editoutput', 'g')] }, reply: { content: '[note] Body text.' } })

// Incomplete-response removal and the inlay.
add('incomplete-trim', { root: { removeIncompleteResponse: true }, reply: { content: 'Done. And then' } })
add('incomplete-astral', { root: { removeIncompleteResponse: true }, reply: { content: 'Hi! Wow 🦊' } })
add('incomplete-none', { root: { removeIncompleteResponse: true }, reply: { content: 'no stop here' } })
add('incomplete-cjk', { root: { removeIncompleteResponse: true }, reply: { content: '좋아요。 그리고 다음' } })
add('inlay-emotion', {
    character: emotionInlay,
    reply: { content: 'Hi <Emotion="Happy"> and <emotion="Sad">.' },
})
add('inlay-emotion-lazy', {
    character: emotionInlay,
    reply: { content: 'A <Emotion="a">b"> B <Emotion="">x"> C <Emotion="line\nbreak"> D <EMOTION="Up">' },
})
// The inlay replaces tags only on the emotion screen; without the inlay the emotion screen classifies after the stage.
add('inlay-other-screen', { character: { inlayViewScreen: true, viewScreen: 'none', emotionImages: emotions }, reply: { content: 'Keep <Emotion="Happy">.' } })

// Plugin editoutput hooks, recorded as host tapes.
add('hook-replace', { hooks: 1, replies: [{ value: 'Hooked {{char}}.' }], reply: { content: ' raw ' } })
add('hook-chain', { hooks: 2, replies: [{ null: true }, { suffix: ' [two]' }], reply: { content: 'Base.' } })
add('hook-undefined', { hooks: 1, replies: [{ undefined: true }], reply: { content: 'Kept.' } })
add('hook-empty-string', { hooks: 1, replies: [{ value: '' }], reply: { content: 'Gone.' } })
add('hook-throw', { hooks: 1, replies: [{ throw: 'Synthetic hook failure.' }], reply: { content: '  Raw reply.  ' } })
add('hook-then-script', {
    hooks: 1, replies: [{ suffix: ' cat' }],
    character: { customscript: [script('cat', 'dog', 'editoutput', 'g')] },
    reply: { content: 'A cat' },
})

// Continue: the reply extends the last message, which runs the scripts twice.
add('continue-plain', { messages: continued('Prefix: '), continue: true, reply: { content: ' more words.' } })
add('continue-trim-base', { messages: continued('  Spaced base'), continue: true, reply: { content: ' tail  ' } })
add('continue-hooks', { messages: continued('Base'), continue: true, hooks: 1, replies: [{ suffix: ' [a]' }, { suffix: ' [b]' }], reply: { content: ' next' } })
add('continue-hook-throw', {
    messages: continued('Base'), continue: true, hooks: 1, replies: [{ suffix: ' [a]' }, { throw: 'Second run failure.' }],
    reply: { content: ' next ' },
})
add('continue-inject', { messages: continued('Before: '), continue: true, character: { customscript: [script('secret', '@@inject')] }, reply: { content: 'secret word.' } })
add('continue-repeat-back', {
    messages: continued('Prefix:'), continue: true, character: { customscript: [script('First', '@@repeat_back end')] },
    reply: { content: ' Reply.' },
})
add('continue-emo-twice', {
    messages: continued('I'), continue: true,
    character: { emotionImages: emotions, customscript: [script('smile', '@@emo Happy')] },
    reply: { content: ' smile.' },
})
add('continue-empty', { messages: [], continue: true, reply: { content: 'Nothing to continue.' } })
add('continue-incomplete', { messages: continued('Start. '), continue: true, root: { removeIncompleteResponse: true }, reply: { content: 'middle' } })

// Multiple outputs become response variants of one message.
add('multiline-two', { reply: { multiline: [' First option. ', 'Second option.'] } })
add('multiline-scripts', {
    character: { customscript: [script('cat', 'dog', 'editoutput', 'g')] }, hooks: 1,
    replies: [{ suffix: ' [1]' }, { suffix: ' [2]' }, { suffix: ' [3]' }],
    reply: { multiline: ['cat one', 'cat two', 'cat three'] },
})
add('multiline-setvar', { reply: { multiline: ['Pick{{setvar::pick::one}}', 'Other{{setvar::pick::two}}'] } })
add('multiline-incomplete', { root: { removeIncompleteResponse: true }, reply: { multiline: ['One. two', 'Three'] } })
add('multiline-emo', {
    character: { emotionImages: emotions, customscript: [script('smile', '@@emo Happy'), script('cry', '@@emo Sad')] },
    reply: { multiline: ['I smile.', 'I cry.'] },
})
add('multiline-hook-throw', { hooks: 1, replies: [{ suffix: ' [1]' }, { throw: 'Second output failure.' }], reply: { multiline: ['First. ', ' Second. '] } })
// A multiline reply with no results commits nothing and keeps the last message as its output target. The send's start
// pass leaves `{{getvar::later}}` as the setter it reads, so the stage's current-chat pass writes a row and a variable.
const later = { scriptstate: { $later: '{{setvar::seen::1}}' } }
add('multiline-empty-tail', { hooks: 1, replies: [{ suffix: ' [h]' }], reply: { multiline: [] } })
add('multiline-empty-tail-parsed', {
    conversation: later, messages: [message('user', 'Q {{getvar::later}}', 'message-a'), message('char', 'Tail.', 'message-b')],
    reply: { multiline: [] },
})
add('multiline-empty-no-rows', { messages: [], reply: { multiline: [] } })
// The target is found again by its chatId after the pass, so a tail whose chatId an earlier row repeats is lost.
add('multiline-empty-tail-repeated-id', {
    conversation: later, messages: [message('user', 'Q {{getvar::later}}', 'repeated'), message('char', 'Tail.', 'repeated')],
    reply: { multiline: [] },
})
// A reroll in progress records every output commit in its recovery outputs.
add('reroll-recovery-outputs', {
    conversation: { rerollRecovery: { attemptId: 'attempt-a', phase: 'generating', startIndex: 3, anchorId: 'message-c', original: [], responseCount: 1, outputs: {} } },
    root: { genTime: 2 }, reply: { multiline: ['Rerolled one.', 'Rerolled two.'] },
})
add('reroll-recovery-continue', {
    messages: continued('Base'), continue: true,
    conversation: { rerollRecovery: { attemptId: 'attempt-b', phase: 'generating', startIndex: 3, original: [], responseCount: 1, outputs: { 'continue-base': { role: 'char', data: 'Old' } } } },
    reply: { content: ' more.' },
})
// The first output takes the ID of the continuation, once unchanged and once after someone edited it.
for (const [id, data] of [['reroll-recovery-continue-first', 'Base'], ['reroll-recovery-continue-first-edited', 'Before the edit.']]) add(id, {
    messages: continued('Base'), continue: true,
    conversation: { rerollRecovery: {
        attemptId: 'attempt-first', phase: 'generating', startIndex: 3, anchorId: 'message-c', original: [], responseCount: 1,
        outputs: { 'continue-base': { ...continued(data).at(-1) } }, firstOutput: { id: 'continue-base', offset: 0 },
    } },
    reply: { content: ' more.' },
})
// History gained a row before the first output. The owner commits again under the oracle's pinned generation ID.
const rebasedOutput = { ...continued('Base').at(-1), chatId: '00000000-0000-4000-8000-000000000001' }
add('reroll-recovery-rebase', {
    messages: [message('user', 'Independent earlier edit.', 'message-before'), ...history, rebasedOutput],
    continue: true,
    conversation: { rerollRecovery: {
        attemptId: 'attempt-rebased', phase: 'generating', startIndex: 2, anchorId: 'message-b', original: [], responseCount: 1,
        outputs: { [rebasedOutput.chatId]: rebasedOutput }, firstOutput: { id: rebasedOutput.chatId, offset: 1 },
    } },
    reply: { content: ' more.' },
})
add('reroll-recovery-prepared', {
    conversation: { rerollRecovery: { attemptId: 'attempt-c', phase: 'prepared', startIndex: 3, original: [], responseCount: 1, outputs: {} } },
    reply: { content: 'Prepared only.' },
})

// The current-chat pass parses every stored message with runVar.
add('cbs-pass-history', {
    messages: [message('user', 'Hi{{setvar::seen::1}}', 'message-a'), message('char', 'Seen {{getvar::seen}}.', 'message-b')],
    reply: { content: 'Reply {{getvar::seen}}.' },
})

// A trigger that does not run in output mode leaves the reply to the stage.
add('trigger-start-only', {
    character: { triggerscript: [{ comment: '', type: 'start', conditions: [], effect: [{ type: 'setvar', operator: '=', var: 'started', value: '1' }] }] },
    reply: { content: 'After start.' },
})

// The WebView speaks the stage's result after the send, so Auto Speech leaves the stage to apply the reply.
add('tts-auto-speech', { root: { ttsAutoSpeech: true }, hooks: 1, replies: [{ suffix: ' [h]' }], reply: { content: 'Spoken.' } })

add('output-trigger', {
    character: { triggerscript: [{ comment: '', type: 'output', conditions: [], effect: [{ type: 'setvar', operator: '=', var: 'seen', value: 'yes' }] }] },
    hooks: 1, replies: [{ suffix: ' [h]' }], reply: { content: 'Triggered.' },
})
add('chat-output-listener', { listeners: 1, hooks: 1, replies: [{ suffix: ' [h]' }], reply: { content: 'Listened.' } })

// An enabled inlay screen with no tags still applies the edited output.
add('inlay-imggen-no-tag', {
    character: { inlayViewScreen: true, viewScreen: 'imggen', newGenData: genData({ prompt: 'best quality, {{slot}}', instructions: 'Describe the scene.' }) }, hooks: 1, replies: [{ suffix: ' [h]' }],
    reply: { content: 'No image tag.' },
})

// A stream publishes every snapshot through the scripts, each trimmed to its last punctuation first.
add('stream-incomplete-trim', {
    root: { removeIncompleteResponse: true }, character: { customscript: [script('Sec$', 'Sec.')] },
    reply: { stream: ['No stop yet', '. Sec', 'ond', ' part! Tail'] },
})

// `@@inject` writes a row that exists: the row of a stream or of a Continue. A later rule of the run reads it.
add('stream-inject', {
    character: { customscript: [script('secret', '@@inject'), script('END$', '[{{lastmessage}}]')] },
    reply: { stream: ['A sec', 'ret word', '. END'] },
})
add('continue-inject-read', {
    messages: continued('Before: '), continue: true,
    character: { customscript: [script('secret', '@@inject'), script('^(Before.*)END$', '$1[{{lastmessage}}]')] },
    reply: { content: 'secret word. END' },
})

// Why a reply ended is stored with it, and each choice has its own reason.
add('finish-length', { reply: { content: 'Cut off in the', finish: 'length' } })
add('finish-hook-throw', { hooks: 1, replies: [{ throw: 'Synthetic hook failure.' }], reply: { content: ' Cut off in the ', finish: 'max_tokens' } })
add('continue-finish-stop', { messages: continued('Prefix: '), continue: true, reply: { content: ' more words.', finish: 'stop' } })
add('multiline-finish-each', { root: { genTime: 3 }, reply: { multiline: ['Cut off in the', 'No reason.', 'Complete.'], finish: ['MAX_TOKENS', null, 'stop'] } })
add('multiline-finish-first-missing', { reply: { multiline: ['No reason.', 'Cut off in the'], finish: [null, 'length'] } })
add('stream-finish-length', { reply: { stream: ['Cut off', ' in the'], finish: 'length' } })
// A stream that continues a message gives it the information of the new reply.
const informed = continued('Prefix:').map((row, index) => index < 3 ? row : { ...row, promptInfo: { promptName: 'Earlier' },
    generationInfo: { model: 'earlier-model', generationId: 'earlier', stopReason: 'length', truncated: true } })
add('stream-continue', { messages: informed, continue: true, reply: { stream: [' more', ' words.'] } })
add('stream-continue-finish', { messages: informed, continue: true, reply: { stream: [' more', ' words in the'], finish: 'max_output_tokens' } })

// `precomputedResponseVariants` over stored messages, called directly: the stage's output message always carries the
// send's text generation id, so a group id from any other value is reachable only here.
const variants = []
const variant = (id, fields, values = ['First.', 'Second.']) =>
    variants.push({ id, message: { role: 'char', data: 'Stored.', saying: 'character', time: 100, ...fields }, values })
variant('chat-id-text', { chatId: 'generation' })
variant('chat-id-number', { chatId: 5 })
variant('chat-id-fraction', { chatId: 1e-7 })
variant('chat-id-large', { chatId: 1e21 })
variant('chat-id-false', { chatId: false })
variant('chat-id-empty', { chatId: '' })
variant('chat-id-array', { chatId: [1, null, 'a', [2, 3]] })
variant('chat-id-object', { chatId: { a: 1 } })
variant('chat-id-to-string-key', { chatId: { toString: 'x' } })
variant('chat-id-null', { chatId: null, generationInfo: { generationId: 7 } })
variant('generation-id', { generationInfo: { generationId: 'from-info' } })
variant('generation-info-null', { generationInfo: null })
variant('generation-info-text', { generationInfo: 'info' })
variant('no-id', {})
variant('existing-variants', { chatId: 'generation', responseVariants: { groupId: 'old', selectedId: 'old:0', candidates: [] }, extra: true })
variant('three-values', { chatId: 'generation' }, ['A', 'B', 'C'])

// One case per line keeps the cases readable in review.
for (const [name, list] of [['application', cases], ['variants', variants]]) {
    const ids = new Set()
    for (const entry of list) { if (ids.has(entry.id)) throw new Error(`duplicate case ${entry.id}`); ids.add(entry.id) }
    const text = `{"schema":1,"cases":[\n${list.map((entry) => JSON.stringify(entry)).join(',\n')}\n]}\n`
    JSON.parse(text)
    writeFileSync(fileURLToPath(new URL(`../../tests/fixtures/rust-core/response/${name}.cases.json`, import.meta.url)), text)
    console.log(`${name}: ${list.length} cases`)
}
