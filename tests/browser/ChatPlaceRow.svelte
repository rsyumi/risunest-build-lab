<script lang="ts">
    import { flushSync, onMount, untrack } from 'svelte'
    import { ReloadChatPointer } from 'src/ts/stores.svelte'

    let { message, idx, onDisplaySettled }: { message: string; idx: number; onDisplaySettled?: () => void } = $props()
    const review = window as unknown as { reviewHeights?: Record<number, string>, reviewReload?: (indexes: number[]) => void, reviewRefreshed?: number[] }
    review.reviewReload = (indexes) => ReloadChatPointer.update((pointers) => {
        for (const index of indexes) pointers[index] = (pointers[index] ?? 0) + 1
        return pointers
    })
    let override = $state<string>()

    // A message names its height. One higher than 300 px is shown some time after its row is there, as one with a picture is.
    // `300+400` is shown at once and grows by 400 px later.
    const [first, later = 0] = $derived((override ?? message).split('+').map(Number))
    let shown = $state(untrack(() => first <= 300))
    let grown = $state(false)
    const show = () => {
        flushSync(() => { shown = true })
        onDisplaySettled?.()
    }
    onMount(() => {
        const timers = [setTimeout(show, shown ? 0 : 100), setTimeout(() => { grown = true }, 200)]
        return () => timers.forEach(clearTimeout)
    })
    /** As the row of the product: the new text comes some time after the request and replaces the old one in place. */
    export function refreshMessageDisplay(state: { onDisplaySettled?: () => void }) {
        ;(review.reviewRefreshed ??= []).push(idx)
        setTimeout(() => {
            const next = review.reviewHeights?.[idx]
            flushSync(() => { if (next !== override) { override = next; grown = false } })
            state.onDisplaySettled?.()
            setTimeout(() => { grown = true }, 150)
        }, 25)
    }
</script>

{#if shown}<div data-message={idx} data-growing={later && !grown ? '' : undefined} style:height="{first + (grown ? later : 0)}px">{message}</div>{/if}
