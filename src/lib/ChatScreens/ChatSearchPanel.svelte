<script module lang="ts">
    import { ChatSearchTerms } from 'src/ts/chatSearch/chatSearch.svelte'

    // Kept while the app runs, so opening the search again continues from the last one.
    const terms = new ChatSearchTerms()
</script>

<script lang="ts">
    import CaseSensitiveIcon from '@lucide/svelte/icons/case-sensitive'
    import CheckIcon from '@lucide/svelte/icons/check'
    import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
    import ChevronUpIcon from '@lucide/svelte/icons/chevron-up'
    import ListIcon from '@lucide/svelte/icons/list'
    import RegexIcon from '@lucide/svelte/icons/regex'
    import SearchIcon from '@lucide/svelte/icons/search'
    import Undo2Icon from '@lucide/svelte/icons/undo-2'
    import XIcon from '@lucide/svelte/icons/x'
    import { onDestroy, tick, untrack } from 'svelte'
    import { language } from 'src/lang'
    import LoadingIndicator from 'src/lib/UI/GUI/LoadingIndicator.svelte'
    import { ChatSearch, type ChatSearchMode } from 'src/ts/chatSearch/chatSearch.svelte'
    import { chatSearchHost } from 'src/ts/chatSearch/chatSearchHost'
    import { chatSearchUi, chatSearchViewport } from 'src/ts/chatSearch/chatSearchUi.svelte'
    import { MatchMarks, spotOf, type ShownMatches } from 'src/ts/chatSearch/matchMarks'
    import type { MatchPosition } from 'src/ts/chatSearch/matches'
    import { DEFAULT_PANEL_WIDTH, fitPanelWidth, keepPanelWidth, LEAST_DOCKED_WIDTH, readPanelWidth } from 'src/ts/chatSearch/panelWidth'
    import { activeRerollConversations } from 'src/ts/durableReroll'
    import { isCompositionKey } from 'src/ts/hotkeyModifier'
    import { doingChat } from 'src/ts/process/generationState'
    import { DBState, selectedCharID } from 'src/ts/stores.svelte'
    import { backNavigationLayer } from 'src/ts/ui/modalNavigation'
    import { getUserName } from 'src/ts/util'
    import ChatSearchCheck from './ChatSearchCheck.svelte'
    import ChatSearchResults from './ChatSearchResults.svelte'

    interface Props {
        /** The element the chat is shown in. The panel stands beside it, or covers it where there is no room. */
        chat: HTMLElement
        docked?: boolean
    }

    let { chat, docked = $bindable(false) }: Props = $props()

    const search = new ChatSearch(chatSearchHost, terms)
    onDestroy(() => {
        search.dispose()
        docked = false
    })

    let panel: HTMLElement
    let queryInput: HTMLInputElement | undefined = $state()
    let screenWidth = $state(0)
    let width = $state(readPanelWidth())
    /** The panel that covers the chat makes room for it while the user goes through the matches. */
    let folded = $state(false)
    const showsBar = $derived(folded && !docked)
    const errorId = $props.id()
    const text = $derived(language.risuNest.promptSearch)
    const chatText = $derived(language.risuNest.chatSearch)
    const modes = $derived<[ChatSearchMode, string][]>([['search', language.search], ['replace', text.replace]])
    const generating = $derived.by(() => {
        void $doingChat
        void $activeRerollConversations
        void $selectedCharID
        return chatSearchHost.isGenerating()
    })
    const identity = $derived.by(() => {
        void $selectedCharID
        return chatSearchHost.chatIdentity()
    })
    const iconButton = 'flex shrink-0 items-center justify-center rounded-md text-textcolor2 hover:text-textcolor hover:bg-selected transition-colors'
    const input = 'border peer rounded-md shadow-xs text-textcolor bg-transparent focus:ring-2 focus:outline-hidden transition-colors duration-200 w-full py-1.5 text-sm'

    const number = (value: number) => value.toLocaleString()
    const shownMatches = (): ShownMatches => ({
        ranges: search.ranges,
        current: search.current,
        written: search.replaced,
        message: index => search.message(index),
    })

    $effect(() => {
        const screen = chat.parentElement!
        const measure = () => {
            screenWidth = screen.clientWidth
            docked = screenWidth >= LEAST_DOCKED_WIDTH
        }
        const observer = new ResizeObserver(measure)
        observer.observe(screen)
        measure()
        return () => observer.disconnect()
    })

    $effect(() => {
        void chatSearchUi.focus
        folded = false
        void tick().then(() => {
            queryInput?.focus({ preventScroll: true })
            queryInput?.select()
        })
    })

    $effect(() => {
        void identity
        untrack(() => search.chatSwitched())
    })

    $effect(() => {
        if (!generating) untrack(() => search.generationEnded())
    })

    let marks: MatchMarks | undefined = $state.raw()
    $effect(() => {
        const created = marks = new MatchMarks(chat)
        return () => created.dispose()
    })
    $effect(() => {
        void search.found
        marks?.show(shownMatches())
    })

    function goTo(position: MatchPosition) {
        folded = true
        const viewport = chatSearchViewport()
        const options = { highlight: true, spot: spotOf(shownMatches(), position) }
        void (position.index < 0 ? viewport?.jumpToTop(options) : viewport?.jumpTo(position.index, options))
    }

    function pick(position: MatchPosition) {
        search.select(position)
        goTo(position)
    }

    const step = (direction: 1 | -1) => search.step(direction, goTo)

    function close() {
        chatSearchUi.open = false
    }

    let drag: { x: number, width: number } | null = null

    function resize(next: number, keep = false) {
        width = fitPanelWidth(next, screenWidth)
        if (keep) keepPanelWidth(width)
    }

    function startDrag(event: PointerEvent & { currentTarget: HTMLElement }) {
        if (event.button !== 0) return
        drag = { x: event.clientX, width: panel.offsetWidth }
        event.currentTarget.setPointerCapture(event.pointerId)
        event.preventDefault()
    }

    function endDrag() {
        if (!drag) return
        if (width !== drag.width) keepPanelWidth(width)
        drag = null
    }
</script>

{#snippet steps(size: string)}
    <button type="button" class="{size} {iconButton}" aria-label={chatText.previous} title={chatText.previous} onclick={() => step(-1)}><ChevronUpIcon size={18} /></button>
    <button type="button" class="{size} {iconButton}" aria-label={chatText.next} title={chatText.next} onclick={() => step(1)}><ChevronDownIcon size={18} /></button>
{/snippet}

<div
    bind:this={panel}
    class="risunest-ui risu-chat-search bg-darkbg text-sm text-textcolor flex {docked
        ? 'risu-chat-search-docked relative h-full shrink-0 flex-col overflow-hidden border-l border-darkborderc'
        : showsBar
            ? 'absolute inset-x-0 top-0 z-20 h-12 items-center gap-0.5 border-b border-darkborderc px-1.5 shadow-lg'
            : 'absolute inset-0 z-20 flex-col'}"
    style:width={docked ? `${fitPanelWidth(width, screenWidth)}px` : undefined}
    role="search"
    aria-label={language.search}
    aria-busy={search.searching}
    use:backNavigationLayer={{ close, leaveEscape: event => event.target instanceof Node && event.target !== document.body && !panel.contains(event.target) }}
>
    {#if showsBar}
        <button type="button" class="flex h-10 min-w-0 flex-1 items-center gap-2 rounded-md px-2 text-left hover:bg-selected" aria-label={chatText.results} title={chatText.results} onclick={() => { folded = false }}>
            <ListIcon size={18} class="shrink-0 text-textcolor2" />
            <span class="min-w-0 truncate">{search.terms.query}</span>
            <span class="ml-auto shrink-0 text-subtext tabular-nums">{number(search.ordinal + 1)} / {number(search.total)}</span>
        </button>
        {@render steps('size-10')}
        <button type="button" class="size-10 {iconButton}" aria-label={language.close} title={language.close} onclick={close}><XIcon size={18} /></button>
    {:else}
        {#if docked}
            <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
            <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
            <div
                class="resize-handle absolute inset-y-0 left-0 z-20 w-2 cursor-col-resize touch-none focus:outline-hidden"
                role="separator"
                aria-orientation="vertical"
                aria-label={chatText.resize}
                aria-valuenow={fitPanelWidth(width, screenWidth)}
                tabindex="0"
                onpointerdown={startDrag}
                onpointermove={(event) => { if (drag) resize(drag.width + drag.x - event.clientX) }}
                onpointerup={endDrag}
                onpointercancel={endDrag}
                ondblclick={() => resize(DEFAULT_PANEL_WIDTH, true)}
                onkeydown={(event) => {
                    if (event.key !== 'ArrowLeft' && event.key !== 'ArrowRight') return
                    event.preventDefault()
                    resize(panel.offsetWidth + (event.key === 'ArrowLeft' ? 16 : -16), true)
                }}
            ></div>
        {/if}
        <header class="flex shrink-0 items-center gap-2 px-3 pt-3 pb-2">
            <span class="risu-seg inline-flex shrink-0 overflow-hidden rounded-md border border-darkborderc" role="group" aria-label={language.search}>
                {#each modes as [mode, label], index (mode)}
                    {@const on = search.terms.mode === mode}
                    <button type="button" class="px-3 py-1.5 text-sm transition-colors {index ? 'border-l border-darkborderc' : ''} {on ? 'bg-selected font-medium text-textcolor' : 'text-subtext hover:text-textcolor'}" aria-pressed={on} onclick={() => search.setMode(mode)}>{label}</button>
                {/each}
            </span>
            <button type="button" class="ml-auto size-8 {iconButton}" aria-label={language.close} title={language.close} onclick={close}><XIcon size={18} /></button>
        </header>
        <div class="flex shrink-0 flex-col gap-1.5 px-3 pb-2">
            <div class="relative">
                <SearchIcon size={16} class="absolute left-2.5 top-1/2 -translate-y-1/2 text-textcolor2 pointer-events-none" />
                <input
                    bind:this={queryInput}
                    class="{input} {search.matcher.kind === 'invalid' ? 'border-draculared focus:border-draculared focus:ring-draculared' : 'border-darkborderc focus:border-borderc focus:ring-borderc'} pl-8 pr-[4.25rem]"
                    value={search.terms.query}
                    placeholder={language.search}
                    aria-label={language.search}
                    aria-invalid={search.matcher.kind === 'invalid'}
                    aria-describedby={search.matcher.kind === 'invalid' ? errorId : undefined}
                    autocomplete="off"
                    enterkeyhint="search"
                    oninput={(event) => search.setQuery(event.currentTarget.value)}
                    onkeydown={(event) => {
                        if (event.key !== 'Enter' || isCompositionKey(event)) return
                        event.preventDefault()
                        step(event.shiftKey ? -1 : 1)
                    }}
                >
                <span class="absolute right-1 top-1/2 -translate-y-1/2 flex gap-0.5">
                    <button type="button" class="size-7 {iconButton}" class:bg-selected={search.terms.matchCase} class:text-textcolor={search.terms.matchCase} aria-pressed={search.terms.matchCase} aria-label={text.matchCase} title={text.matchCase} onclick={() => search.setOption('matchCase', !search.terms.matchCase)}><CaseSensitiveIcon size={16} /></button>
                    <button type="button" class="size-7 {iconButton}" class:bg-selected={search.terms.regex} class:text-textcolor={search.terms.regex} aria-pressed={search.terms.regex} aria-label={language.regex} title={language.regex} onclick={() => search.setOption('regex', !search.terms.regex)}><RegexIcon size={16} /></button>
                </span>
            </div>
            {#if search.matcher.kind === 'invalid'}
                <p class="text-xs text-draculared" id={errorId}>{text.invalidRegex}</p>
            {/if}
            {#if search.terms.mode === 'replace'}
                <input class="{input} border-darkborderc focus:border-borderc focus:ring-borderc px-2.5" value={search.terms.replacement} placeholder={text.replaceWith} aria-label={text.replaceWith} autocomplete="off" oninput={(event) => search.setReplacement(event.currentTarget.value)}>
            {/if}
        </div>
        {#if search.total}
            <div class="flex h-10 shrink-0 items-center gap-2 border-b border-darkborderc pl-3 pr-2">
                {#if search.choosing}
                    <ChatSearchCheck className="h-8 min-w-0" label={language.risuNest.catalog.selectAll} labelled inert={search.outdated} checked={search.chosen === search.total} mixed={search.chosen > 0 && search.chosen < search.total} onChange={() => search.toggleAll()} />
                {:else}
                    <span class="min-w-0 truncate text-subtext tabular-nums">{chatText.messageCount.replace('{0}', number(search.found.length))}</span>
                {/if}
                <span class="ml-auto flex shrink-0 items-center">
                    <span class="mr-1 text-subtext tabular-nums">{search.ordinal >= 0 ? `${number(search.ordinal + 1)} / ${number(search.total)}` : search.replaced ? '' : text.matchCount.replace('{0}', number(search.total))}</span>
                    {@render steps('size-8')}
                </span>
            </div>
            {#key search.round}
                <ChatSearchResults {search} userName={getUserName()} characterName={DBState.db.characters[$selectedCharID]?.name ?? ''} onPick={pick} />
            {/key}
        {:else if !search.replaced && !search.failed && search.matcher.kind === 'ready'}
            {#if search.searching}
                <div class="late flex justify-center px-3 py-6 text-subtext"><LoadingIndicator compact label={language.loading} /></div>
            {:else}
                <p class="px-3 py-6 text-center text-subtext">{text.noMatch}</p>
            {/if}
        {/if}
        {#if search.failed}
            <p class="mt-auto shrink-0 border-t border-darkborderc px-3 pt-3 text-draculared last:pb-3" role="alert">{search.failed === 'read' ? chatText.searchFailed : chatText.replaceFailed}</p>
        {/if}
        {#if search.replaced}
            <footer class="mt-auto flex min-h-10 shrink-0 items-center gap-2 border-t border-darkborderc p-3" role="status">
                <CheckIcon size={18} class="shrink-0 text-success-400" />
                <span class="min-w-0">{text.replaced.replace('{0}', number(search.total))}</span>
                <button type="button" class="risu-btn risu-btn-outlined ml-auto inline-flex min-h-9 shrink-0 items-center gap-1.5 rounded-md border border-darkborderc bg-transparent px-3 py-1.5 text-sm text-textcolor shadow-xs transition-colors hover:bg-selected disabled:cursor-not-allowed disabled:opacity-50" disabled={search.writing || generating} onclick={() => search.undo()}><Undo2Icon size={16} />{text.undo}</button>
            </footer>
        {:else if search.choosing && search.total}
            <footer class="shrink-0 border-t border-darkborderc p-3">
                <button type="button" class="risunest-cta flex min-h-10 w-full items-center justify-center rounded-lg bg-primary-600 px-3 font-medium text-white transition-colors hover:bg-primary-700 disabled:cursor-not-allowed disabled:opacity-50" disabled={!search.chosen || search.searching || search.writing || generating} onclick={() => search.replace()}>{chatText.replaceCount.replace('{0}', number(search.chosen))}</button>
            </footer>
        {/if}
    {/if}
</div>

<style>
    .resize-handle::after {
        content: "";
        position: absolute;
        inset-block: 0;
        left: 0;
        width: 3px;
        background-color: transparent;
        transition: background-color 0.15s;
    }

    .resize-handle:is(:hover, :active, :focus-visible)::after {
        background-color: var(--risu-theme-borderc);
    }

    /* A search that ends soon shows no sign of waiting. */
    .late {
        animation: late 0s 0.3s both;
    }

    @keyframes late {
        from {
            visibility: hidden;
        }
    }
</style>
