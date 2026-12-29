import { describe, expect, it } from 'vitest'
import type { Message } from './database.svelte'
import { mergeUnsavedMessages } from './unsavedMessageMerge'

const row = (chatId: string | undefined, data: string, fields: Partial<Message> = {}): Message =>
    ({ role: 'char', data, ...(chatId && { chatId }), ...fields }) as Message
const history = [row('m1', 'one'), row('m2', 'two'), row('m3', 'three')]
const answered = [...history, row('reply', 'answer')]
const texts = (rows: readonly Message[]) => rows.map((message) => message.data)

describe('unsaved message rows meet an answer that was stored', () => {
    it.each<[string, Message[], string[]]>([
        ['a new message', [...history, row('new', 'added')], ['one', 'two', 'three', 'added', 'answer']],
        ['a message before the last one', [...history.slice(0, 2), row('new', 'added'), history[2]], ['one', 'two', 'added', 'three', 'answer']],
        ['an edited message', [history[0], row('m2', 'edited'), history[2]], ['one', 'edited', 'three', 'answer']],
        ['a removed last message', history.slice(0, 2), ['one', 'two', 'answer']],
        ['a removed last message and a new one', [...history.slice(0, 2), row('new', 'added')], ['one', 'two', 'added', 'answer']],
        ['no message left', [], ['answer']],
        ['another history', [row('new', 'added')], ['added', 'answer']],
        ['messages in another order', [history[1], history[0], history[2]], ['two', 'one', 'three', 'answer']],
        ['a new message that is stored already', [...history, row('reply', 'answer')], ['one', 'two', 'three', 'answer']],
    ])('%s', (_name, live, expected) => {
        expect(texts(mergeUnsavedMessages(history, live, answered, 'reply'))).toEqual(expected)
    })

    it('keeps a new message below what others stored before it', () => {
        const live = [...history, row('new', 'added')]
        // An answer that streams has its place before the messages that follow it.
        expect(texts(mergeUnsavedMessages(history, live, answered))).toEqual(['one', 'two', 'three', 'answer', 'added'])
        expect(texts(mergeUnsavedMessages(history, live, [...history, row('other', 'of another window'), row('reply', 'answer')], 'reply')))
            .toEqual(['one', 'two', 'three', 'of another window', 'added', 'answer'])
    })

    it('keeps a new message below an answer that was there before', () => {
        expect(texts(mergeUnsavedMessages(answered, [...answered, row('new', 'added')], [...history, row('reply', 'answer again')])))
            .toEqual(['one', 'two', 'three', 'answer again', 'added'])
    })

    it('keeps a new message below the message an answer went on from', () => {
        const live = [...history, row('new', 'added')]
        expect(texts(mergeUnsavedMessages(history, live, [...history.slice(0, 2), row('m3', 'three and more')])))
            .toEqual(['one', 'two', 'three and more', 'added'])
        // A buffered answer gives the message its own ID.
        expect(texts(mergeUnsavedMessages(history, live, [...history.slice(0, 2), row('reply', 'three and more')])))
            .toEqual(['one', 'two', 'three and more', 'added'])
    })

    it('leaves out an edit of a message that the store removed, and changes only the edited fields', () => {
        const live = [row('m1', 'one', { disabled: true }), row('m2', 'edited'), history[2]]
        expect(mergeUnsavedMessages(history, live, [row('m1', 'one again'), history[2], row('reply', 'answer')]))
            .toEqual([row('m1', 'one again', { disabled: true }), history[2], row('reply', 'answer')])
    })

    it('brings a removed message back only for an edit, not for its first ID', () => {
        const old = [history[0], row(undefined, 'two'), row(undefined, 'three')]
        const merge = (...live: Message[]) => texts(mergeUnsavedMessages(old, [history[0], ...live], [history[0]], undefined, true))
        expect(merge(row('m2', 'two'), old[2])).toEqual(['one'])
        expect(merge(row('m2', 'edited'), row(undefined, 'edited too'))).toEqual(['one', 'edited', 'edited too'])
    })

    it('follows messages that another writer moved, also when they share an ID', () => {
        const old = [row('same', 'one'), row('same', 'two'), row('m3', 'three'), row('m4', 'four')]
        expect(texts(mergeUnsavedMessages(old, [row('same', 'edited'), old[1], row('new', 'added'), old[2], old[3]], [old[1], old[0], old[3], old[2]])))
            .toEqual(['two', 'added', 'edited', 'four', 'three'])
    })

    it('finds messages without an ID of their own by their place', () => {
        const old = [row(undefined, 'one'), row(undefined, 'two'), row('same', 'three'), row('same', 'four')]
        const stored = [row('a', 'one'), row('b', 'two'), row('same', 'three'), row('c', 'four'), row('reply', 'answer')]
        const live = [old[0], row(undefined, 'edited'), old[2], old[3], row('new', 'added')]
        expect(mergeUnsavedMessages(old, live, stored, 'reply'))
            .toEqual([stored[0], row('b', 'edited'), stored[2], stored[3], row('new', 'added'), stored[4]])
    })
})
