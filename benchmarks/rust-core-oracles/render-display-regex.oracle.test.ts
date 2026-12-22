// @vitest-environment jsdom
import { readFileSync } from 'node:fs'
import { get } from 'svelte/store'
import { afterEach, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

// This oracle has no mounted UI. Application startup effects remain suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
})
// A fixed version, so the recorded results do not move with a release.
vi.mock('../../src/ts/appVersion', () => ({ appVer: '2026.1.7', appSubVer: '' }))

import { appVer, deriveEffectivePresetMirrors, normalizeDatabaseDefaults, setDatabaseLite, getCurrentChat, getCurrentCharacter, type character, type Chat, type Database, type Message } from '../../src/ts/storage/database.svelte'
import { deriveEffectivePersonaMirrors } from '../../src/ts/storage/effectiveIdentityState'
import { characterFormatUpdate } from '../../src/ts/characters'
import { CharEmotion, CurrentTriggerIdStore, DBState, selectedCharID } from '../../src/ts/stores.svelte'
import { snapshotChatScreenshotCharacter } from '../../src/ts/chatScreenshotRange'
import { getModuleAssets, getModuleLorebooks, getModuleRegexScripts, getModules, getModuleTriggers } from '../../src/ts/process/modules'
import { getPersonaPrompt, parseKeyValue } from '../../src/ts/util'
import { captureChatParserContextSeed, createChatParserContextSeed, forkChatParserContext } from '../../src/ts/chatParserContextSeed.svelte'
import { ChatParserCompleteProjectionRequiredError, createChatParserHistoryProjection } from '../../src/ts/chatParserHistoryProjection'
import { planChatParserHistory } from '../../src/ts/chatParserHistory'
import { prepareCbsHistory, type CbsHistoryReader } from '../../src/ts/prepareCbsHistory'
import { CbsHistoryDependencies } from '../../src/ts/cbsHistoryAccess'
import { createLiveChatParserIndirections, createLiveChatParserSource } from '../../src/ts/liveDisplayParserLease'
import { collectLiveChatParserUnsafeDependencies, createSelectedConversationLiveParserProjectionResolver } from '../../src/ts/selectedConversationLiveParserProjection'
import { processScriptFull, resetScriptCache, type ProcessScriptCaptureContext } from '../../src/ts/process/scripts'
import type { CbsConditions } from '../../src/ts/parser/parser.svelte'
import { sampleZone } from '../../src/ts/process/localTimeZone'
import { isTauri } from '../../src/ts/platform'
import { pluginV2 } from '../../src/ts/plugins/plugins.svelte'
import { installDisplayRecovery } from '../../src/ts/displayRecovery.svelte'
import { updateStartupExclusions } from '../../src/ts/storage/deviceSettings'
import type { RecoveryExclusion } from '../../src/ts/storage/startupExclusions'
import type { SelectedConversationTarget } from '../../src/ts/storage/activeWorkingSet.svelte'

type RecordValue = Record<string, unknown>
type DisplayCase = OracleCase & {
    index: number
    text: string
    root?: RecordValue; preset?: RecordValue; character?: RecordValue; conversation?: RecordValue; messages?: Message[]
    transient?: RecordValue
    startupExclusions?: RecoveryExclusion[]
    recovery?: boolean
    plugins?: number
    pluginError?: string
    lua?: { value?: string; append?: string; setChat?: [number, string]; setVar?: [string, string] }
    repeat?: boolean
    live?: boolean
    previousTriggerId?: string
    random?: number[]
}
type Callback = { kind: 'lua' | 'plugin'; index: number; data: string; reply?: string; error?: string }
const tape = vi.hoisted(() => ({ entry: null as DisplayCase | null, calls: [] as Callback[] }))

// The host tape stands in for the Lua listeners only. The display trigger runs in processScriptFull.
vi.mock('../../src/ts/process/scriptings', async (original) => {
    const actual = await original<typeof import('../../src/ts/process/scriptings')>()
    const runLuaEditTrigger: typeof actual.runLuaEditTrigger = async (char, mode, content, meta, ...rest) => {
        if (!tape.entry || mode !== 'editdisplay' || typeof content !== 'string' ||
            ![...(char.triggerscript ?? []), ...getModuleTriggers()].some(trigger => trigger?.effect?.[0]?.type === 'triggerlua')) {
            return actual.runLuaEditTrigger(char, mode, content, meta, ...rest)
        }
        const lua = tape.entry.lua
        const chat = getCurrentChat()
        if (lua?.setChat) chat.message[lua.setChat[0]].data = lua.setChat[1]
        if (lua?.append) chat.message.push({ role: 'char', data: lua.append, chatId: 'added' })
        if (lua?.setVar) (chat.scriptstate ??= {})['$' + lua.setVar[0]] = lua.setVar[1]
        const reply = lua?.value ?? content
        tape.calls.push({ kind: 'lua', index: (meta as { index: number }).index, data: content, reply })
        return reply as typeof content
    }
    return { ...actual, runLuaEditTrigger }
})

type Base = { root: RecordValue; preset: RecordValue; character: RecordValue; conversation: RecordValue; messages: Message[] }
type Defaults = { now: number; timeZone: string; viewport: [number, number] }

// The recorded hosts hold recent offsets only, so cases can read times outside them.
const recentZone = (now: number) => sampleZone(Date.UTC(new Date(now).getUTCFullYear() - 2, 11, 1), now + 30 * 86_400_000, 3_600_000)
type Current = { character: character; conversation: Chat }

const set = readOracleCases<DisplayCase>('render', 'display-regex')
const file = JSON.parse(readFileSync(set.casesPath, 'utf8')) as { base: Base; defaults: Defaults }
const tsSources = [
    'src/lib/ChatScreens/DefaultChatScreen.svelte', 'src/lib/ChatScreens/ChatBody.svelte', 'src/ts/chatScreenshotRange.ts',
    'src/ts/chatParserContextSeed.svelte.ts', 'src/ts/chatParserHistoryProjection.ts', 'src/ts/chatParserHistory.ts',
    'src/ts/prepareCbsHistory.ts', 'src/ts/selectedConversationLiveParserProjection.ts', 'src/ts/process/scripts.ts',
    'src/ts/process/regexExecutionPlan.ts', 'src/ts/process/regexExecutor.ts', 'src/ts/process/modules.ts',
    'src/ts/process/triggers.ts', 'src/ts/displayRecovery.svelte.ts', 'src/ts/parser/parser.svelte.ts', 'src/ts/cbs.ts',
]

// The records a case stores: the base with the case's fields over each record, and its text in place of the row's or
// the selected greeting's. A transient reply is not stored.
function databaseFor(entry: DisplayCase): Database {
    const conversation: RecordValue & { message: Message[] } = {
        ...file.base.conversation, ...entry.conversation, message: structuredClone(entry.messages ?? file.base.messages),
    }
    const character = { ...file.base.character, ...entry.character, chats: [conversation] } as RecordValue
    const greeting = (conversation.fmIndex as number | undefined) ?? -1
    if (entry.transient) { /* the row is the live reply */ }
    else if (entry.index >= 0) conversation.message[entry.index].data = entry.text
    else if (greeting === -1) character.firstMessage = entry.text
    else character.alternateGreetings = Object.assign([...(character.alternateGreetings as string[])], { [greeting]: entry.text })
    return structuredClone({ ...file.base.root, ...entry.root, botPresets: [{ ...file.base.preset, ...entry.preset }],
        characters: [character] }) as unknown as Database
}

// The database once loaded, as the prompt oracle prepares it.
function prepared(database: Database) {
    const result = normalizeDatabaseDefaults(database)
    characterFormatUpdate(result.characters[0])
    result.characters[0].creation_date = 1767225600000
    result.characters[0].lastInteraction = 1767225600000
    deriveEffectivePresetMirrors(result)
    deriveEffectivePersonaMirrors(result)
    return result
}

// `Date.now()`, the zone of `Date` and `Intl`, and `Math.random()`: the tape throws once spent, so a draw the case
// does not expect fails it.
function pinEnvironment(entry: DisplayCase) {
    const zone = process.env.TZ
    process.env.TZ = file.defaults.timeZone
    vi.useFakeTimers({ toFake: ['Date'], now: file.defaults.now })
    const tape = [...(entry.random ?? [])]
    const draws = { count: 0 }
    vi.spyOn(Math, 'random').mockImplementation(() => {
        const value = tape.shift()
        if (value === undefined) throw new Error(`${entry.id}: random tape spent`)
        draws.count++
        return value
    })
    const [width, height] = file.defaults.viewport
    const sizes = { innerWidth: Object.getOwnPropertyDescriptor(window, 'innerWidth'), innerHeight: Object.getOwnPropertyDescriptor(window, 'innerHeight') }
    Object.defineProperty(window, 'innerWidth', { value: width, configurable: true })
    Object.defineProperty(window, 'innerHeight', { value: height, configurable: true })
    return {
        draws,
        restore() {
            vi.useRealTimers()
            if (zone === undefined) delete process.env.TZ
            else process.env.TZ = zone
            for (const [name, descriptor] of Object.entries(sizes)) {
                if (descriptor) Object.defineProperty(window, name, descriptor)
                else delete (window as unknown as RecordValue)[name]
            }
        },
    }
}

afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
})

// `captureVariables`, `createCaptureParserContext`, `createBoundedLiveParserContext` and the `currentUsername` they read
// in src/lib/ChatScreens/DefaultChatScreen.svelte, over the loaded database.
function currentUsername() {
    const bound = DBState.db.characters[0]?.chats?.[DBState.db.characters[0].chatPage]?.bindedPersona
    const persona = bound ? DBState.db.personas.find((entry) => entry.id === bound) : undefined
    return persona ? persona.name : DBState.db.username
}
function captureVariables(source: character, chat: Chat) {
    const variables = Object.fromEntries([
        ...parseKeyValue(DBState.db.templateDefaultVariables ?? ''),
        ...parseKeyValue(source.defaultVariables ?? ''),
    ])
    for (const [key, value] of Object.entries(chat.scriptstate ?? {})) {
        variables[key.replace(/^\$/, '')] = String(value)
    }
    return variables
}
function createCaptureParserContext(source: character, chat: Chat) {
    const character = snapshotChatScreenshotCharacter(source, chat, DBState.db.authorNotePresets)
    const db = DBState.db
    const database = {
        characters: [character], mainPrompt: db.mainPrompt, jailbreak: db.jailbreak, globalNote: db.globalNote,
        jailbreakToggle: db.jailbreakToggle, maxContext: db.maxContext, aiModel: db.aiModel, subModel: db.subModel,
        language: db.language, promptTemplate: db.promptTemplate, templateDefaultVariables: db.templateDefaultVariables,
        translatorType: db.translatorType, translator: db.translator, translatorInputLanguage: db.translatorInputLanguage,
        translatorPrompt: db.translatorPrompt, translatorMaxResponse: db.translatorMaxResponse, translatorPresets: db.translatorPresets,
        translatorPresetId: db.translatorPresetId, htmlTranslation: db.htmlTranslation, combineTranslation: db.combineTranslation,
        playMessageOnTranslateEnd: db.playMessageOnTranslateEnd, useExperimentalGoogleTranslator: db.useExperimentalGoogleTranslator,
        noWaitForTranslate: db.noWaitForTranslate, deeplOptions: db.deeplOptions, deeplXOptions: db.deeplXOptions,
    } as Database
    const globalChatVariables = { ...(db.globalChatVariables ?? {}) }
    for (const [key, value] of Object.entries(chat.GLGlobalVariables ?? {})) {
        if (value && value !== 'null') globalChatVariables[key] = value
    }
    return {
        database, character, userName: currentUsername(), personaPrompt: getPersonaPrompt(), modules: getModules(),
        moduleLorebooks: getModuleLorebooks(), selectedCharID: 0, chatVariables: captureVariables(source, chat), globalChatVariables,
        currentTime: Date.now(),
    }
}
function createBoundedLiveParserContext(current: Current): ProcessScriptCaptureContext {
    return {
        presetRegex: DBState.db.presetRegex ?? [], moduleRegexScripts: getModuleRegexScripts(), moduleAssets: getModuleAssets(),
        dynamicAssets: DBState.db.dynamicAssets, dynamicAssetsEditDisplay: DBState.db.dynamicAssetsEditDisplay,
        parserContext: createCaptureParserContext(current.character, current.conversation),
    } as ProcessScriptCaptureContext
}

// The `unsafeDependencies` of the chat screen's resolver.
function unsafeDependencies(current: Current) {
    return collectLiveChatParserUnsafeDependencies({
        triggers: [...(current.character.triggerscript ?? []), ...getModuleTriggers()],
        pluginV2EditDisplay: pluginV2.editdisplay.size > 0,
        regexScripts: [...(DBState.db.presetRegex ?? []), ...(current.character.customscript ?? []), ...getModuleRegexScripts()],
    })
}

type Projection = { chatID: number; projectedChatID: number; messages: readonly Message[]; context: ProcessScriptCaptureContext }

// The bounded projection the chat screen's resolver builds for a stored row (`resolve`) or the greeting
// (`acquireConversationStart`), with the context seed it passes.
async function project(entry: DisplayCase, seed: ProcessScriptCaptureContext, current: Current): Promise<Projection> {
    const messages = current.conversation.message
    const reader: CbsHistoryReader = {
        revision: 1,
        readResidentMessage: (index) => messages[index],
        readConversationWindow: async () => { throw new Error('every row is resident') },
    }
    const parserSource = createLiveChatParserSource(DBState.db, current.character, getModuleRegexScripts())
    const indirections = createLiveChatParserIndirections(DBState.db, current.character, current.conversation, getPersonaPrompt())
    const identity = { characterId: current.character.chaId, conversationId: current.conversation.id, totalMessages: messages.length }
    if (entry.index >= 0) {
        const projection = await createChatParserHistoryProjection({
            ...identity, revision: 1, currentAbsoluteIndex: entry.index, maxProjectionMessages: 256, parserSource,
            parserIndirections: indirections, unsafeDependencies: unsafeDependencies(current), contextSeed: captureChatParserContextSeed(seed), reader,
        })
        if (projection.kind !== 'bounded') throw new Error('no complete projection is offered')
        return projection
    }
    const plan = planChatParserHistory({ source: [entry.text, parserSource], indirections, unsafeDependencies: unsafeDependencies(current) })
    if (plan.requiresFullHistory) throw new ChatParserCompleteProjectionRequiredError(plan.reasons)
    const context = forkChatParserContext(captureChatParserContextSeed(seed))
    const dependencies = new CbsHistoryDependencies()
    context.parserContext.historyAccess = await prepareCbsHistory({ ...identity, dependencies, chatID: -1, plan, reader })
    context.parserContext.prepareHistory = async (text, chatID, complete) => prepareCbsHistory({
        ...identity, dependencies, chatID, reader,
        plan: planChatParserHistory({ source: text, indirections, unsafeDependencies: complete ? ['regex-reparse'] : [] }),
    })
    return { chatID: -1, projectedChatID: -1, messages: [], context }
}

// `resolveTransientTail` of the chat screen's resolver over a runtime whose stored rows are all resident.
async function projectTransient(entry: DisplayCase, current: Current): Promise<Projection> {
    const target = { characterId: current.character.chaId, conversationId: current.conversation.id, storeRevision: 1,
        navigationGeneration: 1 } as unknown as SelectedConversationTarget
    const runtime = {
        store: { readConversationWindow: async () => { throw new Error('every row is resident') } },
        captureSelectedConversationTarget: () => target,
        captureSelectedConversationAuthority: () => null,
        acquireCompleteConversation: async () => { throw new Error('no complete conversation is offered') },
    }
    const resolver = createSelectedConversationLiveParserProjectionResolver({
        runtime: runtime as unknown as Parameters<typeof createSelectedConversationLiveParserProjectionResolver>[0]['runtime'],
        maxProjectionMessages: 256,
        captureCurrent: () => current,
        createBoundedContextSeed: () => captureChatParserContextSeed(createChatParserContextSeed(createBoundedLiveParserContext(current))),
        createCompleteContext: () => { throw new Error('no complete context is offered') },
        parserSource: () => createLiveChatParserSource(DBState.db, current.character, getModuleRegexScripts()),
        parserIndirections: () => createLiveChatParserIndirections(DBState.db, current.character, current.conversation, getPersonaPrompt()),
        unsafeDependencies: () => unsafeDependencies(current),
    })
    const message = { ...entry.transient, data: entry.text } as unknown as Message
    return resolver.resolveTransientTail!({ message, storedTotalMessages: current.conversation.message.length,
        signal: new AbortController().signal, onStale: () => { throw new Error(`${entry.id}: stale`) } })
}

// A display recovery record that marks the case's conversation.
function markRecovery() {
    const record = JSON.stringify({ marked: [{ characterId: 'character', conversationId: 'conversation' }] })
    return installDisplayRecovery({ getItem: () => record, setItem() {}, removeItem() {}, flush: async () => {}, settled: async () => {} })
}

// Complete history and unprojected rows run without a capture context.
async function liveDisplay(entry: DisplayCase, dependencies: string[], reasons: string[]) {
    const character = getCurrentCharacter()
    const chat = getCurrentChat()
    const role = entry.index < 0 ? 'char' : chat.message[entry.index].role
    const conditions = { firstmsg: entry.index < 0, chatRole: role }
    const runs = []
    for (let i = 0; i < (entry.repeat ? 2 : 1); i++) {
        const outcome = await processScriptFull(character, entry.text, 'editdisplay', entry.index, conditions)
            .catch((error: unknown) => {
                if (!entry.pluginError || !(error instanceof Error) || error.message !== entry.pluginError) throw error
                return { error: error.message }
            })
        runs.push({ ...outcome, calls: tape.calls.splice(0), messages: chat.message.map(row => row.data),
            mood: chat.scriptstate?.$mood ?? null, triggerId: get(CurrentTriggerIdStore),
            emotions: (get(CharEmotion)[character.chaId] ?? []).map(([name, image]) => [name, image]) })
    }
    return { kind: 'complete', dependencies, reasons, runs }
}

async function display(entry: DisplayCase) {
    const db = prepared(databaseFor(entry))
    setDatabaseLite(db)
    selectedCharID.set(0)
    const current = { character: db.characters[0], conversation: db.characters[0].chats[0] }
    const dependencies = unsafeDependencies(current)
    if (entry.live) return liveDisplay(entry, dependencies, [])
    const seed = createChatParserContextSeed(createBoundedLiveParserContext(current))
    let projection: Projection
    try {
        projection = entry.transient ? await projectTransient(entry, current) : await project(entry, seed, current)
    } catch (error) {
        if (error instanceof ChatParserCompleteProjectionRequiredError) return liveDisplay(entry, dependencies, [...error.reasons])
        throw error
    }
    const parser = projection.context.parserContext
    const scriptContext = { ...projection.context, parserContext: { ...parser, chara: parser.character } }
    const chatID = projection.chatID
    const role = entry.transient ? entry.transient.role as string : entry.index >= 0 ? current.conversation.message[entry.index].role : 'char'
    const cbsConditions: CbsConditions = chatID >= 0 ? { firstmsg: false, chatRole: role } : { firstmsg: true, chatRole: 'char' }
    const currentTime = parser.currentTime!
    const host = {
        viewportWidth: window.innerWidth, viewportHeight: window.innerHeight, browserLanguage: navigator.language, appVersion: appVer,
        tauri: isTauri, currentTime, timeZone: recentZone(currentTime),
    }
    const result = {
        kind: 'bounded', dependencies,
        projection: { chatID, projectedChatID: projection.projectedChatID, historyOffset: parser.historyOffset ?? null,
            messages: projection.messages.length },
        host,
    }
    let main: string
    try {
        main = (await processScriptFull(parser.character, entry.text, 'editdisplay', chatID, cbsConditions, {
            captureContext: scriptContext, cache: 'bypass', projectedChatID: projection.projectedChatID,
        })).data
    } catch (error) {
        return { ...result, error: String(error) }
    }
    const emotions = (get(CharEmotion)[parser.character.chaId] ?? []).map(([name, image]) => [name, image])
    // The reply row the projection's history reads after the pass, and the same row through the forked context's
    // character, which is where an `@@inject` writes.
    const transient = entry.transient ? projection.messages[projection.projectedChatID]?.data ?? null : null
    const injected = entry.transient
        ? parser.character.chats[parser.character.chatPage].message[projection.projectedChatID]?.data ?? null
        : null
    return { ...result, main, emotions, transient, injected }
}

it('records the editdisplay script pass of the chat screen display', async () => {
    expect(set.cases.length).toBeGreaterThanOrEqual(80)
    vi.spyOn(console, 'log').mockImplementation(() => {})
    const previous = DBState.db
    const previousTriggerId = get(CurrentTriggerIdStore)
    const results: unknown[] = []
    try {
        for (const entry of set.cases) {
            const environment = pinEnvironment(entry)
            // A rule that fails logs and keeps its input.
            vi.spyOn(console, 'error').mockImplementation(() => {})
            resetScriptCache()
            CurrentTriggerIdStore.set(entry.previousTriggerId ?? null)
            tape.entry = entry
            CharEmotion.set({})
            updateStartupExclusions(entry.startupExclusions ?? [])
            if (entry.recovery) await markRecovery()
            const hooks = Array.from({ length: entry.plugins ?? 0 }, (_, index) => async (data: string) => {
                if (entry.pluginError) {
                    tape.calls.push({ kind: 'plugin', index, data, error: entry.pluginError })
                    throw new Error(entry.pluginError)
                }
                const reply = data + '|plugin' + index
                tape.calls.push({ kind: 'plugin', index, data, reply })
                return reply
            })
            for (const hook of hooks) pluginV2.editdisplay.add(hook)
            try {
                const result = await display(entry)
                results.push({ ...result, draws: environment.draws.count })
            } finally {
                tape.entry = null
                for (const hook of hooks) pluginV2.editdisplay.delete(hook)
                await installDisplayRecovery(null)
                updateStartupExclusions([])
                environment.restore()
                vi.restoreAllMocks()
                vi.spyOn(console, 'log').mockImplementation(() => {})
            }
        }
    } finally {
        resetScriptCache()
        CurrentTriggerIdStore.set(previousTriggerId)
        setDatabaseLite(previous)
        selectedCharID.set(0)
    }
    expect(settleOracle(set, results, { generator: import.meta.url, tsSources })).toMatch(/written|matched/)
}, 120_000)
