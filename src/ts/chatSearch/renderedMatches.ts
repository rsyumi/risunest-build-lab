import type { TextRange } from '../textSearch'

const CONTEXT = 16
const ENOUGH_CONTEXT = 4
const LOOK_AHEAD = 64

/** Where a text node starts in the text of its message. */
interface RenderedNode {
    readonly node: Text
    readonly start: number
}

export interface RenderedText {
    readonly text: string
    readonly nodes: readonly RenderedNode[]
}

export function readRenderedText(root: Element): RenderedText {
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, node =>
        /^(?:STYLE|SCRIPT|TEXTAREA)$/i.test(node.parentElement?.tagName ?? '') ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT)
    const nodes: RenderedNode[] = []
    let text = ''
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
        nodes.push({ node: node as Text, start: text.length })
        text += (node as Text).data
    }
    return { text, nodes }
}

export function domRange({ nodes }: RenderedText, { start, end }: TextRange): Range | null {
    // The start belongs to the node it is in, the end to the node it closes.
    const first = nodes.findLastIndex(entry => entry.start <= start)
    const last = nodes.findLastIndex(entry => entry.start < end)
    if (first < 0 || last < first) return null
    const range = document.createRange()
    range.setStart(nodes[first].node, start - nodes[first].start)
    range.setEnd(nodes[last].node, end - nodes[last].start)
    return range
}

function occurrences(text: string, part: string): number[] {
    const found: number[] = []
    for (let at = text.indexOf(part); at >= 0; at = text.indexOf(part, at + 1)) found.push(at)
    return found
}

/** The letters and digits next to a place, nearest first. Markdown and markup around them differ between the two texts. */
function lettersBeside(text: string, at: number, step: 1 | -1): string {
    let letters = ''
    for (let index = step > 0 ? at : at - 1; letters.length < CONTEXT && index >= 0 && index < text.length; index += step) {
        if (/[\p{L}\p{N}]/u.test(text[index])) letters += text[index]
    }
    return letters
}

function sharedStart(left: string, right: string): number {
    let length = 0
    while (length < left.length && left[length] === right[length]) length++
    return length
}

/**
 * Finds the places of a message's text in the text the chat shows for it. The display drops markdown, and scripts can
 * add, change or repeat words, so a place is null unless it can be told apart.
 */
export function locateRendered(text: string, places: readonly TextRange[], rendered: string): (TextRange | null)[] {
    const byWord = new Map<string, Map<number, number> | null>()
    const mapping = (word: string): Map<number, number> | null => {
        let map = byWord.get(word)
        if (map !== undefined) return map
        const shown = occurrences(rendered, word)
        const stored = shown.length ? occurrences(text, word) : []
        map = shown.length ? matchOccurrences(text, stored, rendered, shown, word.length) : null
        byWord.set(word, map)
        return map
    }
    return places.map(({ start, end }) => {
        const at = end > start ? mapping(text.slice(start, end))?.get(start) : undefined
        return at === undefined ? null : { start: at, end: at + end - start }
    })
}

function matchOccurrences(text: string, stored: number[], rendered: string, shown: number[], length: number): Map<number, number> {
    const contextsIn = (source: string, places: number[]) =>
        places.map(at => [lettersBeside(source, at, -1), lettersBeside(source, at + length, 1)] as const)
    const contexts = contextsIn(text, stored)
    const shownContexts = contextsIn(rendered, shown)
    /** How much of the text around both places is the same. 0 when it is too little to tell. */
    const likeness = (order: number, candidate: number) => {
        const [before, after] = contexts[order]
        const score = sharedStart(before, shownContexts[candidate][0]) + sharedStart(after, shownContexts[candidate][1])
        return score >= Math.min(ENOUGH_CONTEXT, before.length + after.length) ? score + 1 : 0
    }
    const sameOrder = stored.length === shown.length
    const inOrder = () => new Map(stored.map((at, order) => [at, shown[order]]))
    if (sameOrder && stored.filter((_, order) => likeness(order, order)).length * 2 >= stored.length) return inOrder()

    const map = new Map<number, number>()
    let next = 0
    let moved = false
    stored.forEach((at, order) => {
        let best = -1
        let bestLikeness = 0
        for (let candidate = next; candidate < Math.min(shown.length, next + LOOK_AHEAD); candidate++) {
            const found = likeness(order, candidate)
            if (found <= bestLikeness) continue
            best = candidate
            bestLikeness = found
        }
        if (best < 0) return
        moved ||= best !== order
        map.set(at, shown[best])
        next = best + 1
    })
    return sameOrder && !moved ? inOrder() : map
}
