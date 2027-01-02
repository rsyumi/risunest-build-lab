<script lang="ts">
    import { flushSync, tick, untrack } from 'svelte'
    import { language } from 'src/lang'
    import type { ChatSearch } from 'src/ts/chatSearch/chatSearch.svelte'
    import {
        FIRST_LINES, FIRST_MESSAGE_INDEX, placeOfMatch, previewReplacements, snippet,
        type FoundMessage, type MatchPosition,
    } from 'src/ts/chatSearch/matches'
    import ChatSearchCheck from './ChatSearchCheck.svelte'

    interface Props {
        search: ChatSearch
        userName: string
        characterName: string
        onPick: (position: MatchPosition) => void
    }

    let { search, userName, characterName, onPick }: Props = $props()

    // Thousands of messages can have matches, so only those near the visible part are listed. `space` is the height of
    // the ones taken out above them, so that taking them out and putting them back does not move the list.
    const PAGE = 20
    const NEAR = 800
    const FAR = 1600

    let list: HTMLElement
    let span = $state.raw({ from: 0, to: PAGE, space: 0 })
    const shown = $derived(search.found.slice(span.from, span.to))
    const text = $derived(language.risuNest.promptSearch)
    const fold = 'py-1.5 text-xs text-textcolor2 hover:text-textcolor'

    const number = (value: number) => value.toLocaleString()
    const numberLabel = (message: FoundMessage) => message.index === FIRST_MESSAGE_INDEX ? language.firstMessage : `#${message.index}`

    // Nothing is painted in between, as a page put in above shows the wrong messages until the space made room for it.
    function arrange() {
        if (!list) return
        do flushSync()
        while (adjust())
    }

    /** Takes out or puts in one page of messages. Returns false when the right ones are listed. */
    function adjust(): boolean {
        const { from, to, space } = span
        const total = search.found.length
        const groups = list.querySelectorAll('[data-message]')
        if (!groups.length) {
            if (from) span = { from: Math.max(0, total - PAGE), to: total, space: 0 }
            return from > 0
        }
        const view = list.getBoundingClientRect()
        if (!view.height) return false
        const topOf = (group: Element) => group.getBoundingClientRect().top
        const first = groups[0]
        const top = topOf(first)
        if (from && top >= view.bottom) {
            // The scrollbar was dragged past everything that is listed.
            const place = Math.floor(from * list.scrollTop / space)
            span = { from: place, to: place + PAGE, space: place ? list.scrollTop : 0 }
        } else if (groups.length > PAGE && topOf(groups[PAGE]) < view.top - FAR) {
            span = { from: from + PAGE, to, space: space + topOf(groups[PAGE]) - top }
        } else if (groups.length > PAGE && topOf(groups[groups.length - PAGE]) > view.bottom + FAR) {
            span = { from, to: from + groups.length - PAGE, space }
        } else if (to < total && groups[groups.length - 1].getBoundingClientRect().bottom < view.bottom + NEAR) {
            span = { from, to: to + PAGE, space }
        } else if (from && top > view.top - NEAR) {
            const before = Math.max(0, from - PAGE)
            flushSync(() => { span = { from: before, to, space } })
            flushSync(() => { span = { from: before, to, space: before ? Math.max(0, space - topOf(first) + top) : 0 } })
            // Messages that were not listed before, or have another height now, take more or less than the space.
            const moved = topOf(first) - top
            if (Math.abs(moved) >= 1) list.scrollTop += moved
        } else return false
        return true
    }

    $effect(() => {
        void search.found
        untrack(() => void tick().then(arrange))
    })

    /** Brings the line of the current match into the list and into view. */
    async function reveal() {
        await tick()
        const place = placeOfMatch(search.found, search.ordinal)
        if (!list || place < 0) return
        if (place < span.from || place >= span.to) {
            const from = Math.max(0, place - PAGE / 2)
            flushSync(() => { span = { from, to: from + PAGE, space: 0 } })
        }
        const line = list.querySelector('[aria-current="true"]')
        if (!line) return
        const view = list.getBoundingClientRect()
        const { top, bottom } = line.getBoundingClientRect()
        // The name of the message stays at the top of the list and covers one line there.
        if (top < view.top + 40 || bottom > view.bottom - 8) list.scrollTop += top - view.top - view.height / 3
        arrange()
    }

    $effect(() => {
        if (search.current) untrack(() => void reveal())
    })

    function showLess(message: FoundMessage) {
        flushSync(() => search.showLess(message.index))
        const group = list.querySelector(`[data-message="${message.index}"]`)
        const offset = (group?.getBoundingClientRect().top ?? 0) - list.getBoundingClientRect().top
        if (offset < 0) list.scrollTop += offset
    }
</script>

<div class="min-h-0 flex-1 overflow-y-auto overscroll-contain [overflow-anchor:none]" bind:this={list} inert={search.outdated} onscroll={arrange}>
    <div style:height="{span.space}px"></div>
    {#each shown as message (message.index)}
        {@const choosing = search.choosing}
        {@const ranges = search.ranges.of(message)}
        {@const lines = search.ranges.lines(message, !choosing)}
        {@const limit = search.limitOf(message.index)}
        {@const chosen = choosing ? search.choice.countIn(message) : 0}
        {@const inserted = choosing && search.shownMatcher ? previewReplacements(message.data, search.shownMatcher, search.terms.replacement, limit) : []}
        {@const hidden = message.count - (lines[Math.min(limit, lines.length) - 1]?.to ?? 0)}
        <div class="border-b border-darkborderc/60 pb-1.5 last:border-b-0" data-message={message.index}>
            <div class="sticky top-0 z-10 flex min-h-8 items-center bg-darkbg pr-3 text-xs text-subtext {choosing ? '' : 'pl-3 pt-1'}">
                {#if choosing}
                    <ChatSearchCheck className="self-start py-2 pl-3 pr-1" label={text.replace} checked={chosen === message.count} mixed={chosen > 0 && chosen < message.count} onChange={() => search.toggleMessage(message)} />
                {/if}
                <span class="min-w-0 truncate font-medium text-textcolor" class:pl-1.5={choosing}>{message.role === 'user' ? userName : characterName}</span>
                <span class="ml-1.5 shrink-0 tabular-nums">{numberLabel(message)}</span>
                {#if message.count > 1}<span class="ml-auto shrink-0 pl-2 tabular-nums">{text.blockCount.replace('{0}', number(message.count))}</span>{/if}
            </div>
            {#each lines.slice(0, limit) as line (line.from)}
                {@const current = search.current?.index === message.index && search.current.nth >= line.from && search.current.nth < line.to}
                {@const off = choosing && !search.choice.has(message.index, line.from)}
                <div class="flex items-start border-l-2 {current ? 'border-primary-500 bg-selected/60' : 'border-transparent hover:bg-selected/40'}">
                    {#if choosing && message.count > 1}
                        <ChatSearchCheck className="self-start py-2 pl-2.5 pr-1" label={text.replace} checked={!off} onChange={() => search.toggleMatch(message.index, line.from)} />
                    {/if}
                    <button
                        type="button"
                        class="min-w-0 flex-1 py-1.5 pr-3 text-left leading-relaxed text-subtext {!choosing ? 'pl-2.5' : message.count > 1 ? 'pl-1.5' : 'pl-10'}"
                        class:opacity-60={off}
                        aria-current={current ? 'true' : undefined}
                        onclick={() => onPick({ index: message.index, nth: line.from })}
                    ><span class="line-clamp-2 wrap-anywhere">{#each snippet(message.data, ranges, line, !choosing) as part}{#if part.nth === undefined}{part.text}{:else if search.replaced}<ins class="inserted rounded-xs px-0.5">{part.text}</ins>{:else if !choosing}<mark class="rounded-xs px-0.5 {search.current?.index === message.index && search.current.nth === part.nth ? 'bg-primary-500 text-primary-foreground' : 'bg-primary-500/35 text-textcolor'}">{part.text}</mark>{:else if off}<span class="text-textcolor">{part.text}</span>{:else}<del class="deleted rounded-xs px-0.5">{part.text}</del>{#if inserted[part.nth]}<ins class="inserted ml-0.5 rounded-xs px-0.5">{inserted[part.nth]}</ins>{/if}{/if}{/each}</span></button>
                </div>
            {/each}
            {#if hidden > 0 || limit > FIRST_LINES}
                <div class="flex gap-4 {choosing ? 'pl-[2.625rem]' : 'pl-3'}">
                    {#if hidden > 0}<button type="button" class={fold} onclick={() => search.showMore(message.index)}>{text.showMore.replace('{0}', number(hidden))}</button>{/if}
                    {#if limit > FIRST_LINES}<button type="button" class={fold} onclick={() => showLess(message)}>{language.risuNest.catalog.collapse}</button>{/if}
                </div>
            {/if}
        </div>
    {/each}
</div>

<style>
    /* Mixed toward the text color, so both stay readable on light and dark schemes. */
    .deleted {
        color: color-mix(in srgb, var(--risu-theme-danger-400) 70%, var(--risu-theme-textcolor));
        background-color: color-mix(in srgb, var(--risu-theme-danger-400) 14%, transparent);
        text-decoration: line-through;
    }

    .inserted {
        color: color-mix(in srgb, var(--risu-theme-success-400) 62%, var(--risu-theme-textcolor));
        background-color: color-mix(in srgb, var(--risu-theme-success-400) 20%, transparent);
        text-decoration: none;
    }
</style>
