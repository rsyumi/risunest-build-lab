import { afterEach, describe, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { language } from '../../lang'
import { alertStore } from '../stores.svelte'
import { executePluginV3, getV3PluginInstance, loadV3Plugins, type RisuaiAPIV3 } from '../plugins/apiV3/v3.svelte'
import {
    cancelPluginReloadAfterSync, loadPlugins, requestPluginReloadAfterSync, type RisuPlugin,
} from '../plugins/plugins.svelte'
import { recordUserInput } from '../plugins/pluginReloadActivity'
import { localforageInstance } from '../plugins/localforage.testSupport'
import { pluginStartupGate } from '../plugins/pluginStartupGate'
import { waitForPluginStart } from '../plugins/pluginStartWait'
import { createLocalPluginPermissionStore, installPluginPermissionStore } from '../storage/nativePluginPermissions'
import type { NativePluginParticipation } from '../storage/nativeGeneration'
import { getDatabase } from '../storage/database.svelte'
import { LLMFlags, LLMFormat, LLMProvider, LLMTokenizer } from '../model/types'
import { doingChat } from './generationState'
import { updateStartupExclusions } from '../storage/deviceSettings'
import { caseUnicode } from './caseUnicode'
import { captureNativeHost, localTimeZone } from './nativeHostCapture'

// Wait until Vite has initialized the cyclic Svelte store and plugin graph.
vi.hoisted(() => vi.useFakeTimers({ toFake: ['queueMicrotask'] }))
vi.runAllTicks()
vi.useRealTimers()

const hour = 3_600_000
const zone = process.env.TZ

afterEach(() => {
    vi.restoreAllMocks()
    if (zone === undefined) delete process.env.TZ
    else process.env.TZ = zone
})

describe('native host capture', () => {
    it('reports the Unicode version of the engine case mapping from the capital probes', () => {
        const upper = String.prototype.toUpperCase
        const lower = String.prototype.toLowerCase
        const probes = ['\u{10D70}', '\u{A7D3}', '\u{277}', '\u{A7DD}']
        // What each engine generation maps the probes to: U+10D70 gains its capital in Unicode 16, U+A7D3 in 17, and
        // U+0277 in 18, which adds U+A7DD.
        const v16 = { '\u{10D70}': '\u{10D50}' }
        const v17 = { ...v16, '\u{A7D3}': '\u{A7D2}' }
        const engines: [string, Record<string, string>, Record<string, string>][] = [['before16', {}, {}], ['unicode16', v16, {}],
            ['unicode17', v17, {}], ['from18', { ...v17, '\u{277}': '\u{A7DD}' }, { '\u{A7DD}': '\u{277}' }],
            ['from18', { ...v17, '\u{277}': '\u{A7DD}' }, {}], ['from18', v17, { '\u{A7DD}': '\u{277}' }]]
        for (const [row, [version, capitals, smalls]] of engines.entries()) {
            const mapped = (original: (this: string) => string, table: Record<string, string>) => function (this: string) {
                const value = String(this)
                return probes.includes(value) ? table[value] ?? value : original.call(value)
            }
            vi.spyOn(String.prototype, 'toUpperCase').mockImplementation(mapped(upper, capitals))
            vi.spyOn(String.prototype, 'toLowerCase').mockImplementation(mapped(lower, smalls))
            expect(caseUnicode(), `row ${row}`).toBe(version)
            vi.restoreAllMocks()
        }
    })

    it('captures a malformed UI language as text without changing the stored value', () => {
        const db = getDatabase()
        const previous = db.language
        try {
            Object.assign(db, { language: ['ko'] })
            expect(captureNativeHost().cbs?.language).toBe('')
            expect(db.language).toEqual(['ko'])
            Object.assign(db, { language: 7 })
            expect(captureNativeHost().cbs?.language).toBe('7')
        } finally {
            db.language = previous
        }
    })

    it('captures whether this start excludes regex', () => {
        try {
            updateStartupExclusions([])
            expect(captureNativeHost().regexExcluded).toBe(false)
            updateStartupExclusions(['regex'])
            expect(captureNativeHost().regexExcluded).toBe(true)
        } finally {
            updateStartupExclusions([])
        }
    })

    it('records each offset change of the local zone to the millisecond, from December two years back to a month ahead', () => {
        const now = Date.UTC(2026, 0, 2, 0, 4, 5, 678)
        const end = now + 720 * hour
        process.env.TZ = 'America/New_York'
        expect(localTimeZone(now)).toEqual({ transitions: [[Date.UTC(2024, 11, 1), -5 * hour], [Date.UTC(2025, 2, 9, 7), -4 * hour],
            [Date.UTC(2025, 10, 2, 6), -5 * hour]], end })
        process.env.TZ = 'Australia/Lord_Howe'
        expect(localTimeZone(now)).toEqual({ transitions: [[Date.UTC(2024, 11, 1), 11 * hour], [Date.UTC(2025, 3, 5, 15), 10.5 * hour],
            [Date.UTC(2025, 9, 4, 15, 30), 11 * hour]], end })
        process.env.TZ = 'Asia/Kathmandu'
        expect(localTimeZone(now)).toEqual({ transitions: [[Date.UTC(2024, 11, 1), 5.75 * hour]], end })
    })
})


const emptyParticipation: NativePluginParticipation = {
    settled: true,
    editProcess: 0,
    editOutput: 0,
    replacerBeforeRequest: 0,
    replacerAfterRequest: 0,
    chatOutput: 0,
    bodyIntercepters: 0,
}

const syntheticPlugin: RisuPlugin = {
    name: 'native-participation', version: '3.0', enabled: true, script: '', realArg: {},
    arguments: {}, customLink: [], argMeta: {},
}

async function startSyntheticPlugin() {
    await executePluginV3(syntheticPlugin)
    const frame = document.querySelector<HTMLIFrameElement>('iframe[data-risu-plugin-frame]')!
    const { host } = getV3PluginInstance(syntheticPlugin.name)!
    const api = Reflect.get(host, 'apiFactory') as RisuaiAPIV3
    return { frame, api }
}

function reportGuestSettled(source: Window | null) {
    window.dispatchEvent(new MessageEvent('message', { source, data: { type: 'SCRIPT_SETTLED' } }))
}

describe('native plugin participation capture', () => {
    afterEach(async () => {
        cancelPluginReloadAfterSync()
        doingChat.set(false)
        await loadV3Plugins([])
        installPluginPermissionStore(null)
    })

    it('classifies every registration method on the host API', async () => {
        const { api } = await startSyntheticPlugin()
        const registrationMethods = {
            addPluginChannelListener: 'outside-route',
            addProvider: 'reported',
            addRisuChatListener: 'reported',
            addRisuReplacer: 'reported',
            addRisuScriptHandler: 'reported',
            addTTSPostprocessor: 'outside-route',
            addTTSPreprocessor: 'outside-route',
            onUnload: 'outside-route',
            registerBodyIntercepter: 'reported',
            registerButton: 'outside-route',
            registerMCP: 'reported',
            registerSetting: 'outside-route',
            risunestOnChatView: 'outside-route',
            risunestOnGenerationEnd: 'outside-route',
        } satisfies Partial<Record<keyof typeof api, 'reported' | 'outside-route'>>

        const realRegistrations = Object.entries(api)
            .filter(([key, value]) => /^(add|register|on|risunestOn)/.test(key) && typeof value === 'function')
            .map(([key]) => key).sort()

        expect(realRegistrations).toEqual(Object.keys(registrationMethods).sort())
    })

    it('captures registrations used by native generation and leaves composer hooks outside the report', async () => {
        const values = new Map<string, unknown>()
        const instance = localforageInstance(values) as unknown as LocalForage
        const permissions = createLocalPluginPermissionStore(() => instance)
        const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(syntheticPlugin.script))
        const hash = Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, '0')).join('')
        await permissions.grant(hash, 'replacer')
        await permissions.recordGrant(syntheticPlugin.name, 'replacer', Date.now())
        installPluginPermissionStore(permissions)

        const { frame, api } = await startSyntheticPlugin()
        reportGuestSettled(frame.contentWindow)
        const hook = (text: string) => text
        const replacer = (value: unknown) => value
        const listener = () => {}
        const report = () => captureNativeHost().plugins

        api.addRisuScriptHandler('display', hook)
        api.addRisuScriptHandler('input', hook)
        expect(report()).toEqual(emptyParticipation)

        api.addRisuScriptHandler('process', hook)
        expect(report()).toEqual({ ...emptyParticipation, editProcess: 1 })
        api.addRisuScriptHandler('output', hook)
        expect(report()).toEqual({ ...emptyParticipation, editProcess: 1, editOutput: 1 })
        api.removeRisuScriptHandler('process', hook)
        api.removeRisuScriptHandler('output', hook)
        api.removeRisuScriptHandler('display', hook)
        api.removeRisuScriptHandler('input', hook)

        await api.addRisuReplacer('beforeRequest', replacer)
        expect(report()).toEqual({ ...emptyParticipation, replacerBeforeRequest: 1 })
        await api.addRisuReplacer('afterRequest', replacer)
        expect(report()).toEqual({ ...emptyParticipation, replacerBeforeRequest: 1, replacerAfterRequest: 1 })

        await api.addRisuChatListener('output', listener)
        expect(report()).toEqual({ ...emptyParticipation, replacerBeforeRequest: 1, replacerAfterRequest: 1, chatOutput: 1 })
        await api.registerBodyIntercepter(replacer)
        const counted = { ...emptyParticipation, replacerBeforeRequest: 1, replacerAfterRequest: 1, chatOutput: 1, bodyIntercepters: 1 }
        expect(report()).toEqual(counted)

        // The ids are compared with stored module URLs, which keep an isolated surrogate as U+FFFD.
        const mcp = (identifier: string) => api.registerMCP({ identifier, name: 'Synthetic MCP', version: '1', description: '' },
            async () => [], async () => [])
        await mcp('plugin:synthetic')
        await mcp('plugin:lone-\uD800')
        expect(report()).toEqual({ ...counted, mcpIds: ['plugin:synthetic', 'plugin:lone-�'] })
        await api.unregisterMCP('plugin:synthetic')
        expect(report()).toEqual({ ...counted, mcpIds: ['plugin:lone-�'] })
        await loadV3Plugins([])
        expect(report()).toEqual(emptyParticipation)
    })

    it('captures the selected provider and uses the registered model only for a plugin model', async () => {
        const { api } = await startSyntheticPlugin()
        const db = getDatabase()
        const { aiModel, currentPluginProvider, subModel, seperateModelsForAxModels, seperateModels, fallbackModels } = db
        const model = {
            id: 'pluginmodel:::alpha', name: 'Synthetic', shortName: 'A', fullName: 'Synthetic A', internalID: 'a',
            provider: LLMProvider.AsIs, format: LLMFormat.Plugin, flags: [LLMFlags.hasImageInput],
            parameters: ['temperature' as const], tokenizer: LLMTokenizer.Llama,
        }
        const reply = async () => ({ success: true, content: 'synthetic' })
        api.addProvider('alpha', reply, { tokenizer: 'cl100k_base', model })
        api.addProvider('beta', reply, { tokenizer: 'custom' })
        const capture = () => captureNativeHost().plugins?.provider
        try {
            db.currentPluginProvider = 'beta'
            db.aiModel = model.id
            expect(capture()).toEqual({ name: 'alpha', registered: true, tokenizer: 'cl100k_base', tokenizerFunction: false, model })
            db.aiModel = 'custom'
            expect(capture()).toEqual({ name: 'beta', registered: true, tokenizer: 'custom', tokenizerFunction: false })
            db.aiModel = 'ollama-hosted'
            expect(capture()).toBeUndefined()
            db.subModel = 'custom'
            db.seperateModelsForAxModels = true
            const models = { ...seperateModels, memory: model.id, model: model.id }
            db.seperateModels = models
            const send = () => captureNativeHost(undefined, 'send').plugins
            expect(send()?.requestProvider).toEqual({ name: 'alpha', registered: true, model })
            expect(captureNativeHost(undefined, 'memory').plugins?.requestProvider).toBeUndefined()
            db.aiModel = model.id
            expect(send()?.requestProvider).toBeUndefined()
            Object.assign(db.seperateModels, { model: 'custom' })
            const split = send()
            expect(split?.provider).toEqual({ name: 'alpha', registered: true, tokenizer: 'cl100k_base', tokenizerFunction: false, model })
            expect(split?.requestProvider).toEqual({ name: 'beta', registered: true })
            db.seperateModelsForAxModels = false
            expect(send()?.requestProvider).toBeUndefined()
            db.aiModel = 'ollama-hosted'
            db.seperateModelsForAxModels = true
            const summary = () => captureNativeHost(undefined, 'memory').plugins?.auxProviders
            const summaryProviders = [{ name: 'alpha', registered: true, model: { id: model.id, flags: model.flags } }]
            expect(summary()).toEqual(summaryProviders)
            expect(split?.auxProviders).toEqual(summaryProviders)
            expect(captureNativeHost(undefined, 'submodel').plugins?.auxProviders).toEqual([{ name: 'beta', registered: true }])
            db.seperateModelsForAxModels = false
            db.fallbackModels = { ...fallbackModels, model: ['custom', '', model.id, model.id] }
            expect(send()?.fallbackProviders).toEqual([
                { name: 'beta', registered: true }, ...summaryProviders,
            ])
            expect(captureNativeHost(undefined, 'memory').plugins?.fallbackProviders).toBeUndefined()
            db.seperateModelsForAxModels = true
            db.fallbackModels = fallbackModels
            Object.assign(db.seperateModels, { model: model.id })
            expect(captureNativeHost(undefined, 'memory').plugins?.scriptProviders).toBeUndefined()
            db.aiModel = model.id
            const scripts = () => captureNativeHost(undefined, 'memory', true).plugins
            const [alpha] = summaryProviders
            const beta = { name: 'beta', registered: true }
            expect(scripts()?.scriptProviders, 'script providers').toEqual([alpha, beta])
            db.fallbackModels = { ...fallbackModels, model: ['custom', 'pluginmodel:::missing'] }
            const selected = scripts()
            expect(selected?.scriptProviders, 'script providers').toEqual([beta, { name: 'missing', registered: false }])
            expect(selected?.auxProviders).toEqual([alpha])
            expect(selected?.provider).toEqual(capture())
            // An emotion or image request can use a plugin that neither the reply nor a summary selects.
            db.seperateModels = { ...models, memory: 'ollama-hosted', emotion: model.id }
            db.fallbackModels = { ...fallbackModels, model: ['ollama-hosted'], emotion: ['', 'pluginmodel:::missing'] }
            expect(scripts()?.viewProviders, 'view providers').toEqual([alpha, { name: 'missing', registered: false }, beta])
            expect(captureNativeHost(undefined, 'send').plugins?.viewProviders).toBeUndefined()
            db.seperateModels = models
            await loadV3Plugins([])
            expect(summary()).toEqual([{ name: 'alpha', registered: false }])
            db.aiModel = model.id
            expect(capture()).toEqual({ name: 'alpha', registered: false, tokenizerFunction: false })
        } finally {
            db.aiModel = aiModel
            db.currentPluginProvider = currentPluginProvider
            db.subModel = subModel
            db.seperateModelsForAxModels = seperateModelsForAxModels
            db.seperateModels = seperateModels
            db.fallbackModels = fallbackModels
        }
    })

    it('reports a live script as unsettled until the matching frame reports completion', async () => {
        const { frame } = await startSyntheticPlugin()
        doingChat.set(true)
        expect(captureNativeHost().plugins).toEqual({ ...emptyParticipation, settled: false })

        reportGuestSettled(window)
        expect(captureNativeHost().plugins?.settled).toBe(false)
        reportGuestSettled(frame.contentWindow)
        expect(captureNativeHost().plugins).toEqual(emptyParticipation)
    })

    it('waits for a script that finishes, and goes on past one that does not after telling the user once', async () => {
        const { frame } = await startSyntheticPlugin()
        const settled = () => captureNativeHost().plugins?.settled
        let waited = false
        const waiting = waitForPluginStart().then(() => { waited = true })
        await new Promise(resolve => setTimeout(resolve, 60))
        expect(waited).toBe(false)
        reportGuestSettled(frame.contentWindow)
        await waiting
        expect(settled()).toBe(true)

        await loadV3Plugins([])
        await startSyntheticPlugin()
        const stop = new AbortController()
        stop.abort()
        await waitForPluginStart(stop.signal)
        expect(settled()).toBe(false)
        const shown: string[] = []
        const unsubscribe = alertStore.subscribe(({ type, msg }) => { if (type === 'toast') shown.push(msg) })
        try {
            await waitForPluginStart(undefined, 1)
            expect(settled()).toBe(true)
            await waitForPluginStart(undefined, 1)
            expect(shown).toEqual([language.risuNest.pluginStartup.notReady])
        } finally {
            unsubscribe()
            alertStore.set({ type: 'none', msg: '' })
        }
        // The next load starts over.
        getDatabase().plugins = []
        await loadPlugins()
        await startSyntheticPlugin()
        expect(settled()).toBe(false)
    })

    it('reports a startup wait and an in-flight load as unsettled, and a reload that a reply holds back as settled', async () => {
        getDatabase().plugins = []
        pluginStartupGate.state.set({ phase: 'waiting', since: Date.now() })
        try {
            // Only an enabled plugin is waited for.
            expect(captureNativeHost().plugins?.settled).toBe(true)
            getDatabase().plugins = [{ enabled: true, version: '3.0' } as RisuPlugin]
            expect(captureNativeHost().plugins).toEqual({ ...emptyParticipation, settled: false })
        } finally {
            pluginStartupGate.state.set({ phase: 'released', since: 0 })
        }

        getDatabase().plugins = []
        const loading = loadPlugins()
        expect(captureNativeHost().plugins).toEqual({ ...emptyParticipation, settled: false })
        await loading
        expect(captureNativeHost().plugins).toEqual(emptyParticipation)

        // The reload cannot start before the reply ends, so waiting for it would hold the reply for nothing.
        const { frame, api } = await startSyntheticPlugin()
        reportGuestSettled(frame.contentWindow)
        api.addRisuScriptHandler('process', (text: string) => text)
        doingChat.set(true)
        requestPluginReloadAfterSync()
        recordUserInput()
        await new Promise(resolve => setTimeout(resolve, 0))
        expect(captureNativeHost().plugins).toEqual({ ...emptyParticipation, editProcess: 1 })
        doingChat.set(false)
        await vi.waitFor(() => expect(getV3PluginInstance(syntheticPlugin.name)).toBeUndefined())
    })
})
