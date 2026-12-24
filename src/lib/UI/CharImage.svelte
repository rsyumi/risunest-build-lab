<script lang="ts">
    import type { Snippet } from 'svelte'
    import { getCharImage } from 'src/ts/characters'

    let { image, type, children }: {
        image: string
        type: Parameters<typeof getCharImage>[1]
        children: Snippet<[string | undefined]>
    } = $props()
    let shown = $state.raw<string>()

    // Not an await block, which keeps the values of the update that drew it, such as a chat loaded whole, while it is on the screen.
    $effect.pre(() => {
        let current = true
        void getCharImage(image, type).then((result) => { if (current) shown = result })
        return () => { current = false }
    })
</script>

{@render children(shown)}
