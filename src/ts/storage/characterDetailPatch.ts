import type { CharacterDetail } from './persistentDataStore'
import { canonicalJson, messageReplaceRange } from './saveCoordinatorHelpers'

/** Fields of a character's own record that a detail mutation committed. */
export type CharacterDetailPatch = Partial<CharacterDetail>

/** Writes the patch onto a character record; `undefined` removes the field instead of storing it. */
export function applyCharacterDetailPatch<T extends object>(target: T, patch: CharacterDetailPatch): T {
    for (const [key, value] of Object.entries(patch)) {
        if (value === undefined) delete (target as Record<string, unknown>)[key]
        else (target as Record<string, unknown>)[key] = value
    }
    return target
}

/** The canonical JSON of one field of a character record; a missing field reads as `undefined`. */
export function characterDetailFieldJson(record: object, field: string): string {
    return canonicalJson({ value: (record as Record<string, unknown>)[field] })
}

/** The canonical JSON of every field of a character record except its chats, which a windowed selection holds only in part. */
export function captureCharacterDetailFields(record: object): ReadonlyMap<string, string> {
    return new Map(Object.keys(record)
        .filter((field) => field !== 'chats')
        .map((field) => [field, characterDetailFieldJson(record, field)]))
}

/**
 * The part of the patch to write over a record that may have been edited since the capture. A field
 * edited meanwhile keeps its edit. A list keeps its edit and still takes the committed change when
 * that is an append, or when the entries it replaces are where and what they were.
 */
export function unchangedCharacterDetailPatch(
    patch: CharacterDetailPatch,
    record: object,
    captured: ReadonlyMap<string, string>,
): CharacterDetailPatch {
    const result: Record<string, unknown> = {}
    for (const [field, committed] of Object.entries(patch)) {
        const before = captured.get(field) ?? characterDetailFieldJson({}, field)
        if (characterDetailFieldJson(record, field) === before) {
            result[field] = committed
            continue
        }
        const live = (record as Record<string, unknown>)[field]
        const base: unknown = JSON.parse(before).value ?? []
        if (!Array.isArray(committed) || !Array.isArray(live) || !Array.isArray(base)) continue
        const { start, deleteCount, messages } = messageReplaceRange(base, committed)
        const end = start + deleteCount
        if (start === base.length) result[field] = [...live, ...messages]
        else if (live.length === base.length &&
            canonicalJson(live.slice(start, end)) === canonicalJson(base.slice(start, end))) {
            result[field] = [...live.slice(0, start), ...messages, ...live.slice(end)]
        }
    }
    return result
}
