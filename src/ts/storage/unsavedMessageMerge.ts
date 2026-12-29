import type { Message } from './database.svelte'
import { canonicalClone, canonicalValuesEqual } from './saveCoordinatorHelpers'

function uniqueIds(rows: readonly Message[]): Map<string, number> {
    const found = new Map<string, number>()
    const repeated = new Set<string>()
    rows.forEach((row, index) => {
        if (!row.chatId) return
        if (found.has(row.chatId)) repeated.add(row.chatId)
        found.set(row.chatId, index)
    })
    for (const id of repeated) found.delete(id)
    return found
}

/** Pairs the rows of `before` with the same rows in `after`: by a unique ID, by their content, or by the place between paired rows. */
function pairRows(before: readonly Message[], after: readonly Message[]): Map<number, number> {
    const beforeIds = uniqueIds(before)
    const afterIds = uniqueIds(after)
    const pairs = new Map<number, number>()
    for (const [id, index] of beforeIds) {
        const at = afterIds.get(id)
        if (at !== undefined) pairs.set(index, at)
    }
    /** Visits the rows without a pair between two that have one. */
    const eachGap = (visit: (rows: number[], others: number[]) => void) => {
        const paired = new Set(pairs.values())
        let rows: number[] = []
        let from = 0
        for (let index = 0; index <= before.length; index++) {
            const at = index === before.length ? after.length : pairs.get(index)
            if (at === undefined) {
                rows.push(index)
                continue
            }
            const others: number[] = []
            if (rows.length) for (let other = from; other < at; other++) if (!paired.has(other)) others.push(other)
            if (others.length) visit(rows, others)
            rows = []
            from = at + 1
        }
    }
    const named = (row: number, other: number) => beforeIds.has(before[row].chatId!) && afterIds.has(after[other].chatId!)
    // The store gives a row without an ID its first one, and a continued message the ID of its answer.
    const same = (row: number, other: number) => named(row, other)
        ? before[row].role === after[other].role && !!before[row].data && after[other].data.startsWith(before[row].data)
        : canonicalValuesEqual({ ...before[row], chatId: undefined }, { ...after[other], chatId: undefined })
    eachGap((rows, others) => {
        while (rows.length && others.length && same(rows[0], others[0])) pairs.set(rows.shift()!, others.shift()!)
        while (rows.length && others.length && same(rows.at(-1)!, others.at(-1)!)) pairs.set(rows.pop()!, others.pop()!)
        for (const row of rows) {
            const found = others.findIndex((other) => same(row, other))
            if (found >= 0) pairs.set(row, others.splice(found, 1)[0])
        }
    })
    eachGap((rows, others) => {
        if (rows.length === others.length) rows.forEach((row, index) => { if (!named(row, others[index])) pairs.set(row, others[index]) })
    })
    return pairs
}

/** The stored row with the fields the page changed since `before`. */
function mergeRow(before: Message, live: Message, stored: Message): Message {
    const [was, now, merged] = [before, live, { ...stored }].map((row) => row as unknown as Record<string, unknown>)
    for (const key of new Set([...Object.keys(was), ...Object.keys(now)])) {
        if (canonicalValuesEqual(was[key], now[key])) continue
        if (now[key] === undefined) delete merged[key]
        else merged[key] = now[key]
    }
    return merged as unknown as Message
}

/**
 * Puts the rows a page changed since `before` onto the rows another writer stored since then. Each row keeps
 * the fields the page changed, a row either side removed stays removed, and rows both sides added at one
 * place come with the stored ones first. The page's stay above `replyId`, an answer that was still awaited.
 * With `keepEdited`, a row the page changed comes back when the other writer removed it. Its first ID is no change.
 */
export function mergeUnsavedMessages(before: readonly Message[], live: readonly Message[], stored: readonly Message[], replyId?: string, keepEdited = false): Message[] {
    const inLive = pairRows(before, live)
    const inStored = pairRows(before, stored)
    const origin = new Map([...inLive].map(([row, at]) => [at, row]))
    const storedIds = uniqueIds(stored)
    const known = new Set(inStored.values())
    /** Each stored row the page still shows, with the page's new rows below it. */
    const groups: { stored: number; message?: Message; added: Message[] }[] = [{ stored: -1, added: [] }]
    let last = -1
    let moved = false
    live.forEach((message, index) => {
        const row = origin.get(index)
        if (row === undefined) {
            // A row whose commit was not acknowledged is stored already.
            const already = message.chatId ? storedIds.get(message.chatId) : undefined
            if (already === undefined || known.has(already)) groups.at(-1)!.added.push(message)
            return
        }
        moved ||= row < last
        last = row
        const at = inStored.get(row)
        if (at !== undefined) groups.push({ stored: at, message: mergeRow(before[row], message, stored[at]), added: [] })
        else if (keepEdited && !canonicalValuesEqual({ ...before[row], chatId: message.chatId }, message)) groups.at(-1)!.added.push(message)
    })
    // Only a page that moved rows itself decides their order.
    if (!moved) groups.sort((a, b) => a.stored - b.stored)
    const kept = new Set(groups.map((group) => group.stored))
    const following = new Map<number, Message[]>()
    let anchor = -1
    stored.forEach((message, index) => {
        if (kept.has(index)) anchor = index
        else if (!known.has(index)) following.set(anchor, [...following.get(anchor) ?? [], message])
    })
    return canonicalClone(groups.flatMap(({ stored: at, message, added }) => {
        const others = following.get(at) ?? []
        const reply = replyId ? others.findIndex((other) => other.chatId === replyId) : -1
        const above = reply < 0 ? others.length : reply
        return [...message ? [message] : [], ...others.slice(0, above), ...added, ...others.slice(above)]
    }))
}
