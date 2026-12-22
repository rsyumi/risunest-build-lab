import { sharedRootFields } from './persistentRootFields'
import { replaceArrayRange } from '../arrayRange'
import { createCatalogCharacterStub, createCatalogPresetWorkingSet, getCatalogCharacterMetadata, isCatalogPresetLoaded, isCatalogPresetWorkingSet, placeCatalogPresetBody } from './workingSetCatalog'
import { createConversationSummaryStub, createConversationSummaryFromMetadata } from './conversationResidency'
import type { Chat, Database, botPreset, character } from './database.svelte'
import type { CapturedReceiveConversationEdits } from './saveCoordinator'
import { CONTENT_CHANGE_PAGE_LIMIT, type ContentChangeKey, type PersistentRevisionReader, type PersistentRoot } from './persistentDataStore'
import { canonicalClone, canonicalFieldJson, canonicalJson } from './saveCoordinatorHelpers'
import { canonicalJsonHasDigest } from './persistenceDigest'
import { PersistentRootBaseline, RETAINED_ROOT_FIELDS, refreshRootBaselineField, rootBaselineParts, setRootBaselineField } from './persistentRootBaseline'
import { captureMaterializedCharacter, diffFields, diffRecordCollection, recordCollections, CHARACTER_SHARED_FIELDS, CONVERSATION_SHARED_FIELDS } from './persistentUnitCapture'
import { isWorkingSetCharacterStub, patchCatalogCharacterField } from './workingSetCatalog'
import { defineOwnEnumerableProperty } from './ownEnumerableProperty'
import { isMetadataOnlySelectedConversation } from './selectedConversationLifecycle'
import { windowedTtsDefault } from './characterTtsConfig'

type CompleteCharacter = character

export class LwwWorkingSetConflictError extends Error {
    constructor(readonly kind: 'archived-owner' | 'deleted-owner' | 'deleted-conversation', readonly characterId: string, readonly conversationId?: string) {
        super(kind === 'archived-owner' ? 'Received archive conflicts with unsaved character edits' : 'Received deletion conflicts with unsaved local edits')
        this.name = 'LwwWorkingSetConflictError'
    }
}

export interface LwwWorkingSetBaseline {
    /** The retained root fields by value. */
    root: PersistentRoot
    /** Every root field by digest. */
    rootDigests: Map<string, string>
    presets: botPreset[] | null
    presetRecords: botPreset[]
    characters: CompleteCharacter[]
}

export function captureLwwWorkingSetBaseline(database: Database, root: PersistentRoot | PersistentRootBaseline, presets: botPreset[] | null, materialized?: CompleteCharacter[], presetRecords: readonly botPreset[] = [],
    liveRootDigests?: ReadonlyMap<string, string>): LwwWorkingSetBaseline {
    return { ...(root instanceof PersistentRootBaseline ? root.detach() : rootBaselineParts(root, liveRootDigests)), presets: presets && canonicalClone(presets),
        presetRecords: canonicalClone([...presetRecords]),
        characters: materialized ?? database.characters.filter((value) => !isWorkingSetCharacterStub(value)).map(captureMaterializedCharacter) }
}

export function prepareLwwReceiveDiscardBaseline(baseline: LwwWorkingSetBaseline, captured: CapturedReceiveConversationEdits): { baseline: LwwWorkingSetBaseline; keys: string[] } {
    const { rootDigests, ...values } = baseline
    const next: LwwWorkingSetBaseline = { ...canonicalClone(values), rootDigests: new Map(rootDigests) }
    const owner = next.characters.find(value => value.chaId === captured.characterId)
    const conversation = owner?.chats.find(value => value.id === captured.conversationId)
    if (!owner || !conversation) throw new Error('Discard baseline no longer contains the selected conversation')
    const keys: string[] = []
    const fields = (target: object, prefix: string[], changes: CapturedReceiveConversationEdits['characterFields']) => {
        const record = target as Record<string, unknown>
        for (const change of changes) {
            if (change.type === 'delete') delete record[change.field]
            else defineOwnEnumerableProperty(record, change.field, canonicalClone(change.value))
            keys.push(JSON.stringify([...prefix, change.field]))
        }
    }
    fields(owner, ['character', captured.characterId], captured.characterFields)
    fields(conversation, ['conversation', captured.characterId, captured.conversationId], captured.conversationFields)
    if (captured.ranges.length) {
        if (Object.hasOwn(conversation, 'message')) {
            for (const range of captured.ranges) replaceArrayRange(conversation.message, range.start, range.deleteCount, canonicalClone(range.messages))
        }
        keys.push(JSON.stringify(['messages', captured.characterId, captured.conversationId]))
    }
    return { baseline: next, keys }
}

/** Only the resident catalog and conversation targets survive a native history page. */
export interface ReceiveProjectionScope {
    root: boolean
    presets: boolean
    additions: boolean
    characters: Set<string>
    messages: Map<string, Set<string>>
    counts: Map<CompleteCharacter, number>
}

/** Keys needed to merge the current stored state after a receive outlives its original revision. */
export async function readLwwReceiveRebaseKeys(
    database: Database, baseline: LwwWorkingSetBaseline, reader: PersistentRevisionReader, afterRevision: number, forceCurrentState = false,
    scope?: ReceiveProjectionScope,
): Promise<{ keys: string[]; unknownPluginChanges: boolean }> {
    let changes: ContentChangeKey[] | null = []
    try {
        if (forceCurrentState || (!scope && !reader.readWorkingSetChangePage)) changes = null
        else if (!scope && reader.readWorkingSetChangePage) {
            let after: ContentChangeKey | null = null
            while (true) {
                const page = await reader.readWorkingSetChangePage(afterRevision, after, CONTENT_CHANGE_PAGE_LIMIT)
                changes.push(...page)
                if (page.length < CONTENT_CHANGE_PAGE_LIMIT) break
                after = page[page.length - 1]
            }
            if (changes.some(key => !['root', 'preset', 'character', 'conversation', 'plugin', 'asset', 'inlay', 'owner'].includes(key.kind) ||
                key.kind === 'owner' && !['character-additional-assets', 'root-module-assets', 'persona-embedded-module-assets'].includes(key.key1))) changes = null
        }
    } catch { changes = null }
    const keys = new Set<string>()
    const add = (...parts: string[]) => keys.add(JSON.stringify(parts))
    const fields = (parts: string[], before: object, after: object, excluded = new Set<string>()) => {
        for (const mutation of diffFields(parts, before, after, excluded)) keys.add(mutation.key)
    }
    if (!changes || scope?.root || changes.some(key => key.kind === 'root' || key.kind === 'owner' && key.key1 !== 'character-additional-assets')) {
        const remote = (await reader.readRoot()).value as unknown as Record<string, unknown>
        for (const name of new Set([...baseline.rootDigests.keys(), ...Object.keys(remote)])) {
            if (canonicalJsonHasDigest(canonicalFieldJson(remote[name]), baseline.rootDigests.get(name))) continue
            const before = (baseline.root as unknown as Record<string, unknown>)[name]
            const after = remote[name]
            if (recordCollections.has(name)) {
                for (const value of diffRecordCollection(name, (before ?? []) as unknown[], (after ?? []) as unknown[])) keys.add(value.key)
            } else if (name === 'personas') {
                const previous = new Map(((before ?? []) as { id: string }[]).map(value => [value.id, value]))
                const current = new Map(((after ?? []) as { id: string }[]).map(value => [value.id, value]))
                for (const id of new Set([...previous.keys(), ...current.keys()])) {
                    if (previous.has(id) !== current.has(id)) add('exists', 'persona', id)
                    if (current.has(id)) fields(['persona', id], previous.get(id) ?? {}, current.get(id)!, new Set(['id']))
                }
                if (canonicalJson([...previous.keys()]) !== canonicalJson([...current.keys()])) add('order', 'personas')
            } else if (name === 'explicitGlobalChatVariables' || name === 'protectedPresetValues') {
                for (const value of diffFields([], (before ?? {}) as object, (after ?? {}) as object)) {
                    const field = (JSON.parse(value.key) as string[])[0]
                    add(name === 'protectedPresetValues' ? 'preset-protected' : field.startsWith('toggle_') ? 'toggle' : 'variable', field)
                }
            } else add('root', name)
        }
    }
    const liveCharacters = new Map(database.characters.map(value => [value.chaId, value]))
    const beforeCharacters = new Map(baseline.characters.map(value => [value.chaId, value]))
    const characterIds = new Set(scope && changes ? scope.characters : changes?.flatMap(key => key.kind === 'character' || key.kind === 'conversation' ? [key.key1]
        : key.kind === 'owner' && key.key1 === 'character-additional-assets' ? [key.key2] : []) ?? liveCharacters.keys())
    if (!changes || scope?.additions) {
        for (const trash of [false, true]) {
            let cursor: string | undefined
            do {
                const page = await reader.queryCharacters({ order: 'configured', trash, limit: 128, cursor })
                for (const value of page.items) if (!changes || !liveCharacters.has(value.id)) characterIds.add(value.id)
                cursor = page.nextCursor
            } while (cursor)
        }
    }
    for (const id of characterIds) {
        const live = liveCharacters.get(id), before = beforeCharacters.get(id)
        const summary = await reader.readCharacterSummary(id)
        if (!summary || !live) { add('exists', 'character', id); continue }
        if (summary.archived || getCatalogCharacterMetadata(live)?.residency === 'archived') {
            add('archive', id)
            if (summary.archived) continue
        }
        if (scope && getCatalogCharacterMetadata(live)?.conversationCount !== summary.conversationCount) {
            scope.counts.set(live, summary.conversationCount)
        }
        if (isWorkingSetCharacterStub(live) || !before) {
            fields(['character', id], live, createCatalogCharacterStub(summary), new Set(['chaId', 'chats']))
            continue
        }
        const detail = await reader.readCharacter(id)
        if (!detail) { add('exists', 'character', id); continue }
        fields(['character', id], before, detail.value, new Set(['chaId', 'chats', 'chatFolders']))
        const currentIds: string[] = []
        let cursor: string | undefined
        do {
            const page = await reader.queryConversations({ characterId: id, order: 'configured', limit: 128, cursor })
            currentIds.push(...page.items.map(value => value.id)); cursor = page.nextCursor
        } while (cursor)
        const previous = new Map(before.chats.map(chat => [chat.id, chat]))
        const current = new Set(currentIds)
        for (const chatId of new Set([...previous.keys(), ...current])) {
            if (previous.has(chatId) !== current.has(chatId)) add('exists', 'conversation', id, chatId)
            if (!current.has(chatId) || !previous.has(chatId)) continue
            const metadata = await reader.readConversationMetadata(id, chatId)
            if (!metadata) { add('exists', 'conversation', id, chatId); continue }
            fields(['conversation', id, chatId], previous.get(chatId)!, metadata.value.conversation, new Set(['id', 'message']))
            if (!changes || scope?.messages.get(id)?.has(chatId) || changes.some(key => key.kind === 'conversation' && key.key1 === id && key.key2 === chatId)) {
                const old = previous.get(chatId)!
                const current = live.chats.find(chat => chat.id === chatId)
                if (Object.hasOwn(old, 'message') && current && Object.prototype.propertyIsEnumerable.call(current, 'message')) {
                    const conversation = await reader.readConversation(id, chatId)
                    if (conversation && canonicalJson(old.message) !== canonicalJson(conversation.value.message)) add('messages', id, chatId)
                } else add('messages', id, chatId)
            }
        }
        // Membership appends incoming chats. Apply the stored order only once they exist.
        if (canonicalJson([...previous.keys()]) !== canonicalJson(currentIds) || canonicalJson(before.chatFolders ?? []) !== canonicalJson(detail.value.chatFolders ?? [])) add('order', 'conversations', id)
    }
    if (!changes || scope?.presets || changes.some(key => key.kind === 'preset')) {
        const catalog = await reader.queryPresets()
        const previous = new Map([...(baseline.presets ?? []), ...baseline.presetRecords].map(value => [value['id'] as string, value]))
        const currentIds = catalog.items.map(value => value.id)
        const oldIds = database.botPresets.filter(Boolean).map(value => value['id'] as string)
        if (canonicalJson(oldIds) !== canonicalJson(currentIds)) add('order', 'presets')
        for (const id of new Set([...previous.keys(), ...currentIds])) {
            if (!previous.has(id) || !currentIds.includes(id)) { add('exists', 'preset', id); continue }
            const remote = await reader.readPreset(id)
            if (remote) fields(['preset', id], previous.get(id)!, remote.value, new Set(['id']))
        }
    }
    // The native driver fences storage independently of working-set publication.
    if (scope) return { keys: [...keys], unknownPluginChanges: changes === null }
    if (changes) {
        for (const key of changes) if (key.kind === 'plugin') add('plugin', key.key1, key.key2)
    } else {
        const owners = new Set((baseline.root.plugins ?? []).map(plugin => plugin.name))
        for (const item of (await reader.queryPluginStorage()).items) owners.add(item.owner)
        for (const owner of owners) add('order', 'plugin-storage', owner)
    }
    return { keys: [...keys], unknownPluginChanges: changes === null }
}

function writeField(target: object, remote: object, field: string): void {
    const value = target as Record<string, unknown>, next = remote as Record<string, unknown>
    if (!Object.hasOwn(next, field)) delete value[field]
    // Only assignment makes a state proxy report a new key to cached captures.
    else if (field === '__proto__') defineOwnEnumerableProperty(value, field, canonicalClone(next[field]))
    else value[field] = canonicalClone(next[field])
}

function patchField(live: object, baseline: object, remote: object, field: string): void {
    const current = live as Record<string, unknown>, before = baseline as Record<string, unknown>
    const unchanged = canonicalJson({ value: current[field] }) === canonicalJson({ value: before[field] })
    if (unchanged) writeField(current, remote, field)
    writeField(before, remote, field)
}

/** A send and the page both add tool calls and chat variables. Keep local changes by call ID or variable name. */
function patchGenerationMap(live: Chat, before: Chat, stored: Pick<Chat, 'toolCalls' | 'scriptstate'>, field: 'toolCalls' | 'scriptstate'): void {
    const current = live[field] ?? {}
    if (!stored[field] || typeof current !== 'object' || Array.isArray(current)) {
        patchField(live, before, stored, field)
        return
    }
    const previous = before[field] ?? {}
    const merged: Record<string, unknown> = canonicalClone(stored[field])
    for (const id of new Set([...Object.keys(previous), ...Object.keys(current)])) {
        const local = Object.hasOwn(current, id) ? current[id] : undefined
        const saved = Object.hasOwn(previous, id) ? previous[id] : undefined
        if (canonicalFieldJson(local) !== canonicalFieldJson(saved)) writeField(merged, current, id)
    }
    if (live[field] || Object.keys(merged).length) Object.assign(live, { [field]: merged })
    writeField(before, stored, field)
}

/** Patches a root field the baseline keeps only by digest, and records the received value's digest. */
function patchRootField(live: object, baseline: LwwWorkingSetBaseline, remote: object, field: string): void {
    if (canonicalJsonHasDigest(canonicalFieldJson((live as Record<string, unknown>)[field]), baseline.rootDigests.get(field))) writeField(live, remote, field)
    setRootBaselineField(baseline, field, Object.hasOwn(remote, field) ? (remote as Record<string, unknown>)[field] : undefined)
}

export async function applyLwwWorkingSetUnits(
    database: Database, baseline: LwwWorkingSetBaseline, store: PersistentRevisionReader, affectedKeys: readonly string[], liveIndex?: ReadonlyMap<string, CompleteCharacter>, allowLocalFields = false, beforeProjection?: () => void, afterProjection?: () => void, nativeReceive = false,
    generation?: { characterId: string; conversationId: string } | null,
    verifyProjection?: () => Promise<void>,
    heldGenerations?: {
        targets: readonly { characterId: string; conversationId: string }[]
        replay(before: Chat['message'], live: Chat['message'], stored: Chat['message']): Chat['message']
    },
): Promise<LwwWorkingSetBaseline> {
    const charactersById = liveIndex ?? new Map(database.characters.map((value) => [value.chaId,value]))
    // A stub holds only catalog fields, so no baseline describes it.
    const baselineById = new Map(baseline.characters.filter((value) => {
        const live = charactersById.get(value.chaId)
        return !live || !isWorkingSetCharacterStub(live)
    }).map((value) => [value.chaId,value]))
    let keys = affectedKeys.map((key) => JSON.parse(key) as string[])
        .filter(([kind, , field, metadataField]) => allowLocalFields || (kind !== 'character' || CHARACTER_SHARED_FIELDS.has(field)) && (kind !== 'conversation' || CONVERSATION_SHARED_FIELDS.has(metadataField)))
        .sort((a, b) => Number(a[0] === 'root' && ['botPresetsId', 'selectedPersona'].includes(a[1])) - Number(b[0] === 'root' && ['botPresetsId', 'selectedPersona'].includes(b[1])))
    const summaries = new Map<string, Awaited<ReturnType<PersistentRevisionReader['readCharacterSummary']>>>()
    for (const [kind, id] of keys) if (nativeReceive && kind === 'archive') summaries.set(id, await store.readCharacterSummary(id))
    keys = keys.filter(([kind, id, owner]) => !summaries.get(kind === 'order' && id === 'conversations' ? owner : id)?.archived ||
        !['character', 'conversation', 'messages'].includes(kind) && !(kind === 'order' && id === 'conversations'))
    const root = keys.some(([kind]) => ['root', 'variable', 'toggle', 'record', 'order', 'persona', 'preset-protected', 'exists'].includes(kind))
        ? (await store.readRoot()).value : null
    const details = new Map<string, CompleteCharacter | null>()
    for (const [kind, id] of keys) if (kind === 'character') {
        if (!details.has(id)) {
            if (nativeReceive && charactersById.has(id) && isWorkingSetCharacterStub(charactersById.get(id)!)) {
                const summary = await store.readCharacterSummary(id)
                details.set(id, summary ? createCatalogCharacterStub(summary) : null)
            } else {
                const value = await store.readCharacter(id)
                details.set(id, value ? { ...value.value, chats: [] } as CompleteCharacter : null)
            }
        }
    }
    const presets = new Map<string, Awaited<ReturnType<PersistentRevisionReader['readPreset']>>>()
    const metadata = new Map<string, Awaited<ReturnType<PersistentRevisionReader['readConversationMetadata']>>>()
    const conversations = new Map<string, Awaited<ReturnType<PersistentRevisionReader['readConversation']>>>()
    const orders = new Map<string, string[]>()
    let presetCatalog: Awaited<ReturnType<PersistentRevisionReader['queryPresets']>> | undefined
    const pair = (characterId: string, conversationId: string) => JSON.stringify([characterId, conversationId])
    const catalogPresets = isCatalogPresetWorkingSet(database.botPresets)
    const usePresetSummary = (id: string) => nativeReceive && catalogPresets && !isCatalogPresetLoaded(database.botPresets, id)
    const presetSummaryField = (field: string) => field === 'name' || field === 'image'
    // Places a preset's stored body in place of its catalog summary.
    const placePresetBody = (index: number, value: botPreset) => {
        const recorded = baseline.presetRecords.findIndex((record) => record['id'] === value.id)
        if (recorded >= 0) baseline.presetRecords.splice(recorded, 1)
        baseline.presetRecords.push(canonicalClone(value))
        placeCatalogPresetBody(database.botPresets, index, canonicalClone(value))
    }
    // A catalog working set holds its selection's body, also when the selection fell back to another preset.
    const placeSelectedBody = () => {
        const id = database.botPresets[database.botPresetsId]?.['id']
        const preset = typeof id === 'string' ? presets.get(id) : undefined
        if (preset && !isCatalogPresetLoaded(database.botPresets, id as string)) placePresetBody(database.botPresetsId, preset.value)
    }
    const readPreset = async (id: string) => {
        if (presets.has(id)) return
        const live = database.botPresets.find((value) => value?.['id'] === id)
        if (live && !baseline.presets?.some((value) => value['id'] === id) && !baseline.presetRecords.some((value) => value['id'] === id)) baseline.presetRecords.push(canonicalClone(live))
        presets.set(id, await store.readPreset(id))
    }
    for (const [kind, id, field, metadataField] of keys) {
        if (kind === 'preset') {
            if (usePresetSummary(id)) {
                if (presetSummaryField(field)) presetCatalog ??= await store.queryPresets()
            } else if (!catalogPresets || database.botPresets.some((value) => value?.['id'] === id)) await readPreset(id)
        }
        if (!catalogPresets && kind === 'exists' && id === 'preset') await readPreset(field)
        if (kind === 'root' && id === 'botPresetsId') {
            const received = typeof root?.botPresetsId === 'string' ? root.botPresetsId : undefined
            if (received) await readPreset(received)
            if (received && presets.get(received)) presetCatalog ??= await store.queryPresets()
            else if (catalogPresets) {
                // An index names the preset at that position; a selection naming a preset this device does not
                // hold, or none, falls back to the first. The selection key runs last, so a received order or
                // removal has already read that catalog.
                const index = typeof root?.botPresetsId === 'number' ? root.botPresetsId : 0
                const selected = presetCatalog ? presetCatalog.items.find((item) => item.configuredIndex === index)?.id : database.botPresets[index]?.['id']
                if (typeof selected === 'string') await readPreset(selected)
            }
        }
        if ((kind === 'order' && id === 'presets') || (kind === 'exists' && id === 'preset')) {
            presetCatalog ??= await store.queryPresets()
            // A removed selection falls back to the first preset.
            const selectedId = database.botPresets[database.botPresetsId]?.['id']
            if (catalogPresets && !presetCatalog.items.some((item) => item.id === selectedId) && presetCatalog.items[0]) await readPreset(presetCatalog.items[0].id)
        }
        if (kind === 'conversation' || kind === 'messages') {
            const live = charactersById.get(id)?.chats.find((value) => value.id === field)
            const before = baselineById.get(id)?.chats.find((value) => value.id === field)
            if (live && before) {
                const key = pair(id, field)
                if (kind === 'messages') {
                    if (Object.hasOwn(before, 'message') && Object.prototype.propertyIsEnumerable.call(live, 'message') && !conversations.has(key)) conversations.set(key, await store.readConversation(id, field))
                } else if (!metadata.has(key)) metadata.set(key, await store.readConversationMetadata(id, field))
            }
        }
        if (kind === 'order' && id === 'conversations' && charactersById.has(field) && baselineById.has(field) && !orders.has(field)) {
            const ids: string[] = []
            let cursor: string | undefined
            do { const page = await store.queryConversations({ characterId: field, order: 'configured', limit: 128, cursor }); ids.push(...page.items.map((item) => item.id)); cursor = page.nextCursor } while (cursor)
            orders.set(field, ids)
            if (!details.has(field)) { const value = await store.readCharacter(field); details.set(field, value ? { ...value.value, chats: [] } as CompleteCharacter : null) }
        }
        if (kind === 'exists' && id === 'character' && !summaries.has(field)) summaries.set(field, await store.readCharacterSummary(field))
        if (kind === 'exists' && id === 'conversation' && !metadata.has(pair(field, metadataField))) metadata.set(pair(field, metadataField), await store.readConversationMetadata(field, metadataField))
    }
    const presetSummaries = new Map(presetCatalog?.items.map((summary) => [summary.id, summary]))
    if (verifyProjection) await verifyProjection()
    beforeProjection?.()
    for (const [kind, id] of keys) if (nativeReceive && kind === 'archive' && summaries.get(id)?.archived) {
        const live = charactersById.get(id), before = baselineById.get(id)
        if (live && !isWorkingSetCharacterStub(live) && (!before || canonicalJson(captureMaterializedCharacter(live)) !== canonicalJson(before))) {
            throw new LwwWorkingSetConflictError('archived-owner', id)
        }
    }
    for (const [kind, scope, characterId, conversationId] of keys) if (nativeReceive && kind === 'exists') {
        const live = charactersById.get(characterId), before = baselineById.get(characterId)
        if (!live || isWorkingSetCharacterStub(live)) continue
        if (scope === 'character' && !summaries.get(characterId) && (!before || canonicalJson(captureMaterializedCharacter(live)) !== canonicalJson(before))) {
            throw new LwwWorkingSetConflictError('deleted-owner', characterId)
        }
        if (scope === 'conversation' && !metadata.get(pair(characterId, conversationId))) {
            const current = captureMaterializedCharacter({ ...live, chats: live.chats.filter(chat => chat.id === conversationId) }).chats[0]
            const original = before?.chats.find(chat => chat.id === conversationId)
            if (current && (!original || canonicalJson(current) !== canonicalJson(original))) {
                throw new LwwWorkingSetConflictError('deleted-conversation', characterId, conversationId)
            }
        }
    }
    // A receive can see a native reply before the ticket adopts it. Rebase held edits before
    // patchField moves the baseline, or the later adoption sees the new reply as a deleted row.
    if (heldGenerations) {
        const edits: Array<{ live: Chat; messages: Chat['message'] }> = []
        for (const { characterId, conversationId } of heldGenerations.targets) {
            const remote = conversations.get(pair(characterId, conversationId))
            if (!remote) continue
            const live = charactersById.get(characterId)?.chats.find(chat => chat.id === conversationId)
            const before = baselineById.get(characterId)?.chats.find(chat => chat.id === conversationId)
            if (!live || !before || canonicalJson(live.message) === canonicalJson(before.message)) continue
            edits.push({ live, messages: heldGenerations.replay(before.message, live.message, remote.value.message) })
        }
        for (const { live, messages } of edits) live.message = messages
    }
    // Retained root fields changed in place are hashed once, after the last unit.
    const changedRootFields = new Set<string>()
    for (const [kind, id, field, metadataField] of keys) {
        if (kind === 'root' && root && (allowLocalFields || sharedRootFields.has(id))) {
            if (id === 'botPresetsId' && typeof root.botPresetsId === 'string') {
                const preset = presets.get(root.botPresetsId)
                if (preset) {
                    const catalog = presetCatalog!
                    const index = catalog.items.find((item) => item.id === root.botPresetsId)?.configuredIndex
                    if (index !== undefined) {
                        const live = database.botPresets.find((value) => value?.['id'] === root.botPresetsId)
                        const before = baseline.presets?.find((value) => value['id'] === root.botPresetsId) ?? baseline.presetRecords.find((value) => value['id'] === root.botPresetsId)
                        if (live && before && isCatalogPresetLoaded(database.botPresets, root.botPresetsId)) {
                            for (const field of new Set([...Object.keys(before), ...Object.keys(preset.value)])) patchField(live, before, preset.value, field)
                        } else placePresetBody(index, preset.value)
                    }
                }
            }
            const remote = { ...root } as unknown as Record<string, unknown>
            // A removed selection selects the first record.
            if ((id === 'botPresetsId' || id === 'selectedPersona') && !Object.hasOwn(remote, id)) remote[id] = 0
            if (id === 'botPresetsId' && typeof remote[id] === 'string') remote[id] = Math.max(0, database.botPresets.findIndex((value) => value?.['id'] === remote[id]))
            if (id === 'selectedPersona' && typeof remote[id] === 'string') remote[id] = Math.max(0, database.personas?.findIndex((value) => value.id === remote[id]) ?? 0)
            if (!RETAINED_ROOT_FIELDS.has(id)) {
                patchRootField(database, baseline, remote, id)
                continue
            }
            const before = { ...baseline.root } as unknown as Record<string, unknown>
            if (id === 'botPresetsId' && typeof before[id] === 'string') before[id] = Math.max(0, database.botPresets.findIndex((value) => value?.['id'] === before[id]))
            if (id === 'selectedPersona' && typeof before[id] === 'string') before[id] = Math.max(0, database.personas?.findIndex((value) => value.id === before[id]) ?? 0)
            patchField(database, before, remote, id)
            if (id === 'botPresetsId') placeSelectedBody()
            setRootBaselineField(baseline, id, Object.hasOwn(root, id) ? (root as unknown as Record<string, unknown>)[id] : undefined)
            // The record a received index or unresolved selection lands on is not a local selection to save.
            if (id === 'botPresetsId' || id === 'selectedPersona') {
                const records: readonly ({ id?: unknown } | undefined)[] = (id === 'botPresetsId' ? database.botPresets : database.personas) ?? []
                const received = root[id], index = database[id]
                if ((typeof received !== 'string' || !records.some((value) => value?.id === received)) && index === remote[id]) {
                    const fallbackId = records[index]?.id
                    setRootBaselineField(baseline, id, typeof fallbackId === 'string' ? fallbackId : index)
                }
            }
        } else if (kind === 'character') {
            const live = charactersById.get(id)
            const before = baselineById.get(id)
            const remote = details.get(id)
            if (!live || !remote) continue
            // A stub takes its catalog fields from the stored record.
            if (isWorkingSetCharacterStub(live)) {
                patchCatalogCharacterField(live, remote, field)
                continue
            }
            if (!before) continue
            const selected = live.chats[live.chatPage]
            if (selected && isMetadataOnlySelectedConversation(selected)) {
                // A default mounted during receive yields to the incoming config or a change of mode.
                const config = windowedTtsDefault(before, live)
                if (config && (field === config.field || (field === 'ttsMode' && live.ttsMode !== remote.ttsMode))) {
                    delete live[config.field]
                }
            }
            for (const key of [field]) {
                if (key !== 'statics' || allowLocalFields) { patchField(live, before, remote, key); continue }
                const sharedStatics = (value: unknown) => value && typeof value === 'object' ? Object.fromEntries(Object.entries(value).filter(([key]) => key !== 'messages')) : value
                const liveView = {statics:sharedStatics(live['statics'])}, beforeView = {statics:sharedStatics(before['statics'])}
                patchField(liveView, beforeView, {statics:sharedStatics(remote['statics'])}, 'statics')
                for (const [target, view] of [[live,liveView],[before,beforeView]] as const) {
                    const local = target['statics'] as Record<string, unknown> | undefined
                    if (view.statics === undefined && !local?.messages) delete target['statics']
                    else target['statics'] = {...view.statics as object, ...(local && Object.hasOwn(local, 'messages') ? {messages:local.messages} : {})}
                }
            }
        } else if (kind === 'conversation' || kind === 'messages') {
            const liveCharacter = charactersById.get(id)
            const beforeCharacter = baselineById.get(id)
            const live = liveCharacter?.chats.find((value) => value.id === field)
            const before = beforeCharacter?.chats.find((value) => value.id === field)
            if (!live || !before) continue
            if (kind === 'messages') {
                if (!Object.hasOwn(before, 'message') || !Object.prototype.propertyIsEnumerable.call(live, 'message')) continue
                const remote = conversations.get(pair(id, field))
                if (remote) patchField(live, before, remote.value, 'message')
            } else {
                const remote = metadata.get(pair(id, field))
                if (!remote) continue
                if ((metadataField === 'toolCalls' || metadataField === 'scriptstate') && (
                    generation?.characterId === id && generation.conversationId === field
                    || heldGenerations?.targets.some(target => target.characterId === id && target.conversationId === field)
                )) {
                    patchGenerationMap(live, before, remote.value.conversation, metadataField)
                } else patchField(live, before, remote.value.conversation, metadataField)
            }
        } else if (kind === 'preset') {
            const live = database.botPresets.find((value) => value?.['id'] === id)
            const before = baseline.presets?.find((value) => value['id'] === id) ?? baseline.presetRecords.find((value) => value['id'] === id)
            if (!live) continue
            if (usePresetSummary(id)) {
                const summary = presetSummaries.get(id)
                if (summary && presetSummaryField(field)) patchField(live, before ?? { ...live }, summary, field)
            } else {
                const remote = presets.get(id)
                if (remote && before) patchField(live, before, remote.value, field)
            }
        } else if (root && kind === 'exists' && id === 'persona') {
            const before = baseline.root.personas ?? [], live = database.personas ?? []
            const previous = before.find((value) => value.id === field), current = live.find((value) => value.id === field), remote = root.personas?.find((value) => value.id === field)
            const replace = (values: typeof live) => remote ? [...values.filter((value) => value.id !== field), canonicalClone(remote)] : values.filter((value) => value.id !== field)
            // A deleted ID is retired, so a local edit under it could never be saved.
            if (!remote || canonicalJson(previous ?? null) === canonicalJson(current ?? null)) {
                const selectedId = live[database.selectedPersona]?.id
                database.personas = replace(live)
                const index = database.personas.findIndex((value) => value.id === selectedId)
                database.selectedPersona = Math.max(0, index)
                // The fallback after a remote deletion is not a local selection to save.
                if (index < 0) setRootBaselineField(baseline, 'selectedPersona', database.personas[database.selectedPersona]?.id ?? database.selectedPersona)
            }
            baseline.root.personas = replace(before)
            changedRootFields.add('personas')
        } else if (root && kind === 'persona') {
            const live = database.personas?.find((value) => value.id === id)
            const before = baseline.root.personas?.find((value) => value.id === id)
            const remote = root.personas?.find((value) => value.id === id)
            if (live && before && remote) {
                patchField(live, before, remote, field)
                changedRootFields.add('personas')
            }
        } else if (root && (kind === 'record' || kind === 'exists' && ['modules', 'loadouts', 'customModels'].includes(id))) {
            const identity = id === 'plugins' ? 'name' : 'id'
            const live = database as unknown as Record<string, unknown[]>, before = baseline.root as unknown as Record<string, unknown[]>, remote = root as unknown as Record<string, unknown[]>
            const itemId = (value: unknown) => (value as Record<string, unknown>)[identity]
            const original = before[id]?.find((value) => itemId(value) === field)
            const current = live[id]?.find((value) => itemId(value) === field)
            const next = remote[id]?.find((value) => itemId(value) === field)
            const replace = (values: unknown[] = []) => {
                const index = values.findIndex((value) => itemId(value) === field)
                if (next === undefined) { if (index >= 0) values.splice(index, 1) }
                else if (index >= 0) values[index] = canonicalClone(next)
                else values.push(canonicalClone(next))
                return values
            }
            // A deleted ID is retired, so a local edit under it could never be saved.
            if ((kind === 'exists' && next === undefined) || canonicalJson(current ?? null) === canonicalJson(original ?? null)) live[id] = replace(live[id])
            before[id] = replace(before[id])
            changedRootFields.add(id)
        } else if (root && ['variable', 'toggle', 'preset-protected'].includes(kind)) {
            const rootField = kind === 'preset-protected' ? 'protectedPresetValues' : 'explicitGlobalChatVariables'
            const live = database as unknown as Record<string, Record<string, unknown>>, before = baseline.root as unknown as Record<string, Record<string, unknown>>, remote = root as unknown as Record<string, Record<string, unknown>>
            patchField(live[rootField] ??= {}, before[rootField] ??= {}, remote[rootField] ?? {}, id)
            changedRootFields.add(rootField)
            live[rootField] = { ...live[rootField] }
        } else if (kind === 'order' && id === 'conversations') {
            const live = charactersById.get(field)
            const before = baselineById.get(field)
            if (!live || !before) continue
            const ids = orders.get(field) ?? []
            const order = new Map(ids.map((value,index) => [value,index]))
            const sort = (chats: Chat[]) => [...chats].sort((a,b) => (order.get(a.id) ?? Infinity) - (order.get(b.id) ?? Infinity))
            if (canonicalJson(live.chats.map((value) => value.id)) === canonicalJson(before.chats.map((value) => value.id))) live.chats = sort(live.chats)
            before.chats = sort(before.chats)
            const remoteDetail = details.get(field)
            if (remoteDetail) patchField(live, before, remoteDetail, 'chatFolders')
        } else if (root && kind === 'order' && ['modules', 'plugins', 'personas', 'loadouts', 'customModels'].includes(id)) {
            const identity = id === 'plugins' ? 'name' : 'id'
            const remote = root as unknown as Record<string, Record<string, unknown>[]>
            const order = new Map((remote[id] ?? []).map((item, index) => [item[identity], index]))
            const sort = (values: Record<string, unknown>[] = []) => [...values].sort((a,b) => (order.get(a[identity]) ?? Infinity) - (order.get(b[identity]) ?? Infinity))
            const live = database as unknown as Record<string, Record<string, unknown>[]>, before = baseline.root as unknown as Record<string, Record<string, unknown>[]>
            if (canonicalJson((live[id] ?? []).map((value) => value[identity])) === canonicalJson((before[id] ?? []).map((value) => value[identity]))) {
                const selectedId = id === 'personas' ? database.personas?.[database.selectedPersona]?.id : undefined
                live[id] = sort(live[id])
                if (id === 'personas') database.selectedPersona = Math.max(0, database.personas?.findIndex((value) => value.id === selectedId) ?? 0)
            }
            before[id] = sort(before[id])
            changedRootFields.add(id)
        } else if (root && kind === 'order' && id === 'characters') {
            patchRootField(database, baseline, root, 'characterOrder')
        } else if ((kind === 'order' && id === 'presets') || (kind === 'exists' && id === 'preset')) {
            const selectedId = database.botPresets[database.botPresetsId]?.['id']
            const catalog = presetCatalog!
            const byId = new Map(database.botPresets.filter(Boolean).map((value) => [value['id'], value]))
            if (catalogPresets) {
                const loaded = catalog.items.filter((summary) => byId.has(summary.id) && isCatalogPresetLoaded(database.botPresets, summary.id))
                    .map((summary) => ({ summary, value: byId.get(summary.id)! }))
                const active = loaded.find(({ summary }) => summary.id === selectedId) ?? null
                database.botPresets = createCatalogPresetWorkingSet(catalog, active, loaded.filter((body) => body !== active))
            }
            if (!nativeReceive || !catalogPresets) {
                const next = catalog.items.map((summary) =>
                    byId.get(summary.id) ?? canonicalClone(presets.get(summary.id)?.value ?? { id: summary.id, name: summary.name, image: summary.image }) as botPreset,
                )
                if (catalogPresets) {
                    for (let index = 0; index < next.length; index++) database.botPresets[index] = next[index]
                } else database.botPresets = next
            }
            const selectedIndex = database.botPresets.findIndex((value) => value['id'] === selectedId)
            database.botPresetsId = Math.max(0, selectedIndex)
            placeSelectedBody()
            // The fallback after a remote deletion is not a local selection to save.
            if (selectedIndex < 0) {
                const fallbackId = database.botPresets[database.botPresetsId]?.['id']
                setRootBaselineField(baseline, 'botPresetsId', typeof fallbackId === 'string' ? fallbackId : database.botPresetsId)
            }
            if (baseline.presets) baseline.presets = catalog.items.map((summary, index) => baseline.presets!.find((value) => value['id'] === summary.id) ?? canonicalClone(presets.get(summary.id)?.value ?? byId.get(summary.id) ?? database.botPresets[index]))
        } else if (nativeReceive && kind === 'archive') {
            const summary = summaries.get(id)
            const index = database.characters.findIndex(value => value.chaId === id)
            if (summary && index >= 0 && (summary.archived || getCatalogCharacterMetadata(database.characters[index])?.residency === 'archived')) {
                database.characters[index] = createCatalogCharacterStub(summary)
                baseline.characters = baseline.characters.filter(value => value.chaId !== id)
            }
        } else if (kind === 'exists' && id === 'character') {
            const summary = summaries.get(field)
            if (summary && !charactersById.has(field)) database.characters.push(createCatalogCharacterStub(summary))
            if (!summary) {
                database.characters = database.characters.filter((value) => value.chaId !== field)
                baseline.characters = baseline.characters.filter((value) => value.chaId !== field)
            }
        } else if (kind === 'exists' && id === 'conversation') {
            const live = charactersById.get(field)
            const before = baselineById.get(field)
            const conversationMetadata = metadata.get(pair(field, metadataField))
            if (live && before && conversationMetadata && !live.chats.some((value) => value.id === metadataField)) {
                const stub = createConversationSummaryStub(createConversationSummaryFromMetadata(field, conversationMetadata.value.conversation, live.chats.length, conversationMetadata.value.totalMessages, 0))
                live.chats.push(stub)
                before.chats.push({ ...conversationMetadata.value.conversation } as Chat)
            }
            if (live && before && !conversationMetadata) {
                live.chats = live.chats.filter((value) => value.id !== metadataField)
                before.chats = before.chats.filter((value) => value.id !== metadataField)
            }
        }
    }
    for (const field of changedRootFields) refreshRootBaselineField(baseline, field)
    afterProjection?.()
    return baseline
}
