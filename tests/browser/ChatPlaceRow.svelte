<script lang="ts">
    import { flushSync, onMount, untrack } from 'svelte'

    let { message, idx, onDisplaySettled }: { message: string; idx: number; onDisplaySettled?: () => void } = $props()

    // A message names its height. One higher than 300 px is shown some time after its row is there, as one with a picture is.
    let shown = $state(untrack(() => Number(message) <= 300))
    const show = () => {
        flushSync(() => { shown = true })
        onDisplaySettled?.()
    }
    onMount(() => {
        const timer = setTimeout(show, shown ? 0 : 100)
        return () => clearTimeout(timer)
    })
</script>

{#if shown}<div data-message={idx} style:height="{message}px">{message}</div>{/if}
