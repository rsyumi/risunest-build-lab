export interface TextSearchOptions {
    matchCase: boolean
    regex: boolean
}

export type TextSearchMatcher =
    | { kind: 'empty' }
    | { kind: 'invalid' }
    | { kind: 'ready', pattern: RegExp, literal: boolean }

export type ReadyMatcher = Extract<TextSearchMatcher, { kind: 'ready' }>

export interface TextRange {
    start: number
    end: number
}

const escapeRegExp = (text: string) => text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')

export function buildMatcher(query: string, options: TextSearchOptions): TextSearchMatcher {
    if (!query) return { kind: 'empty' }
    if (!options.regex) {
        // An escaped pattern keeps positions in the stored text, which a lower-cased copy may not.
        return { kind: 'ready', pattern: new RegExp(escapeRegExp(query), options.matchCase ? 'g' : 'gi'), literal: true }
    }
    try {
        return { kind: 'ready', pattern: new RegExp(query, options.matchCase ? 'gm' : 'gmi'), literal: false }
    } catch {
        return { kind: 'invalid' }
    }
}

export function* nonEmptyMatches(text: string, pattern: RegExp) {
    for (const match of text.matchAll(pattern)) {
        if (match[0].length > 0) yield match
    }
}

export function findRanges(text: string, pattern: RegExp): TextRange[] {
    return [...nonEmptyMatches(text, pattern)].map(match => ({ start: match.index!, end: match.index! + match[0].length }))
}

/** The replacement text for one match, with the `$` patterns of `String.prototype.replace`. */
function expand(template: string, match: RegExpMatchArray, text: string): string {
    const matched = match[0]
    const position = match.index!
    const captures = match.length - 1
    let result = ''
    let index = 0
    while (index < template.length) {
        const dollar = template.indexOf('$', index)
        if (dollar === -1 || dollar === template.length - 1) {
            result += template.slice(index)
            break
        }
        result += template.slice(index, dollar)
        const next = template[dollar + 1]
        if (next === '$') {
            result += '$'
            index = dollar + 2
        } else if (next === '&') {
            result += matched
            index = dollar + 2
        } else if (next === '`') {
            result += text.slice(0, position)
            index = dollar + 2
        } else if (next === "'") {
            result += text.slice(Math.min(position + matched.length, text.length))
            index = dollar + 2
        } else if (next >= '0' && next <= '9') {
            const second = template[dollar + 2]
            let digits = second !== undefined && second >= '0' && second <= '9' ? 2 : 1
            let group = Number(template.slice(dollar + 1, dollar + 1 + digits))
            if (group > captures && digits === 2) {
                digits = 1
                group = Number(next)
            }
            result += group >= 1 && group <= captures ? match[group] ?? '' : template.slice(dollar, dollar + 1 + digits)
            index = dollar + 1 + digits
        } else if (next === '<') {
            const close = template.indexOf('>', dollar + 2)
            if (close === -1 || match.groups === undefined) {
                result += '$<'
                index = dollar + 2
            } else {
                result += match.groups[template.slice(dollar + 2, close)] ?? ''
                index = close + 1
            }
        } else {
            result += '$'
            index = dollar + 1
        }
    }
    return result
}

export const replacementFor = (matcher: ReadyMatcher, replacement: string, match: RegExpMatchArray, text: string) =>
    matcher.literal ? replacement : expand(replacement, match, text)

/** Replaces each match `included` accepts, given its start. The others stay as they are. */
export function replaceInText(
    text: string, matcher: ReadyMatcher, replacement: string, included: (start: number) => boolean = () => true,
) {
    let after = ''
    let last = 0
    const written: TextRange[] = []
    for (const match of nonEmptyMatches(text, matcher.pattern)) {
        if (!included(match.index!)) continue
        after += text.slice(last, match.index)
        const inserted = replacementFor(matcher, replacement, match, text)
        // A match replaced by the same text is left as it was, so it is not one that was written.
        if (inserted !== match[0]) written.push({ start: after.length, end: after.length + inserted.length })
        after += inserted
        last = match.index! + match[0].length
    }
    return { after: after + text.slice(last), written }
}

const CONTEXT_BEFORE = 24
const CONTEXT_AFTER = 200

/**
 * The line that holds the start of `range`, split around the part of the range on that line.
 * `cut` is set when the text before the match starts later than the line does.
 */
export function matchLine(text: string, range: TextRange): { before: string, hit: string, after: string, cut: boolean } {
    const lineStart = range.start === 0 ? 0 : text.lastIndexOf('\n', range.start - 1) + 1
    let lineEnd = text.indexOf('\n', range.start)
    if (lineEnd === -1) lineEnd = text.length
    if (lineEnd > range.start && text[lineEnd - 1] === '\r') lineEnd--
    const hitEnd = Math.min(range.end, lineEnd)
    let before = text.slice(lineStart, range.start)
    const cut = before.length > CONTEXT_BEFORE
    if (cut) {
        let start = before.length - CONTEXT_BEFORE
        const code = before.charCodeAt(start)
        if (code >= 0xdc00 && code <= 0xdfff) start++
        before = before.slice(start)
    }
    const hitOnLine = text.slice(range.start, hitEnd)
    const hit = hitOnLine.slice(0, CONTEXT_AFTER)
    const after = hit.length < hitOnLine.length ? '' : text.slice(hitEnd, Math.min(lineEnd, hitEnd + CONTEXT_AFTER))
    return { before, hit, after, cut }
}
