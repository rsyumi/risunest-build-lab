import { describe, expect, it } from 'vitest'
import { buildMatcher, type ReadyMatcher } from '../textSearch'
import {
    appendFound, countMatches, MatchChoice, MatchRanges, matchAt, placeOfMatch, previewReplacements, snippet, totalMatches,
    type FoundMessage, type MessageText,
} from './matches'

const ready = (query: string, regex = false): ReadyMatcher => {
    const matcher = buildMatcher(query, { matchCase: false, regex })
    if (matcher.kind !== 'ready') throw new Error(matcher.kind)
    return matcher
}

function find(matcher: ReadyMatcher, texts: Record<number, string>, ids: Record<number, string> = {}): FoundMessage[] {
    const found: FoundMessage[] = []
    for (const index of Object.keys(texts).map(Number).sort((left, right) => right - left)) {
        const message: MessageText = { index, chatId: ids[index], role: 'char', data: texts[index] }
        const count = countMatches(message.data, matcher.pattern)
        if (count) appendFound(found, message, count)
    }
    return found
}

function lineTexts(text: string, matcher: ReadyMatcher, merge: boolean): string[] {
    const [message] = find(matcher, { 0: text })
    const ranges = new MatchRanges(matcher)
    return ranges.lines(message, merge).map(line =>
        snippet(text, ranges.of(message), line, merge).map(part => part.nth === undefined ? part.text : `[${part.text}]`).join(''))
}

describe('counting', () => {
    it('skips empty matches without stopping at them', () => {
        expect(countMatches('a😀aa', ready('a*', true).pattern)).toBe(2)
        expect(countMatches('a\nb', ready('^', true).pattern)).toBe(0)
    })

    it('numbers the matches over the whole list, newest message first', () => {
        const found = find(ready('x'), { 0: 'x', 3: 'x x', 7: 'xxx', 8: 'none' })
        expect(totalMatches(found)).toBe(6)
        expect([-1, 0, 2, 3, 4, 5, 6].map(ordinal => matchAt(found, ordinal))).toEqual([
            null, { index: 7, nth: 0 }, { index: 7, nth: 2 }, { index: 3, nth: 0 }, { index: 3, nth: 1 }, { index: 0, nth: 0 }, null,
        ])
        expect([0, 3, 5, 6].map(ordinal => placeOfMatch(found, ordinal))).toEqual([0, 1, 2, -1])
        expect(matchAt([], 0)).toBeNull()
    })
})

describe('lines', () => {
    it('puts neighboring matches of a paragraph on one line', () => {
        expect(lineTexts('moon and moon and moon', ready('moon'), true)).toEqual(['[moon] and [moon] and [moon]'])
        expect(lineTexts('moon\nmoon', ready('moon'), true)).toEqual(['[moon]', '[moon]'])
    })

    it('starts a new line once the matches are far apart', () => {
        const far = 'moon' + '.'.repeat(40) + 'moon'
        expect(lineTexts(far, ready('moon'), true)).toEqual([`[moon]${'.'.repeat(40)}[moon]`, `…${'.'.repeat(18)}[moon]`])
    })

    it('gives every match a line of its own where each is chosen alone', () => {
        expect(lineTexts('moon and moon', ready('moon'), false)).toEqual(['[moon] and moon', 'moon and [moon]'])
    })

    it('cuts the text before a match at a whole character, and keeps to the paragraph', () => {
        const text = `first\n${'😀'.repeat(20)}a moon${' tail'.repeat(40)}\nlast`
        const [line] = lineTexts(text, ready('moon'), true)
        expect(line.startsWith(`…${'😀'.repeat(8)}a [moon]`)).toBe(true)
        expect(line).not.toContain('last')
        expect(line.length).toBeLessThan(130)
    })

    it('marks a bounded number of matches for a pattern that matches every character', () => {
        const [line] = lineTexts('ab'.repeat(200), ready('.', true), true)
        expect(line.split('[').length - 1).toBe(40)
        expect(line.replace(/[[\]]/g, '')).toBe('ab'.repeat(61))
    })

    it('shortens a match that runs on', () => {
        const [line] = lineTexts('a'.repeat(5_000), ready('a+', true), true)
        expect(line).toBe(`[${'a'.repeat(200)}…]`)
    })
})

it('previews what each match becomes, only as far as it is shown', () => {
    expect(previewReplacements('ab ac ad', ready('a(.)', true), '$1!', 2)).toEqual(['b!', 'c!'])
    expect(previewReplacements('a a', ready('a'), '$1', 2)).toEqual(['$1', '$1'])
})

describe('choice', () => {
    const found = find(ready('x'), { 0: 'x', 3: 'x x', 7: 'xxx' }, { 3: 'three', 7: 'seven' })
    const [seven, three] = found

    it('counts what is chosen by match, message and list', () => {
        const total = totalMatches(found)
        const one = MatchChoice.all.toggle(7, 1)
        expect([one.countOf(total), one.has(7, 1), one.has(7, 0), one.countIn(seven)]).toEqual([total - 1, false, true, seven.count - 1])
        expect(one.toggle(7, 1).countOf(total)).toBe(total)
        const without = one.withMessage(seven, false).withMessage(three, false)
        expect(without.countOf(total)).toBe(total - seven.count - three.count)
        expect(without.withMessage(seven, true).countOf(total)).toBe(total - three.count)

        const only = MatchChoice.none.toggle(7, 1)
        expect([only.countOf(total), only.has(7, 1), only.has(7, 0), only.countIn(seven), only.countIn(three)]).toEqual([1, true, false, 1, 0])
        expect(only.withMessage(seven, true).countOf(total)).toBe(seven.count)
        expect(only.withMessage(seven, false).countOf(total)).toBe(0)
    })

    it('follows a message that moved, and leaves out one whose text changed', () => {
        const next = find(ready('x'), { 2: 'x x x x', 6: 'xxx', 9: 'x' }, { 2: 'three', 6: 'seven', 9: 'new' })
        const total = totalMatches(next)
        const but = MatchChoice.all.toggle(7, 1).toggle(3, 0).toggle(0, 0).carryOver(found, next)
        expect([but.has(6, 1), ...next.map(message => but.countIn(message)), but.countOf(total)]).toEqual([false, 1, 2, 0, 3])
        const only = MatchChoice.none.toggle(7, 1).toggle(3, 0).carryOver(found, next)
        expect([only.has(6, 1), ...next.map(message => only.countIn(message)), only.countOf(total)]).toEqual([true, 0, 1, 0, 1])
    })
})
