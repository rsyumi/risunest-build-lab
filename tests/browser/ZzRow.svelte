<script lang="ts">
    import { flushSync, onMount, settled as domSettled, tick, untrack } from 'svelte'
    import TextAreaResizable from '../../src/lib/UI/GUI/TextAreaResizable.svelte'
    import { extra, htmls } from './zzState.svelte'
    let draft = $state('one\ntwo\nthree\nfour\nfive\nsix')
    // id|height|kind|ms. slow: shown after ms. late: 60 px at first, its height after ms, as a picture.
    let { message, idx, onDisplaySettled, liveReplyMessage }: any = $props()
    let refreshed: string | null = $state(null)
    const text: string = $derived(liveReplyMessage ? message : refreshed ?? message)
    const parts = $derived(text.split('|'))
    let done = $state(untrack(() => !['slow', 'late'].includes(message.split('|')[2])))
    const height = $derived(extra.get(parts[0]) ?? (parts[2] === 'late' && !done ? Math.min(60, Number(parts[1])) : Number(parts[1])))
    onMount(() => {
        if (untrack(() => liveReplyMessage)) return
        const kind = untrack(() => parts[2]), ms = untrack(() => Number(parts[3]))
        if (kind === 'html' || kind === 'edit') { void domSettled().then(domSettled).then(() => onDisplaySettled?.()); return }
        const first = setTimeout(() => {
            if (kind === 'slow') flushSync(() => { done = true })
            onDisplaySettled?.()
        }, kind === 'slow' ? ms : 0)
        const later = kind === 'late' ? setTimeout(() => { done = true }, ms) : undefined
        return () => { clearTimeout(first); clearTimeout(later) }
    })
    $effect(() => {
        if (!liveReplyMessage) return
        void message
        const settled = onDisplaySettled
        void tick().then(() => settled?.())
    })
    export function updateStreamingDisplay(state: any) { if (state.isStreaming) refreshed = state.rawStreamingText }
    export function refreshMessageDisplay(state: any) {
        const [, , kind, ms] = state.message.split('|')
        const show = () => { flushSync(() => { refreshed = state.message; done = true }); state.onDisplaySettled?.() }
        if (kind === 'slow') setTimeout(show, Number(ms))
        else if (kind === 'html') { flushSync(() => { refreshed = state.message }); void domSettled().then(() => state.onDisplaySettled?.()) }
        else show()
    }
</script>

{#if parts[2] === 'html'}<div data-zz-id={parts[0]} data-zz-index={idx} style="font: 16px/24px sans-serif">{@html htmls.get(parts[3])}<div data-zz-extra style:height="{extra.get(parts[0]) ?? 0}px"></div></div>{:else if parts[2] === 'edit'}<div data-zz-id={parts[0]} data-zz-index={idx}><TextAreaResizable bind:value={draft} /></div>{:else if parts[2] === 'flow'}<div data-zz-id={parts[0]} data-zz-index={idx} style="aspect-ratio: {800 / Number(parts[1])}">{parts[0]}</div>{:else if parts[2] === 'paras'}<div data-zz-id={parts[0]} data-zz-index={idx} style="font: 16px/24px sans-serif"><div style:height="{extra.get(parts[0]) ?? 0}px"></div>{#each { length: Math.max(1, Math.round(Number(parts[1]) / 120)) } as _, i}<p data-zz-para={i} style="margin: 0 0 24px">{i + ' paragraph text '.repeat(24)}</p>{/each}</div>{:else if parts[2] === 'text'}<div data-zz-id={parts[0]} data-zz-index={idx} style="font: 16px/24px sans-serif">{'message text '.repeat(Math.round(Number(parts[1]) / 3))}<div style:height="{extra.get(parts[0]) ?? 0}px"></div></div>{:else if done || parts[2] !== 'slow'}<div data-zz-id={parts[0]} data-zz-index={idx} data-zz-live={liveReplyMessage ? '' : undefined} style:height="{height}px">{parts[0]}</div>{/if}
