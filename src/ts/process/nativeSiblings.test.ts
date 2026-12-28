import 'fake-indexeddb/auto'
import { expect, it, vi } from 'vitest'

vi.mock('localforage', async () => (await import('../plugins/localforage.testSupport')).localforageModule(new Map()))
// There is no mounted app to run the startup effects.
vi.mock('svelte/internal/client', async original => ({
    ...await original<typeof import('svelte/internal/client')>(), effect_root: () => () => {},
}))

import type { NativeDisplayRunner } from '../parser/nativeDisplayRender'
import { setDatabaseLite, type Database } from '../storage/database.svelte'
import * as engineLorebook from './lorebook.svelte'
import * as nativeLorebook from './lorebook.svelte.native'
import * as engineMemory from './memory/hypav3'
import * as nativeMemory from './memory/hypav3.native'
import { selectRequestModel as engineModel } from './request/request'
import { selectRequestModel as nativeModel } from './request/request.native'
import { DisplayReadRecord } from './scriptVariableReads'
import { processScriptFull } from './scripts.native'
import * as engineTriggers from './triggers'
import * as nativeTriggers from './triggers.native'

it('lists the trigger effects the web build lists', () => {
    expect(nativeTriggers.displayAllowList).toEqual(engineTriggers.displayAllowList)
    expect(nativeTriggers.requestAllowList).toEqual(engineTriggers.requestAllowList)
})

it('creates the HypaV3 presets the web build creates', () => {
    const imported = { memoryTokensRatio: 0.5, summarizationPrompt: 3, unknown: true }
    expect(nativeMemory.createHypaV3Preset('Synthetic', imported)).toEqual(engineMemory.createHypaV3Preset('Synthetic', imported))
    expect(nativeMemory.createHypaV3Preset()).toEqual(engineMemory.createHypaV3Preset())
})

it.each([
    ['risu', { type: 'risu', data: [{ key: 'lake', comment: 'Lake', content: 'cold', mode: 'normal', insertorder: 100, alwaysActive: false, secondkey: '', selective: false }] }],
    ['external', { entries: {
        0: { key: ['lake', 'water'], keysecondary: ['ice'], comment: 'Lake', content: 'cold', order: 7, selective: true, constant: false },
        1: { keys: ['hill'], secondary_keys: [], name: 'Hill', entry: 'high', priority: 3, constant: true },
    } }],
])('reads the entries of a %s lorebook file as the web build does', (_format, file) => {
    const entries = nativeLorebook.lorebookFileEntries(file)
    expect(entries).toEqual(engineLorebook.lorebookFileEntries(file))
    expect(entries).not.toHaveLength(0)
})

it('sends each kind of request to the model the web build picks', () => {
    setDatabaseLite({
        aiModel: 'main', subModel: 'sub', seperateModelsForAxModels: true, seperateModels: { memory: 'memory-model' },
    } as unknown as Database)
    for (const mode of ['model', 'memory', 'emotion', 'translate'] as const) expect(nativeModel(mode)).toBe(engineModel(mode))
    expect(nativeModel('memory', 'fixed')).toBe('fixed')
})

it('runs the display scripts of a message in the app core and no others', async () => {
    const character = { type: 'simple' as const, chaId: 'character', customscript: [] }
    const asked: unknown[] = []
    const nativeDisplay: NativeDisplayRunner = Object.assign(async (input: Parameters<NativeDisplayRunner>[0]) => {
        asked.push(input)
        return { text: 'shown', edits: [], emotions: [['happy', 'happy.png']] as [string, string][], reads: ['mood'], untracked: false }
    }, { characterId: 'character', conversationId: 'chat', index: 0, message: undefined, history: { pass: 'detached' as const, capture: () => null, settle: async () => null } })
    const variableReads = new DisplayReadRecord()
    expect(await processScriptFull(character, 'text', 'editdisplay', 0, {}, { nativeDisplay, variableReads })).toEqual({ data: 'shown', emoChanged: true })
    expect(asked).toMatchObject([{ live: false, requestedAt: expect.any(Number) }])
    expect([...variableReads.keys]).toEqual(['mood'])
    // A text that belongs to no message keeps showing, without its display scripts.
    expect(await processScriptFull(character, 'text', 'editdisplay')).toEqual({ data: 'text', emoChanged: false })
    await expect(processScriptFull(character, 'text', 'editprocess')).rejects.toThrow()
})
