import { writable } from 'svelte/store'

// What goes on by itself after a reply, in the order it runs.
const order = ['speech', 'continue', 'resend', 'image', 'suggestions', 'multisend', 'autopilot'] as const
export type LeftFollowUp = typeof order[number]

export interface LeftFollowUpsNotice {
    readonly characterId: string
    readonly conversationId: string
    readonly name: string
    readonly items: readonly LeftFollowUp[]
}

/** The work that the last reply left out because its chat was left. */
export const leftFollowUps = writable<LeftFollowUpsNotice | null>(null)

export function reportLeftFollowUps(of: Omit<LeftFollowUpsNotice, 'items'>, items: ReadonlySet<LeftFollowUp>): void {
    if (items.size) leftFollowUps.set({ ...of, items: order.filter(item => items.has(item)) })
}

const held: LeftFollowUp[] = []

/** Marks that `item` goes on after the send that runs now, until the returned function is called. */
export function holdFollowUp(item: LeftFollowUp): () => void {
    held.push(item)
    return () => { held.splice(held.lastIndexOf(item), 1) }
}

export const heldFollowUps = (): readonly LeftFollowUp[] => held
