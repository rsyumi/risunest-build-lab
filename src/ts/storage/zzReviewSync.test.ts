import { createPluginStorageStore } from '../plugins/pluginStorageStore'
import { setPluginStorageReloadHandler, PluginStorageObservation } from '../plugins/pluginStorageProtection'
import {deriveEffectivePresetMirrors, deriveEffectivePersonaMirrors, deriveEffectiveToggleVariables, flushEffectivePresetEdits, flushEffectivePersonaEdits, flushEffectiveToggleEdits, presetMirrorMap, getExplicitGlobalChatVariables, translateRootUnitIntents} from './effectiveIdentityState'
import {createAppearancePreset, deriveEffectiveAppearanceMirrors, flushActiveAppearancePreset, moveAppearancePreset} from '../gui/appearancePresets'
import { configurePersistentIdentityHooks } from './persistentIdentityHooks'
import { describe, expect, it, vi } from 'vitest'
import { fillRootFieldDefaults } from './database.svelte'
import { APPEARANCE_PRESET_FIELDS } from '../gui/appearancePresets'
import { canonicalValuesEqual } from './saveCoordinatorHelpers'
import { appendFileSync } from 'node:fs'
import { IDBFactory, IDBKeyRange } from 'fake-indexeddb'
import { IndexedDbPersistentDataStore } from './indexedDbPersistentDataStore'
import { fixtureDatabase } from './tests/persistentDataFixtures'
import { PersistentMutationFencedError, SaveCoordinator } from './saveCoordinator'
import { capturePersistentRoot, createPersistentDataRuntime, type PersistentDataRuntimeStateAdapter } from './persistentDataRuntime'
import { applyLwwWorkingSetUnits, captureLwwWorkingSetBaseline } from './lwwWorkingSetApply'
import { createGeneratingConversationRegistry } from './generatingConversationRegistry'
import { diffRecordCollection } from './persistentUnitCapture'
import { captureRootEntries } from './entryBaselines'
import { createConversationSummaryStubFromChat } from './conversationResidency'
import { createCatalogCharacterStub, isCatalogCharacterStub } from './workingSetCatalog'
import { createMetadataOnlySelectedConversation, isMetadataOnlySelectedConversation } from './selectedConversationLifecycle'
import type { Chat, Database, Message, character } from './database.svelte'
import type { ConversationSummary, LwwStageReceive, PersistentDataStore, PersistentRevisionLease, PersistentRoot, WorkingSetCommit } from './persistentDataStore'
import { createLeaseStub } from './persistentDataStore.testSupport'
import { projectRootSelection } from './storeSelectors'
import { planConversationInsertPages } from './conversationInsertPages'
import { PluginDeviceKeyspace } from '../plugins/pluginDeviceKeyspace'

async function harness() {
    const database = structuredClone(fixtureDatabase)
    database.modules = []
    database.personas = []
    database.botPresetsId = 0
    database.selectedPersona = 0
    const store = new IndexedDbPersistentDataStore(crypto.randomUUID(), new IDBFactory(), IDBKeyRange)
    await store.open()
    const imported = await store.replaceFromDatabase(database)
    const commit = vi.spyOn(store, 'commit')
    const coordinator = new SaveCoordinator({ store,
        captureRoot: () => capturePersistentRoot(database), capturePresets: () => database.botPresets,
        captureCharacters: () => database.characters, captureSelectedCharacter: () => database.characters[0],
        captureCharacter: (id) => database.characters.find((value) => value.chaId === id) ?? null,
        replaceDatabase: () => undefined })
    coordinator.initialize(imported.revision, { ...database, ...capturePersistentRoot(database) } as unknown as Database)
    return { database, store, commit, coordinator }
}

async function runtimeHarness(registry?: ReturnType<typeof createGeneratingConversationRegistry>, extraState?: Partial<PersistentDataRuntimeStateAdapter>, onLocalRevision?: (revision: number) => void) {
    const values = await harness()
    return initializeRuntimeHarness(values, registry, extraState, onLocalRevision)
}

async function initializeRuntimeHarness(values: Omit<Awaited<ReturnType<typeof harness>>, 'store'> & {store: PersistentDataStore}, registry?: ReturnType<typeof createGeneratingConversationRegistry>, extraState?: Partial<PersistentDataRuntimeStateAdapter>, onLocalRevision?: (revision: number) => void) {
    const {database,store} = values
    const runtime = createPersistentDataRuntime({store,state:{
        captureRoot:()=>capturePersistentRoot(database), capturePresets:()=>database.botPresets,
        captureCharacters:()=>database.characters, captureWorkingSetDatabase:()=>database,
        captureSelectedCharacter:()=>database.characters[0], captureCharacter:(id)=>database.characters.find((value)=>value.chaId===id)??null,
        getGeneratingConversations:()=>registry?.snapshot() ?? [],
        getSelectedCharacterId:()=>database.characters[0]?.chaId,replaceDatabase:()=>undefined,publishCharacter:()=>undefined,publishConversation:()=>undefined,
        ...extraState,
    },prepareDatabase:async(value)=>value,onLocalRevision})
    await runtime.initializeActiveWorkingSet(database)
    return {...values,store:store as PersistentDataStore,runtime}
}

async function identityRuntimeHarness(options: {
    appearancePresets?: Database['appearancePresets']
    afterRemoteRootChange?: (fields: ReadonlySet<string>) => void
} = {}) {
    const {database,store,commit} = await harness()
    Object.assign(database.botPresets[0],{mainPrompt:'First prompt',temperature:11})
    Object.assign(database.botPresets[1],{mainPrompt:'Second prompt',temperature:22})
    database.personas = [{id:'persona-first',name:'First persona',icon:'first.png',personaPrompt:'First persona prompt',note:'First note'},
        {id:'persona-second',name:'Second persona',icon:'second.png',personaPrompt:'Second persona prompt',note:'Second note'}]
    database.appearancePresets = options.appearancePresets ?? [
        createAppearancePreset('Alpha', { id: 'ap-alpha', theme: 'waifu', customCSS: '.alpha {}' }),
        createAppearancePreset('Beta', { id: 'ap-beta', theme: 'aurora', customCSS: '.beta {}' }),
    ]
    database.appearancePresetId = 0
    if (database.appearancePresets.length === 0) database.customCSS = '.lazy-initial {}'
    database.globalChatVariables = {toggle_mode:'explicit',other:'shared'}
    database.characters[0].chatPage = 0
    database.characters[0].chats[0].savedToggleValues = {toggle_mode:'initial bound'}
    const derive = () => {
        deriveEffectivePresetMirrors(database,(db,preset)=>{
            for (const [key,field] of Object.entries(presetMirrorMap)) {
                if (Object.hasOwn(preset,field)) (db as unknown as Record<string,unknown>)[key] = structuredClone(preset[field])
            }
        })
        deriveEffectivePersonaMirrors(database)
        deriveEffectiveToggleVariables(database,database.characters[0].chats[database.characters[0].chatPage])
        deriveEffectiveAppearanceMirrors(database)
    }
    derive()
    await store.replaceFromDatabase(database,(await store.readRoot()).revision)
    const runtime = createPersistentDataRuntime({store,state:{
        captureRoot:()=>capturePersistentRoot(database),capturePresets:()=>database.botPresets,captureCharacters:()=>database.characters,
        captureWorkingSetDatabase:()=>database,captureSelectedCharacter:()=>database.characters[0],captureCharacter:(id)=>database.characters.find((value)=>value.chaId===id)??null,
        getSelectedCharacterId:()=>database.characters[0].chaId,replaceDatabase:()=>undefined,publishCharacter:()=>undefined,publishConversation:()=>undefined,
        beforeCapture:()=>{flushEffectivePresetEdits(database);flushEffectivePersonaEdits(database);flushEffectiveToggleEdits(database);flushActiveAppearancePreset(database)},
        afterRemoteApply:derive,
        fillRootFieldDefaults:(fields)=>fillRootFieldDefaults(database,fields),
        afterRemoteRootChange:options.afterRemoteRootChange,
    },prepareDatabase:async(value)=>value})
    await runtime.initializeActiveWorkingSet(database)
    const native = store as PersistentDataStore
    const receive = async (mutations: WorkingSetCommit['unitMutations'], meanwhile?: () => void) => {
        native.lwwStageReceive = async()=>undefined
        native.lwwApplyReceive = async()=>{
            meanwhile?.()
            const result = await store.commit({expectedRevision:runtime.revision,unitMutations:mutations})
            return {...result,affectedKeys:mutations!.map((value)=>value.key),heldKeys:[],deferredKeys:[]}
        }
        native.lwwFinishReceive = async()=>undefined
        // The staged rows are not read by these stubs; a real pull always stages at least one.
        const changes = mutations!.map((value)=>({key:value.key,stamp:{physicalMs:'1',logical:'0',writerId:'remote'},value:{kind:'deleted' as const}}))
        await runtime.applyLwwReceive({bindingAuthority:'identity',requestId:crypto.randomUUID(),changes,progress:{kind:'server',cursor:'1'},admittedTimeUpperMs:'100'})
    }
    return {database,store,commit,runtime,receive}
}


type Units = NonNullable<WorkingSetCommit['unitMutations']>
const set = (key: unknown[], value: unknown) => ({ key: JSON.stringify(key), type: 'set' as const, value })
const del = (key: unknown[]) => ({ key: JSON.stringify(key), type: 'delete' as const })
const line = (value: unknown) => {
    const text = JSON.stringify(value)
    if (process.env.EXEC_OUT) appendFileSync(`${process.env.EXEC_OUT}/${process.env.ZZ ?? 'log'}-sync.txt`, text + '\n')
    console.info(text)
}
type Harness = Awaited<ReturnType<typeof identityRuntimeHarness>>
/** What differs between the page and the store, apart from fields the store never got. */
async function differences({ database, store }: Harness, absent: ReadonlySet<string>): Promise<string[]> {
    const live = capturePersistentRoot(database) as unknown as Record<string, any>, stored = (await store.readRoot()).value as unknown as Record<string, any>
    const found: string[] = []
    for (const list of ['appearancePresets', 'personas', 'modules', 'customModels']) {
        const ids = (values: any[] = []) => values.map(value => value.id)
        if (!canonicalValuesEqual(ids(live[list]), ids(stored[list]))) found.push(`${list} list live=${ids(live[list])} stored=${ids(stored[list])}`)
        for (const member of live[list] ?? []) {
            const other = (stored[list] ?? []).find((value: any) => value.id === member.id)
            if (other) for (const field of Object.keys(member)) if (!canonicalValuesEqual(member[field] ?? null, other[field] ?? null) && !absent.has(`${member.id}.${field}`)) found.push(`${list}.${member.id}.${field}`)
        }
    }
    for (const field of ['protectedPresetValues', 'explicitGlobalChatVariables', 'language', 'translator', 'personaNote', 'customModels', 'hypaV3Presets', 'appearancePresetId', 'selectedPersona', 'botPresetsId']) {
        if (!canonicalValuesEqual(live[field] ?? null, stored[field] ?? null)) found.push(`${field} live=${JSON.stringify(live[field])} stored=${JSON.stringify(stored[field])}`)
    }
    const preset = database.botPresets as any[]
    for (const value of preset) {
        const other = (await store.readPreset(value.id))?.value as any
        for (const field of ['mainPrompt', 'temperature', 'name']) if (!canonicalValuesEqual(value[field] ?? null, other?.[field] ?? null)) found.push(`botPreset.${value.id}.${field}`)
    }
    return found
}

describe('edits while a preset arrives in parts', () => {
    const gamma = () => createAppearancePreset('Gamma', { id: 'ap-gamma', customCSS: '.gamma {}', theme: 'waifu', radiusScale: 1.2 })
    const split = (missing: readonly string[]): [Units, Units] => {
        const { id, ...fields } = gamma()
        const units = Object.entries(fields).map(([field, value]) => set(['appearance-preset', id, field], value))
        return [[set(['exists', 'appearance-preset', id], true), ...units.filter(unit => !missing.includes(JSON.parse(unit.key)[2])), set(['order', 'appearancePresets'], ['ap-alpha', 'ap-beta', id])],
            units.filter(unit => missing.includes(JSON.parse(unit.key)[2]))]
    }
    const edits: Record<string, (database: Database) => void> = {
        none: () => {},
        'rename other': database => { database.appearancePresets[1].name = 'EDIT' },
        'selected look': database => { database.customCSS = '.edit {}' },
        'selected look color': database => { database.colorScheme = { ...database.colorScheme, bgcolor: '#010203' } },
        'add preset': database => { database.appearancePresets.push(createAppearancePreset('Delta', { id: 'ap-delta', customCSS: '.delta {}' })) },
        'add preset first': database => { database.appearancePresets.unshift(createAppearancePreset('Delta', { id: 'ap-delta' })); database.appearancePresetId++ },
        'delete other': database => { database.appearancePresets.splice(1, 1) },
        'reorder': database => { database.appearancePresets.reverse(); database.appearancePresetId = 1 },
        'select other': database => { flushActiveAppearancePreset(database); database.appearancePresetId = 1; deriveEffectiveAppearanceMirrors(database) },
        'persona': database => { database.username = 'EDIT NAME'; database.personas[1].note = 'EDIT NOTE' },
        'bot preset': database => { database.temperature = 77 },
        'variables': database => { database.globalChatVariables = { ...database.globalChatVariables, other: 'EDIT' } },
        'plain': database => { database.language = 'ko'; database.personaNote = !database.personaNote },
        'module': database => { database.modules.push({ id: 'mod', name: 'Module', description: '' } as any) },
    }
    it.each(Object.entries(edits))('%s', async (name, edit) => {
        const current = await identityRuntimeHarness()
        const missing = ['customCSS', 'radiusScale', 'colorScheme']
        const [first, second] = split(missing)
        await current.receive(first, () => edit(current.database))
        const shown = { css: current.database.customCSS, selected: current.database.appearancePresets[current.database.appearancePresetId]?.id }
        current.commit.mockClear()
        let saved: unknown = 'saved'
        try { await current.runtime.flushPendingDataLocally('review') } catch (error) { saved = String(error) }
        const written = current.commit.mock.calls.flatMap(([input]) => [...((input as WorkingSetCommit).unitMutations ?? []).map(unit => `${unit.type} ${unit.key}`), ...((input as WorkingSetCommit).rootMutations ?? []).map(unit => `root ${unit.key}`)])
        const between = await differences(current, new Set(missing.map(field => `ap-gamma.${field}`)))
        let after: unknown
        try { await current.receive(second); await current.runtime.flushPendingDataLocally('review'); after = await differences(current, new Set()) } catch (error) { after = String(error) }
        current.commit.mockClear()
        await current.runtime.flushPendingDataLocally('review').catch(() => undefined)
        const presets = current.database.appearancePresets.map(preset => [preset.id, preset.name, preset.customCSS, preset.radiusScale])
        line({ name, shown, saved, written, between, after, loop: current.commit.mock.calls.length, presets })
    })

    it('random', async () => {
        const seeds = Number(process.env.ZZ_SEEDS ?? 300), bad: unknown[] = []
        let resaved = 0
        for (let seed = 1; seed <= seeds; seed++) {
            let state = seed * 2654435761 >>> 0
            const random = (size: number) => { state ^= state << 13; state >>>= 0; state ^= state >>> 17; state ^= state << 5; state >>>= 0; return state % size }
            const current = await identityRuntimeHarness()
            const { database } = current
            const missing = APPEARANCE_PRESET_FIELDS.filter(() => random(4) === 0)
            const [first, second] = split(missing)
            const names = Object.keys(edits).filter(name => name !== 'none' && random(4) === 0)
            const extra: Units = []
            if (random(3) === 0) extra.push(set(['appearance-preset', 'ap-beta', 'customCSS'], '.remote-beta {}'))
            if (random(4) === 0) extra.push(set(['appearance-preset', 'ap-alpha', 'radiusScale'], 1.3))
            if (random(5) === 0) extra.push(del(['exists', 'appearance-preset', 'ap-beta']))
            if (random(4) === 0) extra.push(set(['persona', 'persona-second', 'name'], 'Remote persona'))
            if (random(4) === 0) extra.push(set(['root', 'customTextTheme'], { FontColorStandard: '#111111' }))
            if (random(4) === 0) extra.push(set(['root', 'translator'], 'remote'))
            if (random(5) === 0) extra.push(set(['root', 'appearancePresetId'], 'ap-gamma'))
            const reuse = extra.some(unit => unit.key.includes('"exists"'))
            const page = first.map(unit => unit.key.startsWith('["order"') && reuse ? set(['order', 'appearancePresets'], ['ap-alpha', 'ap-gamma']) : unit)
            const problems: string[] = []
            const step = async (what: string, run: () => Promise<unknown>) => { try { await run() } catch (error) { problems.push(`${what}: ${String(error)}`) } }
            await step('receive', () => current.receive([...extra, ...page].sort((a, b) => Number(a.key.startsWith('["order"')) - Number(b.key.startsWith('["order"'))), () => names.forEach(name => edits[name](database))))
            await step('save', () => current.runtime.flushPendingDataLocally('review'))
            problems.push(...(await differences(current, new Set(missing.map(field => `ap-gamma.${field}`)))).map(text => `1 ${text}`))
            if (second.length) await step('receive 2', () => current.receive(second))
            await step('save 2', () => current.runtime.flushPendingDataLocally('review'))
            problems.push(...(await differences(current, new Set())).map(text => `2 ${text}`))
            const arrived = database.appearancePresets.find(preset => preset.id === 'ap-gamma') as any, sent = gamma() as any
            for (const field of APPEARANCE_PRESET_FIELDS) if (arrived && !canonicalValuesEqual(arrived[field], sent[field])) problems.push(`gamma.${field}`)
            if (names.includes('rename other') && database.appearancePresets.some(preset => preset.id === 'ap-beta') && !database.appearancePresets.some(preset => preset.name === 'EDIT')) problems.push('rename gone')
            current.commit.mockClear()
            await step('save 3', () => current.runtime.flushPendingDataLocally('review'))
            if (current.commit.mock.calls.length) resaved++
            if (problems.length) bad.push({ seed, names, extra: extra.map(unit => unit.key), problems: problems.slice(0, 6) })
        }
        line({ name: 'random', seeds, bad: bad.length, resaved, kinds: Object.entries(bad.flatMap((entry: any) => entry.problems.map((text: string) => text.replace(/live=.*/, ''))).reduce((all: any, text: string) => ({ ...all, [text]: (all[text] ?? 0) + 1 }), {})), first: bad.slice(0, 12) })
    }, 1_200_000)
})
