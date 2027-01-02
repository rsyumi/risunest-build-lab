import { buildMatcher, replaceInText, type ReadyMatcher, type TextRange, type TextSearchMatcher } from '../textSearch'
import { yieldToMainThread } from '../ui/yieldToUi'
import type { ChatSearchHost } from './chatSearchHost'
import { ConversationTexts } from './conversationTexts'
import {
    appendFound, countMatches, FIRST_LINES, FIRST_MESSAGE_INDEX, MatchChoice, MatchRanges, matchAt, MORE_LINES, totalMatches,
    type FoundMessage, type MatchPosition,
} from './matches'
import type { MessageTextEdit } from './messageTextEdits'

export type ChatSearchMode = 'search' | 'replace'

interface SearchResult {
    readonly found: readonly FoundMessage[]
    readonly ranges: MatchRanges
    readonly matcher: ReadyMatcher | null
}

interface FinishedReplace {
    readonly found: readonly FoundMessage[]
    readonly ranges: MatchRanges
    readonly undo: readonly MessageTextEdit[]
    readonly choice: MatchChoice
}

const WORK_SLICE_MS = 12
const PUBLISH_MS = 100
const TYPING_DELAY_MS = 120
const REFRESH_DELAY_MS = 400

const nothing = (matcher: ReadyMatcher | null): SearchResult => ({ found: [], ranges: new MatchRanges(matcher), matcher })

/** What is searched for. It outlives the panel, so opening the search again continues from it. */
export class ChatSearchTerms {
    query = $state('')
    replacement = $state('')
    matchCase = $state(false)
    regex = $state(false)
    mode = $state<ChatSearchMode>('search')
}

/** The search of the open chat, from opening the panel to closing it. */
export class ChatSearch {
    readonly terms: ChatSearchTerms
    /** True until every message was searched for the current query. */
    searching = $state(false)
    writing = $state(false)
    /** The chat could not be read, or a replace or its undo could not be written. */
    failed = $state<'read' | 'write' | null>(null)
    /** Changes when the list starts over with other matches. */
    round = $state(0)
    current = $state.raw<MatchPosition | null>(null)
    choice = $state.raw(MatchChoice.all)
    private result = $state.raw<SearchResult>(nothing(null))
    private finished = $state.raw<FinishedReplace | null>(null)
    private expanded = $state.raw<ReadonlyMap<number, number>>(new Map())

    private identity: string | null = null
    private texts: ConversationTexts | null = null
    private generation = 0
    /** Changes with what is searched for, so a write can tell whether its result is still of use. */
    private subject = 0
    /** The list keeps what was found before until the first matches of a new search are there. */
    private list = $state<'former' | 'partial' | 'whole'>('former')
    /** A move that waits for matches still to be found. */
    private awaited: (() => void) | null = null
    private timer: ReturnType<typeof setTimeout> | null = null
    private disposed = false
    private readonly unsubscribe: () => void

    readonly matcher: TextSearchMatcher = $derived.by(() =>
        buildMatcher(this.terms.query, { matchCase: this.terms.matchCase, regex: this.terms.regex }))
    readonly replaced = $derived(this.finished !== null)
    /** Whether the list offers a choice of what to replace. */
    readonly choosing = $derived.by(() => this.terms.mode === 'replace' && this.finished === null)
    readonly found: readonly FoundMessage[] = $derived.by(() => {
        if (this.finished) return this.finished.found
        // The first message belongs to the character card, so a replace leaves it out.
        return this.terms.mode === 'replace' && this.result.found.at(-1)?.index === FIRST_MESSAGE_INDEX
            ? this.result.found.slice(0, -1)
            : this.result.found
    })
    readonly total = $derived(totalMatches(this.found))
    readonly chosen = $derived(this.choice.countOf(this.total))
    /** The list is that of a former search, so nothing in it can be chosen or gone to. */
    readonly outdated = $derived(this.list === 'former')
    private readonly byIndex = $derived(new Map(this.found.map(message => [message.index, message])))
    /** The place of the current match in the list, counted from 0. */
    readonly ordinal = $derived.by(() => {
        const message = this.current && this.byIndex.get(this.current.index)
        return message ? message.before + this.current!.nth : -1
    })

    constructor(private readonly host: ChatSearchHost, terms = new ChatSearchTerms()) {
        this.terms = terms
        this.unsubscribe = host.subscribe(() => this.chatChanged())
        this.identity = host.chatIdentity()
        this.start()
    }

    get ranges(): MatchRanges {
        return (this.finished ?? this.result).ranges
    }

    /** The pattern the shown matches were found with. */
    get shownMatcher(): ReadyMatcher | null {
        return this.result.matcher
    }

    message(index: number): FoundMessage | undefined {
        return this.byIndex.get(index)
    }

    dispose(): void {
        this.disposed = true
        this.generation++
        this.awaited = null
        if (this.timer) clearTimeout(this.timer)
        this.unsubscribe()
    }

    setQuery(query: string): void {
        if (query === this.terms.query) return
        this.terms.query = query
        this.restart(TYPING_DELAY_MS)
    }

    setOption(option: 'matchCase' | 'regex', on: boolean): void {
        if (this.terms[option] === on) return
        this.terms[option] = on
        this.restart()
    }

    setReplacement(replacement: string): void {
        this.terms.replacement = replacement
        this.leaveReplaced()
    }

    setMode(mode: ChatSearchMode): void {
        if (this.terms.mode === mode) return
        this.leaveReplaced()
        this.terms.mode = mode
        // The list has other lines now, so the current one may need to be opened.
        if (this.current && this.ordinal >= 0) this.select(this.current)
        else this.current = null
    }

    /** The user opened another chat, or none. */
    chatSwitched(): void {
        const identity = this.host.chatIdentity()
        if (identity === this.identity) return
        this.identity = identity
        this.texts = null
        // Nothing of the former chat is found in this one.
        this.result = nothing(null)
        this.restart()
    }

    /** A reply ended, so the changes it made can be searched. */
    generationEnded(): void {
        this.chatChanged()
    }

    limitOf(index: number): number {
        return this.expanded.get(index) ?? FIRST_LINES
    }

    showMore(index: number): void {
        this.expanded = new Map(this.expanded).set(index, this.limitOf(index) + MORE_LINES)
    }

    showLess(index: number): void {
        const expanded = new Map(this.expanded)
        expanded.delete(index)
        this.expanded = expanded
    }

    select(position: MatchPosition): void {
        const message = this.byIndex.get(position.index)
        if (!message || this.outdated) return
        this.awaited = null
        this.current = position
        const line = this.ranges.lines(message, !this.choosing).findIndex(({ from, to }) => position.nth >= from && position.nth < to)
        if (line < this.limitOf(position.index)) return
        const steps = Math.ceil((line + 1 - FIRST_LINES) / MORE_LINES)
        this.expanded = new Map(this.expanded).set(position.index, FIRST_LINES + steps * MORE_LINES)
    }

    /**
     * Moves along the list, and around its ends, and tells `arrived` the match. Where the match is still to be found,
     * it moves once it is.
     */
    step(direction: 1 | -1, arrived: (position: MatchPosition) => void = () => {}): void {
        const next = this.ordinal >= 0 ? this.ordinal + direction : direction > 0 ? 0 : -1
        if (this.outdated || (this.list === 'partial' && (next < 0 || next >= this.total))) {
            this.awaited = () => this.step(direction, arrived)
            // Whoever goes to a match is done typing.
            if (this.outdated && this.timer) this.start()
            return
        }
        this.awaited = null
        const position = matchAt(this.found, this.total && (next + this.total) % this.total)
        if (!position) return
        this.select(position)
        arrived(position)
    }

    toggleMatch(index: number, nth: number): void {
        if (!this.outdated) this.choice = this.choice.toggle(index, nth)
    }

    toggleMessage(message: FoundMessage): void {
        if (!this.outdated) this.choice = this.choice.withMessage(message, this.choice.countIn(message) < message.count)
    }

    toggleAll(): void {
        if (!this.outdated) this.choice = this.chosen < this.total ? MatchChoice.all : MatchChoice.none
    }

    async replace(): Promise<void> {
        const { matcher } = this.result
        if (!matcher || !this.choosing || this.searching || this.writing || this.chosen <= 0 || this.host.isGenerating()) return
        const { found, choice } = this
        const edits: MessageTextEdit[] = []
        const sources: { message: FoundMessage, places: TextRange[] }[] = []
        for (const message of found) {
            const chosen = choice.countIn(message)
            if (!chosen) continue
            const left = chosen < message.count ? new Set(this.result.ranges.of(message).filter((_, nth) => !choice.has(message.index, nth)).map(({ start }) => start)) : null
            const { after, written } = replaceInText(message.data, matcher, this.terms.replacement, left ? start => !left.has(start) : undefined)
            if (after === message.data) continue
            edits.push({ index: message.index, chatId: message.chatId, before: message.data, after })
            sources.push({ message, places: written })
        }
        const made = edits.length ? await this.write(edits) : []
        if (!made) return
        const replaced: FoundMessage[] = []
        const undo: MessageTextEdit[] = []
        edits.forEach(({ chatId, before, after }, position) => {
            const index = made[position]
            if (index === null) return
            const { message, places } = sources[position]
            appendFound(replaced, { ...message, index, data: after }, places.length, places)
            undo.push({ index, chatId, before: after, after: before })
        })
        this.finished = { found: replaced, ranges: new MatchRanges(null), undo, choice }
        this.round++
        this.current = null
        this.expanded = new Map()
        this.choice = MatchChoice.all
    }

    async undo(): Promise<void> {
        const { finished } = this
        if (!finished || this.writing || this.host.isGenerating()) return
        if (finished.undo.length && !await this.write(finished.undo)) return
        this.finished = null
        this.round++
        this.current = null
        this.choice = finished.choice
        this.refresh()
    }

    /** Returns where each edit was written. Null when nothing was, or when something else is searched for by now. */
    private async write(edits: readonly MessageTextEdit[]): Promise<readonly (number | null)[] | null> {
        const { identity, subject } = this
        this.writing = true
        this.failed = null
        this.generation++
        let made: readonly (number | null)[] = []
        try {
            made = await this.host.write(edits)
        } catch (error) {
            console.error('Chat search could not write the chat', error)
        } finally {
            this.writing = false
        }
        if (identity !== this.identity) {
            // The other chat may have opened during the write, when changes are not followed.
            this.chatChanged()
            return null
        }
        if (this.disposed) return null
        // What was read before the write is out of date, whether or not the chat tells of it.
        this.texts = null
        const written = made.some(index => index !== null)
        if (written && subject === this.subject) return made
        this.refresh()
        if (!written) this.failed = 'write'
        return null
    }

    private leaveReplaced(): void {
        if (this.finished || this.writing) this.restart()
    }

    private chatChanged(): void {
        if (this.disposed || this.writing || this.finished || this.host.isGenerating()) return
        if (this.host.chatIdentity() !== this.identity) return
        if (this.texts && this.host.openReader()?.version === this.texts.version) return
        // Without texts the chat was still opening, so nothing was searched yet.
        this.schedule(() => this.refresh(), this.texts ? REFRESH_DELAY_MS : 0)
    }

    private schedule(work: () => void, delay: number): void {
        if (this.timer) clearTimeout(this.timer)
        this.timer = setTimeout(() => {
            this.timer = null
            work()
        }, delay)
    }

    /** Searches for something else, so nothing of the former search stays chosen. */
    private restart(delay = 0): void {
        this.generation++
        this.subject++
        this.list = 'former'
        this.awaited = null
        this.finished = null
        this.current = null
        this.choice = MatchChoice.all
        this.expanded = new Map()
        if (delay && this.matcher.kind === 'ready') {
            this.searching = true
            this.schedule(() => this.start(), delay)
        } else this.start()
    }

    private show(result: SearchResult, whole: boolean): void {
        const { outdated } = this
        this.result = result
        this.list = whole ? 'whole' : 'partial'
        if (outdated) this.round++
        this.awaited?.()
    }

    private start(): void {
        if (this.timer) clearTimeout(this.timer)
        this.timer = null
        void this.search(false)
    }

    /** Searches for the same in the chat as it is now, and keeps the choices. */
    private refresh(): void {
        if (this.finished) return
        if (this.timer) clearTimeout(this.timer)
        this.timer = null
        void this.search(true)
    }

    private openTexts(): ConversationTexts | null {
        const reader = this.host.openReader()
        if (!reader) return null
        if (this.texts?.version !== reader.version) this.texts = new ConversationTexts(reader)
        return this.texts
    }

    private async search(keep: boolean): Promise<void> {
        const generation = ++this.generation
        const isCurrent = () => generation === this.generation && !this.disposed
        const { matcher } = this
        this.failed = null
        if (matcher.kind !== 'ready') {
            this.show(nothing(null), true)
            this.searching = false
            return
        }
        this.searching = true
        const texts = this.openTexts()
        if (!texts) {
            // A chat that is still opening is searched once it can be read.
            this.searching = this.identity !== null
            this.show(nothing(matcher), !this.searching)
            return
        }
        const ranges = new MatchRanges(matcher)
        const found: FoundMessage[] = []
        try {
            let sliceEnd = performance.now() + WORK_SLICE_MS
            let publishAt = performance.now() + PUBLISH_MS
            const publish = () => {
                if (keep || performance.now() < publishAt) return
                this.show({ found: found.slice(), ranges, matcher }, false)
                publishAt = performance.now() + PUBLISH_MS
            }
            for (let position = 0; ; position++) {
                while (position >= texts.messages.length && !texts.complete) {
                    publish()
                    await texts.more()
                    if (!isCurrent()) return
                    sliceEnd = performance.now() + WORK_SLICE_MS
                }
                const message = texts.messages[position]
                if (!message) break
                const count = countMatches(message.data, matcher.pattern)
                if (count) appendFound(found, message, count)
                if (performance.now() < sliceEnd) continue
                publish()
                await yieldToMainThread()
                if (!isCurrent()) return
                sliceEnd = performance.now() + WORK_SLICE_MS
            }
        } catch (error) {
            if (!isCurrent()) return
            // The chat changed under the read. Its change starts the next search.
            this.texts = null
            if (error instanceof DOMException && error.name === 'AbortError') {
                this.schedule(() => this.refresh(), REFRESH_DELAY_MS)
                return
            }
            console.error('Chat search could not read the chat', error)
            this.show(nothing(matcher), true)
            this.failed = 'read'
            this.searching = false
            return
        }
        if (keep) this.carryOver(this.result.found, found)
        this.show({ found, ranges, matcher }, true)
        this.searching = false
    }

    private carryOver(from: readonly FoundMessage[], to: readonly FoundMessage[]): void {
        this.choice = this.choice.carryOver(from, to)
        const { current } = this
        if (!current) return
        const former = from.find(message => message.index === current.index)
        const now = former && (to.find(message => message.index === former.index && message.chatId === former.chatId) ??
            (former.chatId ? to.find(message => message.chatId === former.chatId) : undefined))
        this.current = now && current.nth < now.count ? { index: now.index, nth: current.nth } : null
    }
}
