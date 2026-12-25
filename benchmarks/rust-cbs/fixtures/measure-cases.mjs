// Templates whose cost grows with their length or with the history, timed by `run.mjs measure`.
import { hostSnapshots } from './host-cases.mjs';

const row = '[panel]{{getvar::score}}:{{equal::{{getvar::score}}::7}}/{{arrayelement::{{split::a,b,c::,}}::1}}/{{#when::var::enabled}}{{upper::yes}}{{:else}}x{{/when}}[/panel]';
const message = i => ({ role: i % 2 ? 'char' : 'user', data: `Line ${i} of {{user}}. ` + 'Synthetic words in one message. '.repeat(8), chatId: `m${i}` });

export function measureCases() {
  const snapshot = messages => {
    const value = JSON.parse(JSON.stringify(hostSnapshots.full));
    const chat = value.database.characters[0].chats[0];
    chat.scriptstate = { $score: '7', $enabled: '1' };
    chat.message = Array.from({ length: messages }, (_, i) => message(i));
    return value;
  };
  return [
    { id: 'heavy-1000', text: row.repeat(1000), messages: 4 },
    { id: 'plain-100k', text: '{{user}}' + 'Plain words without a template. '.repeat(3200), messages: 4 },
    ...[2000, 4000].flatMap(messages => [
      { id: `userhistory-${messages}`, text: '{{userhistory}}', messages },
      { id: `history-role-${messages}`, text: '{{history::role}}', messages },
    ]),
  ].map(({ messages, ...item }) => ({ ...item, runs: 15, snapshot: snapshot(messages) }));
}
