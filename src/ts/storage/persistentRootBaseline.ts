import type { PersistentRoot, RootMutation } from './persistentDataStore'
import { canonicalJsonDigest } from './persistenceDigest'
import { recordCollections } from './persistentUnitCapture'
import { canonicalClone, canonicalFieldJson, canonicalJson } from './saveCoordinatorHelpers'
import { defineOwnEnumerableProperty } from './ownEnumerableProperty'

/**
 * The digest of every root field, keyed in canonical order, and the canonical JSON of each field whose
 * digest differs from the baseline the capture was taken against (of every field when there was none).
 */
export interface PersistentRootCapture {
    readonly digests: ReadonlyMap<string, string>
    readonly json: ReadonlyMap<string, string>
}

/**
 * Root fields whose committed value is read, not only compared: record collections, personas and the
 * variable maps are diffed entry by entry, and the two selections convert between an index and an ID.
 */
export const RETAINED_ROOT_FIELDS: ReadonlySet<string> = new Set([
    ...recordCollections.keys(),
    'personas',
    'explicitGlobalChatVariables',
    'protectedPresetValues',
    'botPresetsId',
    'selectedPersona',
])

export function sameRootDigests(left: ReadonlyMap<string, string>, right: ReadonlyMap<string, string>): boolean {
    if (left === right) return true
    if (left.size !== right.size) return false
    for (const [key, digest] of left) if (right.get(key) !== digest) return false
    return true
}

/**
 * Captures a plain root field by field, each text being that field's part of the root's canonical JSON.
 * A hint whose text for a field is the same lends its digest, so only changed fields are hashed.
 */
export function captureRootFields(
    root: object,
    against: ReadonlyMap<string, string> | null | undefined,
    withJson = true,
    hints: readonly PersistentRootCapture[] = [],
): PersistentRootCapture {
    const parsed = JSON.parse(canonicalJson(root)) as Record<string, unknown>
    const digests = new Map<string, string>()
    const json = new Map<string, string>()
    for (const key of Object.keys(parsed)) {
        const text = JSON.stringify(parsed[key])
        const digest = hints.find((hint) => hint.json.get(key) === text)?.digests.get(key) ?? canonicalJsonDigest(text)
        digests.set(key, digest)
        if (withJson && against?.get(key) !== digest) json.set(key, text)
    }
    return { digests, json }
}

/** The whole root a capture describes; only a capture that kept every field's text has one. */
export function rootFromCapture(capture: PersistentRootCapture): PersistentRoot {
    const root: Record<string, unknown> = {}
    for (const key of capture.digests.keys()) {
        const json = capture.json.get(key)
        if (json === undefined) throw new Error('Root capture keeps only the changed fields')
        defineOwnEnumerableProperty(root, key, JSON.parse(json))
    }
    return root as unknown as PersistentRoot
}

/** A root a receive patches: the retained fields by value and every field by digest. */
export interface PersistentRootBaselineParts {
    root: PersistentRoot
    rootDigests: Map<string, string>
}

/** The committed root as saves compare it: a digest per field, and the retained fields by value. */
export class PersistentRootBaseline {
    private constructor(
        readonly digests: ReadonlyMap<string, string>,
        private readonly retained: ReadonlyMap<string, unknown>,
    ) {}

    static fromRoot(root: PersistentRoot, hints: readonly PersistentRootCapture[] = []): PersistentRootBaseline {
        return PersistentRootBaseline.fromCapture(captureRootFields(root, null, true, hints), null)
    }

    /** Retained values come from the capture's texts, or from `previous` for a field the capture found unchanged. */
    static fromCapture(capture: PersistentRootCapture, previous: PersistentRootBaseline | null): PersistentRootBaseline {
        const retained = new Map<string, unknown>()
        for (const key of RETAINED_ROOT_FIELDS) {
            const digest = capture.digests.get(key)
            if (digest === undefined) continue
            const text = capture.json.get(key)
            if (text !== undefined) retained.set(key, JSON.parse(text))
            else if (previous?.digests.get(key) === digest) retained.set(key, previous.retained.get(key))
            else throw new Error(`Root capture lacks the value of ${key}`)
        }
        return new PersistentRootBaseline(capture.digests, retained)
    }

    /** Copies a receive's root, which the receive goes on changing after it is adopted. */
    static fromParts(parts: PersistentRootBaselineParts): PersistentRootBaseline {
        const retained = new Map<string, unknown>()
        const root = parts.root as unknown as Record<string, unknown>
        for (const key of RETAINED_ROOT_FIELDS) {
            if (!parts.rootDigests.has(key)) continue
            if (root[key] === undefined) throw new TypeError(`Root baseline lacks the value of ${key}`)
            retained.set(key, canonicalClone(root[key]))
        }
        return new PersistentRootBaseline(new Map(parts.rootDigests), retained)
    }

    /** A retained field's committed value, shared with the baseline: callers never change it. */
    field(key: string): unknown {
        if (!RETAINED_ROOT_FIELDS.has(key)) throw new TypeError(`Root field ${key} is kept only by digest`)
        return this.retained.get(key)
    }

    matches(digests: ReadonlyMap<string, string>): boolean {
        return sameRootDigests(this.digests, digests)
    }

    /** A copy a receive may change. */
    detach(): PersistentRootBaselineParts {
        const root: Record<string, unknown> = {}
        for (const key of this.digests.keys()) {
            if (this.retained.has(key)) defineOwnEnumerableProperty(root, key, canonicalClone(this.retained.get(key)))
        }
        return { root: root as unknown as PersistentRoot, rootDigests: new Map(this.digests) }
    }

    /** The baseline with one field set to a value, or without it when the value serializes to nothing. */
    withField(key: string, value: unknown): PersistentRootBaseline {
        const json = canonicalFieldJson(value)
        const digests = new Map(this.digests)
        const retained = new Map(this.retained)
        if (json === undefined) {
            digests.delete(key)
            retained.delete(key)
        } else {
            digests.set(key, canonicalJsonDigest(json))
            if (RETAINED_ROOT_FIELDS.has(key)) retained.set(key, JSON.parse(json))
        }
        return new PersistentRootBaseline(digests, retained)
    }
}

/** The root mutations from a baseline to a capture taken against it. */
export function diffRootCapture(baseline: PersistentRootBaseline, capture: PersistentRootCapture): RootMutation[] {
    const mutations: RootMutation[] = []
    for (const key of [...new Set([...baseline.digests.keys(), ...capture.digests.keys()])].sort()) {
        const digest = capture.digests.get(key)
        if (baseline.digests.get(key) === digest) continue
        if (digest === undefined) {
            mutations.push({ type: 'delete', key })
            continue
        }
        const json = capture.json.get(key)
        if (json === undefined) throw new Error(`Root capture lacks the value of ${key}`)
        mutations.push({ type: 'set', key, value: JSON.parse(json) })
    }
    return mutations
}

/** The two selections, which the live capture resolves through the working set and a captured root may resolve differently. */
const ROOT_SELECTIONS: ReadonlySet<string> = new Set(['botPresetsId', 'selectedPersona'])

/**
 * The parts of a plain root, keeping its key order. `liveDigests`, the live capture's digests of the state `root` was
 * captured from, lend every field's digest but the selections', so only the retained fields are serialized.
 */
export function rootBaselineParts(root: PersistentRoot, liveDigests?: ReadonlyMap<string, string>): PersistentRootBaselineParts {
    const values: Record<string, unknown> = {}
    const rootDigests = new Map<string, string>()
    if (liveDigests) {
        const record = root as unknown as Record<string, unknown>
        for (const key of Object.keys(root)) {
            const retained = RETAINED_ROOT_FIELDS.has(key)
            const lent = ROOT_SELECTIONS.has(key) ? undefined : liveDigests.get(key)
            const json = lent === undefined || retained ? canonicalFieldJson(record[key]) : undefined
            // A field that serializes to nothing has no digest.
            if (json === undefined && (lent === undefined || retained)) continue
            rootDigests.set(key, lent ?? canonicalJsonDigest(json!))
            if (retained) defineOwnEnumerableProperty(values, key, JSON.parse(json!))
        }
        return { root: values as unknown as PersistentRoot, rootDigests }
    }
    const captured = captureRootFields(root, null)
    for (const key of Object.keys(root)) {
        const digest = captured.digests.get(key)
        if (digest === undefined) continue
        rootDigests.set(key, digest)
        if (RETAINED_ROOT_FIELDS.has(key)) defineOwnEnumerableProperty(values, key, JSON.parse(captured.json.get(key)!))
    }
    return { root: values as unknown as PersistentRoot, rootDigests }
}

/** Sets a receive root's field to a value, or removes it when the value is undefined. */
export function setRootBaselineField(parts: PersistentRootBaselineParts, key: string, value: unknown): void {
    const json = canonicalFieldJson(value)
    const root = parts.root as unknown as Record<string, unknown>
    if (json === undefined) {
        parts.rootDigests.delete(key)
        delete root[key]
        return
    }
    parts.rootDigests.set(key, canonicalJsonDigest(json))
    if (RETAINED_ROOT_FIELDS.has(key)) defineOwnEnumerableProperty(root, key, JSON.parse(json))
}

/** Hashes a retained field again after a receive changed its value in place. */
export function refreshRootBaselineField(parts: PersistentRootBaselineParts, key: string): void {
    const json = canonicalFieldJson((parts.root as unknown as Record<string, unknown>)[key])
    if (json === undefined) parts.rootDigests.delete(key)
    else parts.rootDigests.set(key, canonicalJsonDigest(json))
}
