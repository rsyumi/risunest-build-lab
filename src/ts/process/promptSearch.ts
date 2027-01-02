import type { PromptItem } from './prompt'
import {
    findRanges, nonEmptyMatches, replaceInText, replacementFor, type TextRange, type TextSearchMatcher,
} from '../textSearch'

export { buildMatcher, findRanges, matchLine, type TextRange } from '../textSearch'

export type PromptSearchField = 'name' | 'text' | 'innerFormat' | 'defaultText'

export interface PromptFieldMatch extends TextRange {
    field: PromptSearchField
}

/** One field a replace wrote: the text before and after, and where the written text sits in `after`. */
export interface PromptFieldChange {
    block: PromptItem
    field: PromptSearchField
    before: string
    after: string
    written: TextRange[]
}

export interface PromptFieldWrite {
    block: PromptItem
    field: PromptSearchField
    value: string
}

/** Fields a block of this type shows. A field left over from an earlier type is not one of them. */
function typeFields(type: PromptItem['type']): PromptSearchField[] {
    switch (type) {
        case 'plain':
        case 'jailbreak':
        case 'cot':
        case 'chatML':
            return ['name', 'text']
        case 'persona':
        case 'description':
        case 'memory':
            return ['name', 'innerFormat']
        case 'authornote':
            return ['name', 'innerFormat', 'defaultText']
        default:
            return ['name']
    }
}

/** The searched fields of a block that hold text, in the order the opened block shows them. */
export function searchFields(block: PromptItem): PromptSearchField[] {
    return typeFields(block.type).filter(field => typeof (block as unknown as Record<string, unknown>)[field] === 'string')
}

export function fieldText(block: PromptItem, field: PromptSearchField): string | undefined {
    if (!searchFields(block).includes(field)) return undefined
    return (block as unknown as Record<string, string>)[field]
}

export function blockMatches(block: PromptItem, pattern: RegExp): PromptFieldMatch[] {
    return searchFields(block).flatMap(field => findRanges(fieldText(block, field)!, pattern).map(range => ({ field, ...range })))
}

/** Every match in every searched field. Only fields whose text changes are returned. */
export function replaceAllInBlocks(blocks: readonly PromptItem[], matcher: TextSearchMatcher, replacement: string): PromptFieldChange[] {
    if (matcher.kind !== 'ready') return []
    const changes: PromptFieldChange[] = []
    for (const block of blocks) {
        for (const field of searchFields(block)) {
            const before = fieldText(block, field)!
            const { after, written } = replaceInText(before, matcher, replacement)
            if (after !== before) changes.push({ block, field, before, after, written })
        }
    }
    return changes
}

/**
 * The match at `range` alone, computed against the whole field so lookarounds and groups give
 * what replacing every match would give there. Null when that match is no longer in the field.
 */
export function replaceOneInBlock(
    block: PromptItem, field: PromptSearchField, range: TextRange, matcher: TextSearchMatcher, replacement: string,
): PromptFieldChange | null {
    if (matcher.kind !== 'ready') return null
    const before = fieldText(block, field)
    if (before === undefined) return null
    for (const match of nonEmptyMatches(before, matcher.pattern)) {
        if (match.index! > range.start) break
        if (match.index !== range.start || match.index + match[0].length !== range.end) continue
        const inserted = replacementFor(matcher, replacement, match, before)
        const after = before.slice(0, range.start) + inserted + before.slice(range.end)
        if (after === before) return null
        return { block, field, before, after, written: [{ start: range.start, end: range.start + inserted.length }] }
    }
    return null
}

/** What undoing a replace writes: each field still holding the replaced text, on a block still in the template. */
export function undoWrites(changes: readonly PromptFieldChange[], blocks: readonly PromptItem[]): PromptFieldWrite[] {
    const present = new Set(blocks)
    return changes
        .filter(change => present.has(change.block) && fieldText(change.block, change.field) === change.after)
        .map(change => ({ block: change.block, field: change.field, value: change.before }))
}
