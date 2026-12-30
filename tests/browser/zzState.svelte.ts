import { SvelteMap } from 'svelte/reactivity'
/** A height that a row shows in place of its own, as a translation or an opened block does. */
export const extra = new SvelteMap<string, number>()
class Host {
    owner: any = $state()
    source: any = $state.raw(null)
    unread = $state(false)
    open = $state(true)
    header = $state(0)
    resolver: any = $state.raw(undefined)
    instance: any = $state.raw(undefined)
}
export const host = new Host()

/** Markup of rows of the kind `html`, by its name. */
export const htmls = new Map<string, string>()
