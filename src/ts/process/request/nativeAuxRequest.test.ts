import 'fake-indexeddb/auto'
import { afterAll, afterEach, beforeEach, expect, it, vi } from 'vitest'

const runtime = vi.hoisted(() => ({ tauri: false }))
vi.mock('../../platform', async () => (await import('../../platform.testSupport')).platformModule(() => (
    runtime.tauri ? { runtime: 'tauri', os: 'windows' } : { runtime: 'web', os: 'windows' }
)))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), ...(await import('../../globalApi.testSupport')).tauriCoreModule(),
}))
// There is no mounted app to run the startup effects.
vi.mock('svelte/internal/client', async original => ({
    ...await original<typeof import('svelte/internal/client')>(), effect_root: () => () => {},
}))

import { invoke } from '@tauri-apps/api/core'
import { tick } from 'svelte'
import { language } from 'src/lang'
import { getCurrentCharacter, getDatabase, setDatabaseLite, type Database } from '../../storage/database.svelte'
import { loadDeviceSettings, updateNativeOllamaGeneration } from '../../storage/deviceSettings'
import { selectedCharID } from '../../stores.svelte'
import { stableDiff } from '../stableDiff'
import { requestChatData } from './request'

const input = () => ({ nativeAux: true, formated: [{ role: 'user' as const, content: 'sky' }], bias: {} })
const success = { type: 'success', result: 'native reply', model: 'synthetic' }
const aborted = { type: 'fail', result: 'Aborted' }

function bridge(reply: (request: Record<string, any>) => unknown, onCancel?: (id: string) => void) {
    vi.mocked(invoke).mockImplementation((async (command: string, args?: Record<string, any>) => {
        switch (command) {
            case 'native_asset_bytes_probe': return false
            case 'native_generation_host_init': return
            case 'pds_read_revision': return 42
            case 'native_generation_aux_request': return reply(args!.request)
            case 'native_generation_aux_cancel': return onCancel?.(args!.requestId)
            case 'native_mcp_order': return []
            case 'native_image_start': return { done: { outcome: { returned: args!.request.prompt }, alerts: [], emotion: null } }
            default: throw new Error('Unexpected command ' + command)
        }
    }) as typeof invoke)
}

vi.stubGlobal('__TAURI_INTERNALS__', { transformCallback: () => 1 })
afterAll(() => { vi.unstubAllGlobals() })

beforeEach(() => {
    vi.mocked(invoke).mockClear()
    runtime.tauri = true
    const markers = new Map<string, string>()
    loadDeviceSettings({
        getItem: key => markers.get(key) ?? null, setItem: (key, value) => { markers.set(key, value) },
        removeItem: key => { markers.delete(key) }, flush: async () => {},
    })
    updateNativeOllamaGeneration(true)
    setDatabaseLite({
        aiModel: 'echo_model', subModel: 'echo_model', echoMessage: 'local reply', requestRetrys: 0,
        botPresets: [{ id: 'preset' }], botPresetsId: 0, sdProvider: 'stability', stabilityKey: 'secret',
        characters: [{ chaId: 'character', chatPage: 0, chats: [{ id: 'chat' }], triggerscript: [],
            newGenData: { instructions: 'draw', prompt: 'scene {{slot}}', negative: 'fog' } }],
    } as unknown as Database)
    selectedCharID.set(0)
    bridge(() => success)
})

afterEach(() => {
    selectedCharID.set(-1)
    runtime.tauri = false
    vi.restoreAllMocks()
})

it.each(['default', 'web', 'disabled', 'isolated surrogate'])('keeps %s requests on the TypeScript loop', async route => {
    const arg = input()
    if (route === 'default') delete arg.nativeAux
    if (route === 'web') runtime.tauri = false
    if (route === 'disabled') updateNativeOllamaGeneration(false)
    if (route === 'isolated surrogate') arg.formated[0].content = '\uD800'
    await expect(requestChatData(arg, 'submodel')).resolves.toMatchObject({ type: 'success', result: 'local reply' })
    expect(vi.mocked(invoke).mock.calls.map(([command]) => command)).not.toContain('native_generation_aux_request')
})

it('runs the TypeScript loop after a static native refusal', async () => {
    bridge(() => ({ unsupported: 'model' }))
    await expect(requestChatData(input(), 'submodel')).resolves.toMatchObject({ type: 'success', result: 'local reply' })
    expect(invoke).toHaveBeenCalledWith('native_generation_aux_request', expect.anything())
})

it('uses the selected revision and host for an image prompt before native image generation', async () => {
    let request
    bridge(value => {
        request = JSON.parse(JSON.stringify(value))
        return { type: 'success', result: '<Thoughts>hidden</Thoughts> clouds' }
    })
    await expect(stableDiff(getCurrentCharacter(), 'sky')).resolves.toBe('scene clouds')
    expect(request).toEqual({
        requestId: expect.any(String), expectedRevision: 42, mode: 'submodel',
        characterId: 'character', conversationId: 'chat', effectivePresetId: 'preset',
        messages: [{ role: 'system', content: 'draw' }, { role: 'user', content: 'Chat:\nsky' }],
        options: { temperature: 0.2, maxTokens: 300, bias: {}, useStreaming: false, noMultiGen: true, hasTools: false, hasSchema: false, hasCurrentChar: true, banCharacterset: [] },
        host: expect.objectContaining({ httpErrorPrefix: language.errors.httpError, plugins: expect.objectContaining({ replacerBeforeRequest: 0 }) }),
    })
})

it.each([
    success,
    { type: 'success', result: '' },
    { type: 'fail', result: 'server', failByServerError: true },
    { type: 'fail', result: 'invalid', noRetry: true, model: 'fallback' },
])('preserves the buffered $type response "$result"', async response => {
    bridge(() => response)
    await expect(requestChatData(input(), 'submodel')).resolves.toStrictEqual(response)
})

it('rethrows missing separate parameters and never replays a rejected command', async () => {
    const message = 'No seperate parameters found for model synthetic in model mode submodel'
    bridge(() => ({ type: 'fail', result: message, thrown: true }))
    await expect(requestChatData(input(), 'submodel')).rejects.toThrow(message)
    bridge(() => Promise.reject(new Error('lost reply')))
    await expect(requestChatData(input(), 'submodel')).rejects.toThrow('lost reply')
})

it('returns Aborted without dispatch for an already cancelled request', async () => {
    await expect(requestChatData(input(), 'submodel', AbortSignal.abort())).resolves.toEqual(aborted)
    expect(vi.mocked(invoke).mock.calls.map(([command]) => command)).not.toContain('native_generation_aux_request')
})

it.each(['remove', 'add'])('stops native retries when the live character set rules change (%s)', async action => {
    const db = getDatabase()
    db.banCharacterset = ['Hangul']
    let captured: string[]
    let cancelled: string
    bridge(async request => {
        captured = request.options.banCharacterset
        if (action === 'remove') db.banCharacterset = []
        else db.banCharacterset.push('Latin')
        await tick()
        return success
    }, id => { cancelled = id })
    await expect(requestChatData(input(), 'submodel')).resolves.toEqual(aborted)
    expect(captured).toEqual(['Hangul'])
    expect(cancelled).toEqual(expect.any(String))
})

it.each(['abort', 'pagehide'])('cancels the matching native request on %s and ignores its late answer', async reason => {
    const controller = new AbortController()
    let sent: string
    let cancelled: string
    bridge(request => {
        sent = request.requestId
        if (reason === 'abort') controller.abort()
        else window.dispatchEvent(new Event('pagehide'))
        return success
    }, id => { cancelled = id })
    await expect(requestChatData(input(), 'submodel', controller.signal)).resolves.toEqual(aborted)
    expect(sent).toEqual(expect.any(String))
    expect(cancelled).toBe(sent)
})
