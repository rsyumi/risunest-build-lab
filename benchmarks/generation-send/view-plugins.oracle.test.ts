import 'fake-indexeddb/auto'
import { get } from 'svelte/store'
import { afterAll, expect, it, vi } from 'vitest'
import { CharEmotion } from '../../src/ts/stores.svelte'
import { sendChat } from '../../src/ts/process/index.svelte'
import { reserveGeneration } from '../../src/ts/process/generationState'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { testNetwork } from '../../tests/support/testNetwork'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import { luaAssetResponse } from './happyDomLuaRuntime'
import {
    compactRoots, databaseFor, installCase, observeAlerts, readBase, storedConversation, storedRecords, tsSources, type Overrides,
} from './openaiOracleSupport'
import { recordSubrequestPlugin, unloadSyntheticPlugin, type SubrequestPlugin } from './pluginOracleSupport'

const startup = vi.hoisted(() => ({ roots: [] as (() => void)[], ready: false, dispose: [] as (() => void)[] }))
vi.mock('svelte/internal/client', async original => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (fn: () => void) => {
        if (startup.ready) return actual.effect_root(fn)
        let dispose: (() => void) | undefined
        startup.roots.push(() => { dispose = actual.effect_root(fn); startup.dispose.push(dispose) })
        return () => dispose?.()
    } }
})

vi.mock('../../src/ts/process/luaRuntime', async original => (await import('./happyDomLuaRuntime')).luaRuntimeWithNodeLoader(original))

// The nested request that the plugin or a request trigger takes part in. It follows the stored reply, or precedes a
// Continue as the model call of a start trigger. The triggers of the case itself make the request of `trigger`. A single
// emotion needs no shuffle.
type Entry = Overrides & {
    id: string
    view: 'emotion' | 'image' | 'igp' | 'continue' | 'trigger'
    plugin?: SubrequestPlugin
    emotion?: string
    answer?: string
}
const set = readOracleCases<Entry>('emotion', 'plugins')
const base = readBase(set)
const completions = 'https://api.openai.com/v1/chat/completions'
const viewModel = 'https://synthetic-view.invalid/v1/chat/completions'
const webui = 'https://synthetic-webui.invalid/sdapi/v1/txt2img'
const reply = 'The tide is low.'
const views = {
    emotion: (entry: Entry) => ({ character: { viewScreen: 'emotion', emotionImages: [[entry.emotion, 'assets/view.png']] } }),
    image: () => ({
        root: { sdProvider: 'webui', webUiUrl: new URL(webui).origin },
        character: { viewScreen: 'imggen', newGenData: { instructions: 'Describe this scene.', prompt: 'draw {{slot}}', negative: 'blur' } },
    }),
    igp: () => ({ root: { igpPrompt: '<|im_start|>system<|im_sep|>Describe {{char}}.<|im_end|><|im_start|>user\nReply: {{lastmessage}}<|im_end|>' } }),
    continue: () => ({ character: { lowLevelAccess: true, triggerscript: [{ comment: '', type: 'start', conditions: [], effect: [
        { type: 'v2RunLLM', model: 'submodel', value: 'Describe the tide.', valueType: 'value', outputVar: 'tide', indent: 0 },
    ] }] } }),
    trigger: () => ({}),
}

afterAll(() => {
    CharEmotion.set({})
    for (const dispose of startup.dispose.splice(0)) dispose()
})

async function capture(entry: Entry) {
    const { id, view, plugin, answer } = entry
    const patch: Overrides = views[view](entry)
    const database = databaseFor(base, {
        ...entry, root: { ...patch.root, ...entry.root }, character: { ...patch.character, ...entry.character },
    })
    const runtime = await installCase(database, id, () => {
        startup.ready = true
        for (const activate of startup.roots.splice(0)) activate()
    })
    const records = await storedRecords()
    const before = (await storedConversation()).message
    CharEmotion.set({})
    resetScriptCache()
    const pluginTape = plugin && await recordSubrequestPlugin(plugin)

    const requests: { url: string; body: unknown }[] = []
    const alerts = observeAlerts()
    let storedBefore: string | undefined
    const transport = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const asset = luaAssetResponse(input as RequestInfo)
        if (asset) return asset
        const url = new URL(typeof input === 'string' ? input : input instanceof URL ? input.href : input.url).href
        const body = init?.body
        if (![completions, viewModel, webui].includes(url) || init?.method !== 'POST'
            || !(typeof body === 'string' || ArrayBuffer.isView(body))) {
            // The Lua runtime reads its module from disk once this fetch fails.
            if (!url.endsWith('glue.wasm')) testNetwork.check(input)
            throw new Error('Unexpected view fixture request')
        }
        requests.push({ url, body: JSON.parse(typeof body === 'string' ? body : new TextDecoder().decode(body)) })
        if (url === webui) return Response.json({ images: ['c3ludGhldGlj'] })
        if (url === viewModel) storedBefore = (await storedConversation()).message.at(-1)?.data
        const content = url === completions ? reply : answer
        return Response.json({ choices: [{ index: 0, message: { role: 'assistant', content }, finish_reason: 'stop' }] })
    })
    try {
        let sent: boolean | undefined
        let thrown: string | undefined
        // Like the chat screen, release the caller's reservation even when sendChat rejects.
        const controller = new AbortController()
        const reservation = reserveGeneration(() => controller.abort())!
        const continuing = view === 'continue'
        try { sent = await sendChat({ signal: controller.signal, historyLimit: false, ...(continuing && { continue: true }) }, reservation) }
        catch (error) { thrown = error instanceof Error ? error.message : String(error) }
        finally { reservation.release() }
        await alerts.drain()
        await runtime.flushPendingDataLocally(id)
        const { message: rows, scriptstate } = await storedConversation()
        if (plugin) expect(rows.slice(0, -1), id).toEqual(continuing ? before.slice(0, -1) : before)
        expect(rows.at(-1)?.role, id).toBe('char')
        if (plugin && requests.some(request => request.url === viewModel)) expect(storedBefore, id).toBe(continuing ? before.at(-1)!.data : reply)
        const shown = (get(CharEmotion).character ?? []).map(([name]) => name)
        return {
            database: records, requests, ...(pluginTape && { pluginTape }), stored: rows.at(-1)!.data,
            ...(sent !== undefined && { sent }), ...(thrown !== undefined && { thrown }),
            alerts: alerts.shown.map(alert => alert.msg), shown, ...((continuing || !plugin) && { variables: scriptstate }),
            ...(!plugin && { messages: rows.map(row => row.data), description: (await storedRecords()).character.desc }),
        }
    } finally {
        transport.mockRestore()
        alerts.unsubscribe()
        if (plugin) await unloadSyntheticPlugin()
    }
}

it('captures what plugins and request triggers make of the nested requests of sendChat', async () => {
    const results = []
    for (const entry of set.cases) results.push(await capture(entry))
    settleOracle(set, compactRoots(results), {
        generator: import.meta.url,
        tsSources: [...tsSources, 'src/ts/process/triggers.ts', 'src/ts/process/scriptings.ts', 'src/ts/plugins/plugins.svelte.ts', 'src/ts/plugins/apiV3/v3.svelte.ts',
            'src/ts/process/stableDiff.ts', 'src/ts/parser/chatML.ts'],
    })
}, 120_000)
