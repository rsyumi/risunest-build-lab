import type { ChatViewportJumpOptions } from '../chatViewport'
import type { FoundMessage, MatchPosition, MatchRanges } from './matches'
import { domRange, locateRendered, readRenderedText } from './renderedMatches'

const MARK = 'risu-chat-search'
const CURRENT_MARK = 'risu-chat-search-current'
const WRITTEN_MARK = 'risu-chat-search-written'
const MOST_MARKS = 2000
const REPAINT_MS = 120

export interface ShownMatches {
    readonly ranges: MatchRanges
    readonly current: MatchPosition | null
    /** The matches are what a replace wrote. */
    readonly written: boolean
    message(index: number): FoundMessage | undefined
}

export const canMark = () => typeof CSS !== 'undefined' && 'highlights' in CSS && typeof Highlight === 'function'

const messageRows = (root: ParentNode) => root.querySelectorAll<HTMLElement>('.chat-message-container .risu-chat[data-chat-index]')

function rangesIn(row: HTMLElement, shown: ShownMatches, only?: number): (Range | null)[] {
    const message = shown.message(Number(row.dataset.chatIndex))
    const body = row.querySelector('.chattext')
    if (!message || !body) return []
    const places = shown.ranges.of(message)
    const rendered = readRenderedText(body)
    const wanted = only === undefined ? places.slice(0, MOST_MARKS) : places.slice(only, only + 1)
    return locateRendered(message.data, wanted, rendered.text).map(place => place && domRange(rendered, place))
}

/** Where the chat shows a match, for a jump to its message. */
export function spotOf(shown: ShownMatches, { index, nth }: MatchPosition): ChatViewportJumpOptions['spot'] {
    return container => {
        const row = container.querySelector<HTMLElement>(`.risu-chat[data-chat-index="${index}"]`)
        const rect = row && rangesIn(row, shown, nth)[0]?.getClientRects()[0]
        return rect ? { rect, marked: canMark() } : null
    }
}

/** Marks the matches in the messages on screen, without changing the messages. */
export class MatchMarks {
    private readonly observer: MutationObserver
    private timer: ReturnType<typeof setTimeout> | null = null
    private shown: ShownMatches | null = null

    constructor(private readonly root: HTMLElement) {
        this.observer = new MutationObserver(() => {
            // Messages come and go with every scroll, and a reply changes with every chunk.
            this.timer ??= setTimeout(() => this.paint(), REPAINT_MS)
        })
        if (canMark()) this.observer.observe(root, { childList: true, subtree: true, characterData: true })
    }

    show(shown: ShownMatches): void {
        this.shown = shown
        this.paint()
    }

    dispose(): void {
        this.observer.disconnect()
        if (this.timer) clearTimeout(this.timer)
        if (canMark()) for (const name of [MARK, CURRENT_MARK, WRITTEN_MARK]) CSS.highlights.delete(name)
    }

    private paint(): void {
        if (this.timer) clearTimeout(this.timer)
        this.timer = null
        const { shown } = this
        if (!shown || !canMark()) return
        const others = new Highlight()
        const current = new Highlight()
        current.priority = 1
        for (const row of messageRows(this.root)) {
            const currentNth = shown.current?.index === Number(row.dataset.chatIndex) ? shown.current.nth : -1
            rangesIn(row, shown).forEach((range, nth) => { if (range && nth !== currentNth) others.add(range) })
            const range = currentNth >= 0 && rangesIn(row, shown, currentNth)[0]
            if (range) current.add(range)
        }
        CSS.highlights.set(shown.written ? WRITTEN_MARK : MARK, others)
        CSS.highlights.delete(shown.written ? MARK : WRITTEN_MARK)
        CSS.highlights.set(CURRENT_MARK, current)
    }
}
