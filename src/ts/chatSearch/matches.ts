import { findRanges, nonEmptyMatches, replacementFor, type ReadyMatcher, type TextRange } from '../textSearch'

/** The index of the first message, which stands before message 0. */
export const FIRST_MESSAGE_INDEX = -1

export const FIRST_LINES = 3
export const MORE_LINES = 20
const LINE_SPAN = 32
const CONTEXT_BEFORE = 18
const CONTEXT_AFTER = 90
const LONGEST_HIT = 200
/** About as many as fit in a line, for a pattern that matches every character. */
const MOST_MARKS = 40

export interface MessageText {
    readonly index: number
    readonly chatId?: string
    readonly role: 'user' | 'char'
    readonly data: string
}

/** A message with matches. The ranges are computed when they are needed, since one message can hold thousands. */
export interface FoundMessage extends MessageText {
    readonly count: number
    /** How many matches the list shows ahead of this message. */
    readonly before: number
    /** Set where the places are known and are not those of the pattern, as after a replace. */
    readonly places?: readonly TextRange[]
}

/** The `nth` match of a message. */
export interface MatchPosition {
    readonly index: number
    readonly nth: number
}

/** The matches one line of the list shows: `from` up to, not including, `to`. */
export interface MatchLine {
    readonly from: number
    readonly to: number
}

export interface SnippetPart {
    readonly text: string
    /** The match this part is. */
    readonly nth?: number
}

export function countMatches(text: string, pattern: RegExp): number {
    let count = 0
    pattern.lastIndex = 0
    for (let match = pattern.exec(text); match; match = pattern.exec(text)) {
        if (match[0].length > 0) count++
        else pattern.lastIndex += pattern.unicode && (text.codePointAt(pattern.lastIndex) ?? 0) > 0xffff ? 2 : 1
    }
    return count
}

/** Places a message in the list after those already found. */
export function appendFound(found: FoundMessage[], message: MessageText, count: number, places?: readonly TextRange[]): void {
    found.push({ ...message, count, before: totalMatches(found), places })
}

export function totalMatches(found: readonly FoundMessage[]): number {
    const last = found.at(-1)
    return last ? last.before + last.count : 0
}

/** Where the message that holds the match shown at `ordinal` is in the list, or -1. */
export function placeOfMatch(found: readonly FoundMessage[], ordinal: number): number {
    if (ordinal < 0 || ordinal >= totalMatches(found)) return -1
    let low = 0
    let high = found.length - 1
    while (low < high) {
        const middle = (low + high + 1) >> 1
        if (found[middle].before <= ordinal) low = middle
        else high = middle - 1
    }
    return low
}

/** The match shown at `ordinal`, counted from 0 over the whole list. */
export function matchAt(found: readonly FoundMessage[], ordinal: number): MatchPosition | null {
    const message = found[placeOfMatch(found, ordinal)]
    return message ? { index: message.index, nth: ordinal - message.before } : null
}

export class MatchRanges {
    private readonly ranges = new WeakMap<FoundMessage, readonly TextRange[]>()
    private readonly merged = new WeakMap<FoundMessage, readonly MatchLine[]>()

    constructor(private readonly matcher: ReadyMatcher | null) {}

    of(found: FoundMessage): readonly TextRange[] {
        if (found.places) return found.places
        let ranges = this.ranges.get(found)
        if (!ranges) this.ranges.set(found, ranges = this.matcher ? findRanges(found.data, this.matcher.pattern) : [])
        return ranges
    }

    /** One line for each match, or with `merge` one for neighboring matches of a paragraph. */
    lines(found: FoundMessage, merge: boolean): readonly MatchLine[] {
        if (!merge) return Array.from({ length: found.count }, (_, nth) => ({ from: nth, to: nth + 1 }))
        let lines = this.merged.get(found)
        if (!lines) this.merged.set(found, lines = mergeLines(found.data, this.of(found)))
        return lines
    }
}

function mergeLines(text: string, ranges: readonly TextRange[]): MatchLine[] {
    const lines: MatchLine[] = []
    let from = 0
    for (let nth = 1; nth <= ranges.length; nth++) {
        if (nth < ranges.length && ranges[nth].end - ranges[from].start <= LINE_SPAN &&
            !text.slice(ranges[nth - 1].end, ranges[nth].start).includes('\n')) continue
        lines.push({ from, to: nth })
        from = nth
    }
    return lines
}

/**
 * The text around the matches of a line. Without `markAll` only the matches of the line itself are marked,
 * otherwise every match in the shown text is.
 */
export function snippet(text: string, ranges: readonly TextRange[], line: MatchLine, markAll: boolean): SnippetPart[] {
    const first = ranges[line.from]
    const last = ranges[line.to - 1]
    const paragraph = first.start === 0 ? 0 : text.lastIndexOf('\n', first.start - 1) + 1
    const paragraphEnd = text.indexOf('\n', last.end)
    let start = Math.max(paragraph, first.start - CONTEXT_BEFORE)
    const cut = start > paragraph
    if (cut) {
        if (isLowSurrogate(text, start)) start++
        while (start < first.start && text[start] === ' ') start++
    }
    let end = Math.min(paragraphEnd < 0 ? text.length : paragraphEnd, last.end + CONTEXT_AFTER)
    if (end < text.length && isLowSurrogate(text, end)) end--

    let from = line.from
    let to = line.to
    if (markAll) {
        while (from > 0 && ranges[from - 1].start >= start) from--
        while (to < ranges.length && ranges[to].end <= end) to++
        to = Math.min(to, from + MOST_MARKS)
    }
    const parts: SnippetPart[] = []
    const plain = (value: string) => { if (value) parts.push({ text: value }) }
    let at = start
    for (let nth = from; nth < to; nth++) {
        plain((nth === from && cut ? '…' : '') + text.slice(at, ranges[nth].start))
        parts.push({ text: shorten(text.slice(ranges[nth].start, ranges[nth].end)), nth })
        at = ranges[nth].end
    }
    plain(text.slice(at, end))
    return parts
}

const isLowSurrogate = (text: string, index: number) => {
    const code = text.charCodeAt(index)
    return code >= 0xdc00 && code <= 0xdfff
}

export function shorten(text: string): string {
    if (text.length <= LONGEST_HIT) return text
    const end = isLowSurrogate(text, LONGEST_HIT) ? LONGEST_HIT - 1 : LONGEST_HIT
    return text.slice(0, end) + '…'
}

/** What the first `limit` matches of a text are replaced by. */
export function previewReplacements(text: string, matcher: ReadyMatcher, replacement: string, limit: number): string[] {
    const inserted: string[] = []
    if (matcher.literal) return new Array<string>(limit).fill(shorten(replacement))
    for (const match of nonEmptyMatches(text, matcher.pattern)) {
        if (inserted.length >= limit) break
        inserted.push(shorten(replacementFor(matcher, replacement, match, text)))
    }
    return inserted
}

/**
 * The matches a replace takes: every match but those held here, or after `none` only those. Matches that are found
 * later therefore get the choice made for all.
 */
export class MatchChoice {
    private constructor(
        private readonly rest: boolean,
        private readonly others: ReadonlyMap<number, ReadonlySet<number>>,
        private readonly count: number,
    ) {}

    static readonly all = new MatchChoice(true, new Map(), 0)
    static readonly none = new MatchChoice(false, new Map(), 0)

    has(index: number, nth: number): boolean {
        return (this.others.get(index)?.has(nth) === true) !== this.rest
    }

    countIn({ index, count }: FoundMessage): number {
        const others = this.others.get(index)?.size ?? 0
        return this.rest ? count - others : others
    }

    countOf(total: number): number {
        return this.rest ? total - this.count : this.count
    }

    toggle(index: number, nth: number): MatchChoice {
        const others = new Set(this.others.get(index))
        if (!others.delete(nth)) others.add(nth)
        return this.set(index, others)
    }

    withMessage(found: FoundMessage, chosen: boolean): MatchChoice {
        return this.set(found.index, chosen === this.rest ? new Set() : everyMatch(found))
    }

    /**
     * The same choices on a newer search of the chat. A message is found again by its ID, or by its place without one.
     * One with choices of its own whose text changed is left out whole, since its matches may be others now.
     */
    carryOver(from: readonly FoundMessage[], to: readonly FoundMessage[]): MatchChoice {
        if (this.count === 0) return this
        const messages = new Map<number, ReadonlySet<number>>()
        let count = 0
        const own = from.filter(message => this.others.has(message.index))
        const byPlace = new Map(own.map(message => [message.index, message]))
        const byIdentity = new Map(own.map(message => [identity(message), message]))
        for (const message of to) {
            const inPlace = byPlace.get(message.index)
            const previous = inPlace && identity(inPlace) === identity(message) ? inPlace : byIdentity.get(identity(message))
            if (!previous) continue
            const others = previous.data === message.data ? this.others.get(previous.index)!
                : this.rest ? everyMatch(message) : new Set<number>()
            if (!others.size) continue
            messages.set(message.index, others)
            count += others.size
        }
        return new MatchChoice(this.rest, messages, count)
    }

    private set(index: number, others: ReadonlySet<number>): MatchChoice {
        const messages = new Map(this.others)
        if (others.size) messages.set(index, others)
        else messages.delete(index)
        return new MatchChoice(this.rest, messages, this.count - (this.others.get(index)?.size ?? 0) + others.size)
    }
}

const everyMatch = (found: FoundMessage): ReadonlySet<number> =>
    new Set(Array.from({ length: found.count }, (_, nth) => nth))

const identity = (message: MessageText) => message.chatId ?? `#${message.index}`
