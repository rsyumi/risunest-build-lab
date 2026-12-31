import { configurePluginStartup, pausePluginReloadWhileIdle, pluginStartupGate } from './pluginStartupGate'
import { configurePluginStartWait, pluginsStarted, restartPluginStartWait } from './pluginStartWait'
import { setPluginStorageReloadHandler } from './pluginStorageProtection'
import { derived, writable } from "svelte/store";
import { language } from "../../lang";
import { getDatabase, setDatabase, setDatabaseLite } from "../storage/database.svelte";
import { alertConfirm, alertError } from "../alert";
import { alertStore, showsDialog } from '../alertQueue'
import { syncExitDialogOpen } from '../storage/syncExitProduction'
import { selectSingleFile } from "../util";
import { markBootSuspect } from "../storage/bootAttempt";
import type { BlobReadOptions } from "../storage/blobStore";
import type { OpenAIChat } from "../process/index.svelte";
import { fetchNative, globalFetch, readImage, saveAsset } from "../globalApi.svelte";
import { bodyIntercepterStore, DBState, hotReloading } from "../stores.svelte";
import type { NativePluginParticipation } from "../storage/nativeGeneration";
import type { ModelModeExtended } from "../process/request/shared";
import { prepareNativePersistenceValue } from "../storage/nativePersistenceValue";
import { registeredCustomPluginMCPs } from "../process/mcp/pluginmcp";
import type { ScriptMode } from "../process/scripts";
import { areV3PluginScriptsSettled, areV3PluginsIdle, canInterruptV3Plugins, customV3ProviderMetaStore, loadV3Plugins, prepareV3PluginsForReload, subscribeV3PluginActivity, waitForV3PluginStartup } from "./apiV3/v3.svelte";
import { pluginCodeTranspiler } from "./apiV3/transpiler";
import {
    createPluginLoadOrchestrator,
    createDeferredPluginReload,
    createPluginLoadReentrancyGuard,
    runPluginUnloadCallbacks,
} from "./pluginCompatibility";
import {
    assertPersistentMutationAllowed,
    getPersistentStorageAuthorityEpoch,
    mutatePersistentPluginStorage,
} from "../storage/persistentDataRuntime.svelte";
import { getPersistentDataStore } from "../storage/persistentDataStoreFactory";
import {
    createPluginStorageStore,
    dropStaleColdPluginReferences,
    registerPluginStorageLifecycle,
} from "./pluginStorageStore";
import { UNOWNED_PLUGIN_OWNER } from "./pluginOwner";
import { compareVersions, parsePluginHeader, stripPluginBom } from "./pluginHeader";
import { applyPluginDatabaseUpdate } from "./pluginDatabaseAccess";
import type { ChatOutputListener } from './pluginChatOutputListeners'
import { doingChat } from '../process/generationState'
import {
    installUserActivityTracking,
    PLUGIN_RELOAD_IDLE_MS,
    pluginReloadWaiting, pluginIdleScreen,
    trackPluginReload,
    userActivity,
} from './pluginReloadActivity'

export const customProviderStore = writable([] as string[])

interface ProviderPlugin {
    name: string
    displayName?: string
    script: string
    arguments: { [key: string]: 'int' | 'string' | string[] }
    realArg: { [key: string]: number | string }
    version?: 1 | 2 | '2.1' | '3.0'
    customLink: ProviderPluginCustomLink[]
    argMeta: { [key: string]: {[key:string]:string} }
    versionOfPlugin?: string
    updateURL?: string
    enabled?: boolean
    allowedIPC?: string[]
}
interface ProviderPluginCustomLink {
    link: string
    hoverText?: string
}

export type RisuPlugin = ProviderPlugin

export async function createBlankPlugin(){
    await importPlugin(
`
//@name New Plugin
//@display-name New Plugin Display Name
//@api 3.0
//@arg example_arg string

Risuai.log("Hello from New Plugin!");
`.trim()
    )
}

const updateCache = new Map<string, { version: string, updateURL: string } | undefined>();

export const checkPluginUpdate = async (plugin: RisuPlugin) => {
    try {
        if(!plugin.updateURL){
            return
        }

        if(updateCache.has(plugin.name)){
            const cached = updateCache.get(plugin.name)
            if(compareVersions(cached.version, plugin.versionOfPlugin || '0.0.0') === 1){
                return cached
            }
        }

        const response = (await fetch(plugin.updateURL, {
            method: 'GET',
            headers: {
                'Range': 'bytes=0-512'
            }
        }))

        if(response.status >= 200 && response.status < 300){
            const text = await response.text()
            const versioRegex = /\/\/@version\s+([^\s]+)/;
            const match = text.match(versioRegex);
            if(match && match[1]){
                const latestVersion = match[1].trim()
                if(compareVersions(latestVersion, plugin.versionOfPlugin || '0.0.0') === 1){
                    updateCache.set(plugin.name, {
                        version: latestVersion,
                        updateURL: plugin.updateURL
                    })
                    return {
                        version: latestVersion,
                        updateURL: plugin.updateURL
                    }
                }
            }
        }
    } catch (error) {
        console.warn('Failed to check plugin update:', error)
    }
}

export async function updatePlugin(plugin: RisuPlugin) {
    try {
        const authorityEpoch = getPersistentStorageAuthorityEpoch()
        assertPersistentMutationAllowed(authorityEpoch)
        plugin = safeStructuredClone(plugin)
        if(!plugin.updateURL){
            return false
        }
        const response = await fetch(plugin.updateURL)
        if(response.status >= 200 && response.status < 300){
            const jsFile = await response.text()
            assertPersistentMutationAllowed(authorityEpoch)
            await importPlugin(jsFile, {
                isUpdate: true,
                originalPluginName: plugin.name
            })
            return true
        }
    } catch (error) {
        console.error('Failed to update plugin:', error)
    }
    return false
}

export async function importPlugin(code:string|null = null, argu:{
    isUpdate?: boolean
    originalPluginName?: string
    isHotReload?: boolean
    isTypescript?: boolean
    installIfMissing?: string
    deferReload?: boolean
    /** The caller already asked about replacing a plugin with the same name. */
    confirmed?: boolean
} = {}): Promise<boolean> {
    try {
        const authorityEpoch = getPersistentStorageAuthorityEpoch()
        assertPersistentMutationAllowed(authorityEpoch)
        argu = { ...argu }
        let jsFile = ''
        let db = getDatabase()
        let isUpdate = argu.isUpdate || false
        let originalPluginName = argu.originalPluginName || ''
        let isTypescript = argu.isTypescript || false
        
        if(!code){
            const f = await selectSingleFile(['js','ts'])
            if (!f) {
                return false
            }
            if(f.name.endsWith('.ts')){
                isTypescript = true
            }
            //support utf-8 with BOM or without BOM
            jsFile = stripPluginBom(Buffer.from(f.data).toString('utf-8'));
        }
        else{
            jsFile = code
        }

        const { header, error: headerError } = parsePluginHeader(jsFile)
        const name = header.name

        const showError = (msg: string, pluginName = name) => {
            if(argu.isHotReload || argu.installIfMissing){
                console.error(`Plugin "${pluginName}" error: ${msg}`)
            }
            else{
                alertError(msg)
            }
        }

        if (headerError) {
            showError(headerError.message, headerError.name)
            return false
        }

        const apiVersion = header.apiVersion
        const realArg: { [key: string]: number | string } = {}
        for (const [key, type] of Object.entries(header.arguments)) {
            realArg[key] = type === 'int' ? 0 : ''
        }


        if(isTypescript){
            try {
                jsFile = await pluginCodeTranspiler(jsFile)
            } catch (error) {
                showError('Failed to transpile TypeScript code: ' + error.message)
                return false
            }
        }

        if(apiVersion !== '3.0'){
            showError(language.risuNest.plugins.unsupportedApiVersionInstall.replace('{version}', apiVersion))
            return false
        }

        if(argu.installIfMissing && name !== argu.installIfMissing){
            showError(`Expected plugin "${argu.installIfMissing}", received "${name}".`)
            return false
        }
        
        let pluginData: RisuPlugin = {
            name: name,
            script: jsFile,
            realArg: realArg,
            arguments: header.arguments,
            displayName: header.displayName,
            version: '3.0',
            customLink: header.customLink,
            argMeta: header.argMeta,
            versionOfPlugin: header.versionOfPlugin,
            updateURL: header.updateURL,
            allowedIPC: header.allowedIPC,
            enabled: true
        }

        assertPersistentMutationAllowed(authorityEpoch)
        db = getDatabase()
        db.plugins ??= []

        let oldPluginIndex = db.plugins.findIndex((p: RisuPlugin) => p.name === pluginData.name);

        if(argu.installIfMissing && oldPluginIndex !== -1) return false

        if(originalPluginName && originalPluginName !== pluginData.name){
            showError(`When updating plugin "${originalPluginName}", the plugin name cannot be changed to "${pluginData.name}". Please keep the original name to update.`)
            return false
        }


        if(!isUpdate && !argu.confirmed && oldPluginIndex !== -1){
            const c = await alertConfirm(language.duplicatePluginFoundUpdateIt)
            if(!c){
                return false
            }
        }

        assertPersistentMutationAllowed(authorityEpoch)
        db = getDatabase()
        oldPluginIndex = db.plugins.findIndex((p: RisuPlugin) => p.name === pluginData.name)
        if(argu.installIfMissing && oldPluginIndex !== -1) return false
        if(oldPluginIndex !== -1){
            // Keep the user's values for arguments the new version declares with the same type.
            const previous: Partial<RisuPlugin> | undefined = db.plugins[oldPluginIndex]
            for (const [key, type] of Object.entries(pluginData.arguments)) {
                const value = previous?.realArg?.[key]
                if (previous?.arguments?.[key] === type && value !== undefined && value !== null) {
                    pluginData.realArg[key] = value
                }
            }
            db.plugins[oldPluginIndex] = pluginData;
        }
        else if(!isUpdate || argu.isHotReload){
            db.plugins.push(pluginData)
        }
        else{
            return false
        }

        if(argu.isHotReload && !hotReloading.includes(pluginData.name)){
            hotReloading.push(pluginData.name)
        }

        console.log(`Imported plugin: ${pluginData.name} (API v${apiVersion})`)
        setDatabaseLite(db)

        if(!argu.deferReload) loadPlugins()
        return true
        
    } catch (error) {
        console.error(error)
        if(!argu.installIfMissing) alertError(language.errors.noData)
        return false
    }
}

let pluginTranslator = false

export const pluginStorageStore = createPluginStorageStore({
    store: getPersistentDataStore,
    getStorageAuthorityEpoch: () => getPersistentStorageAuthorityEpoch(),
    assertPersistentMutationAllowed: (epoch) => assertPersistentMutationAllowed(epoch),
    mutate: (mutations, check) => mutatePersistentPluginStorage('plugin-v3-storage', mutations, check),
})
registerPluginStorageLifecycle(pluginStorageStore)
setPluginStorageReloadHandler(requestPluginReloadAfterSync)

const applyPluginLoad = createPluginLoadOrchestrator<RisuPlugin>({
    resetRegistry: resetPluginRuntimeRegistry,
    loadV3: async (plugins, isCurrent, starts) => {
        restartPluginStartWait()
        const started = await loadV3Plugins([...plugins], isCurrent)
        if (started && starts && isCurrent()) for (const listener of [...pluginStartListeners]) await listener()
    },
})
const pluginLoadReentrancy = createPluginLoadReentrancyGuard((error) => console.error(error))
let syncReload: ReturnType<typeof createDeferredPluginReload> | undefined
let directLoads = 0
installUserActivityTracking(doingChat)

/** How long a reload that user input released waits for plugin work before interrupting it. */
export const PLUGIN_SYNC_RELOAD_WAIT_LIMIT_MS = 60_000

// A direct load in progress outranks the unload, so the unload does not start and replace it.
async function unloadPluginsForReload(isCurrent: () => boolean, admit: () => boolean): Promise<boolean> {
    const allowed = () => isCurrent() && !pluginsOffForThisStart
    if (!allowed() || directLoads > 0) return false
    let unloaded = false
    await applyPluginLoad([], () => (unloaded = allowed() && admit() && prepareV3PluginsForReload()), allowed, false)
    return unloaded && allowed()
}

function syncReloadController() {
    return syncReload ??= createDeferredPluginReload({
        isIdle: areV3PluginsIdle,
        canInterrupt: canInterruptV3Plugins,
        subscribe: subscribeV3PluginActivity,
        reload: (isCurrent, interrupt) => trackPluginReload(loadPluginsNow({ isCurrent, interrupt })),
        unload: unloadPluginsForReload,
        onError(error, operation) {
            console.error(error)
            const copy = language.risuNest.pluginStartup
            alertError(operation === 'unload' ? copy.unloadFailed
                : error instanceof PluginStartupTimeout ? copy.reloadTimedOut : copy.reloadFailed)
        },
        onWaitingChanged: (since) => pluginReloadWaiting.set(since),
        onScreenChanged: (phase) => pluginIdleScreen.set(phase),
        activity: userActivity,
        idleAfterMs: PLUGIN_RELOAD_IDLE_MS,
        waitLimitMs: PLUGIN_SYNC_RELOAD_WAIT_LIMIT_MS,
    })
}

/** A received change needs the plugins restarted; they restart on the next user input. */
export function requestPluginReloadAfterSync(): void {
    if (pluginsOffForThisStart) return
    syncReloadController().request(pausePluginReloadWhileIdle())
}

export function cancelPluginReloadAfterSync(): void {
    syncReload?.cancel()
}

// A reload that only waits leaves the running plugins registered, and it cannot begin during a send.
configurePluginStartWait(() => !pluginsOffForThisStart && (directLoads > 0 || !!syncReload?.replacing || !areV3PluginScriptsSettled()))

class PluginStartupTimeout extends Error {}

async function waitForReloadedScripts() {
    // Only charge time while the user has no dialog to answer.
    const dialogOpen = derived([alertStore, syncExitDialogOpen], ([alert, exiting]) => exiting || showsDialog(alert))
    let remaining = 60_000
    let started = 0
    let timer: ReturnType<typeof setTimeout> | undefined
    let unsubscribe: (() => void) | undefined
    const stalled = new Promise<never>((_, reject) => {
        unsubscribe = dialogOpen.subscribe(open => {
            if (open) {
                if (timer === undefined) return
                clearTimeout(timer)
                timer = undefined
                remaining -= Math.max(0, Date.now() - started)
            } else {
                started = Date.now()
                timer = setTimeout(() => reject(new PluginStartupTimeout('Plugin startup timed out')), remaining)
            }
        })
    })
    try { await Promise.race([waitForV3PluginStartup(), stalled]) }
    finally {
        unsubscribe?.()
        clearTimeout(timer)
    }
}

function isSupportedPluginVersion(plugin: RisuPlugin): boolean {
    return plugin.version === '3.0'
}

const reportedUnsupportedPlugins = new Set<string>()

async function reportUnsupportedPlugins(plugins: readonly RisuPlugin[]): Promise<void> {
    const unreported: RisuPlugin[] = []
    for (const plugin of plugins) {
        const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(plugin.script))
        const hash = [...new Uint8Array(digest)].map((byte) => byte.toString(16).padStart(2, '0')).join('')
        const identity = JSON.stringify([plugin.name, plugin.version, hash])
        if (reportedUnsupportedPlugins.has(identity)) continue
        reportedUnsupportedPlugins.add(identity)
        unreported.push(plugin)
    }
    plugins = unreported
    if (plugins.length === 0) return
    const listed = plugins
        .map((plugin) => `${plugin.displayName ?? plugin.name} (API ${plugin.version ?? '2.0'})`)
        .join('\n')
    const message = language.risuNest.plugins.unsupportedApiVersionLoad.replace(
        '{plugins}',
        listed,
    )
    if (hotReloading.length > 0) console.error(message)
    else alertError(message)
}

let pluginsOffForThisStart = false

/** Startup left plugins off, so nothing loads them until the app starts again. */
export function keepPluginsOffForThisStart() {
    pluginsOffForThisStart = true
}

const pluginStartListeners = new Set<() => void | Promise<void>>()
export function afterPluginsStarted(listener: () => void | Promise<void>): () => void {
    pluginStartListeners.add(listener)
    return () => { pluginStartListeners.delete(listener) }
}
configurePluginStartup(() => getDatabase().plugins?.some(plugin => plugin.enabled && isSupportedPluginVersion(plugin)) ?? false, () => loadPlugins())

/** An automatic install waits for work to finish without requiring sync or new input. */
export function requestDefaultPluginReload(isCurrent: () => boolean) {
    if (!pluginsOffForThisStart) syncReloadController().requestWhenIdle(isCurrent)
}

export async function loadPlugins() {
    if (pluginsOffForThisStart) return
    cancelPluginReloadAfterSync()
    directLoads++
    try { await loadPluginsNow() }
    finally { directLoads-- }
}

async function loadPluginsNow(deferred?: { isCurrent(): boolean, interrupt: boolean }) {
    if (pluginsOffForThisStart) return
    if (!await pluginStartupGate.ensure()) return
    if (deferred?.isCurrent() === false || pluginsOffForThisStart) return
    const startupVersion = pluginStartupGate.version
    const allowed = () => deferred?.isCurrent() !== false && startupVersion === pluginStartupGate.version && !pluginsOffForThisStart
    console.log('Loading plugins...')
    let db = getDatabase()

    const plugins = safeStructuredClone(db.plugins)
    const enabledPlugins = plugins.filter((p: RisuPlugin) => p.enabled)
    await reportUnsupportedPlugins(
        enabledPlugins.filter((plugin: RisuPlugin) => !isSupportedPluginVersion(plugin)),
    )
    try { await dropStaleColdPluginReferences(getPersistentDataStore(), pluginStorageStore) }
    catch (error) { console.warn('Stale cold plugin storage references were not removed', error) }

    let busy = false
    await applyPluginLoad(enabledPlugins.filter(isSupportedPluginVersion), () => {
        if (!allowed()) return false
        busy = !!deferred && !prepareV3PluginsForReload(deferred.interrupt)
        return !busy
    }, allowed)
    if (busy) return 'busy' as const
    if (deferred && allowed()) await waitForReloadedScripts()
}

export async function loadPluginsAfterAuthoritativeRestore(alreadyRestarted = false) {
    const { invalidatePluginDeviceKeyspaces } = await import('./pluginDeviceKeyspace')
    invalidatePluginDeviceKeyspaces()
    const { closePluginClaimEligibility } = await import('./pluginClaimSession')
    if (alreadyRestarted) return closePluginClaimEligibility()
    const stop = afterPluginsStarted(async () => { stop(); await closePluginClaimEligibility() })
    try { await loadPlugins() }
    catch (error) { stop(); await closePluginClaimEligibility(); throw error }
}

function loadPluginsFromPlugin(): Promise<void> {
    return pluginLoadReentrancy.settle(loadPlugins().then(() => undefined))
}

export type PluginV2ProviderArgument = {
    prompt_chat: OpenAIChat[]
    frequency_penalty: number
    min_p: number
    presence_penalty: number
    repetition_penalty: number
    top_k: number
    top_p: number
    temperature: number
    mode: string
    max_tokens: number
}

export type PluginV2ProviderOptions = {
    tokenizer?: string
    tokenizerFunc?: (content: string) => number[] | Promise<number[]>
}

export type PluginV2ProviderResult = {
    success: boolean
    content: string | ReadableStream<string>
    // on a failed result, true tells requestChatData not to retry the request
    noRetry?: boolean
}

export type EditFunction = (content: string) => string | null | undefined | Promise<string | null | undefined>
type ReplacerFunction = (content: OpenAIChat[], type: string) => OpenAIChat[] | Promise<OpenAIChat[]>
type RegisteredProvider = (arg: PluginV2ProviderArgument, signal?: AbortSignal, admit?: () => Promise<void>,
    log?: import('../network/generationRequests').ProviderLogContext) =>
    Promise<PluginV2ProviderResult>
export const pluginV2 = {
    providers: new Map<string, RegisteredProvider>(),
    providerOptions: new Map<string, PluginV2ProviderOptions>(),
    editdisplay: new Set<EditFunction>(),
    editoutput: new Set<EditFunction>(),
    editprocess: new Set<EditFunction>(),
    editinput: new Set<EditFunction>(),
    replacerbeforeRequest: new Set<ReplacerFunction>(),
    replacerafterRequest: new Set<(content: string, type: string) => string | Promise<string>>(),
    chatOutput: new Set<ChatOutputListener>(),
    unload: new Set<() => void | Promise<void>>(),
    loaded: false
}
const pluginParticipationRegistries = {
    providers: 'reported',
    providerOptions: 'reported',
    editdisplay: 'outside-route',
    editoutput: 'reported',
    editprocess: 'reported',
    editinput: 'outside-route',
    replacerbeforeRequest: 'reported',
    replacerafterRequest: 'reported',
    chatOutput: 'reported',
    unload: 'outside-route',
    loaded: 'outside-route',
} satisfies Record<keyof typeof pluginV2, 'reported' | 'outside-route'>

function selectedProvider(id: string) {
    const custom = id === 'custom'
    if (!custom && (typeof id !== 'string' || !id.startsWith('pluginmodel:::'))) return
    const name = custom ? getDatabase().currentPluginProvider ?? '' : id.slice('pluginmodel:::'.length)
    const registered = !pluginsOffForThisStart && pluginV2.providers.has(name)
    const model = registered && !custom ? customV3ProviderMetaStore.find(model => model.id === id) : undefined
    return { name, registered, model }
}

function captureProvider(id: string): NativePluginParticipation['requestProvider'] {
    const selected = selectedProvider(id)
    if (!selected) return
    const { name, registered, model } = selected
    return { name, registered, ...(model && { model: structuredClone(model) }) }
}

function providerTokenizer(name: string): { tokenizer?: string } {
    const tokenizer: unknown = pluginV2.providerOptions.get(name)?.tokenizer
    return tokenizer == null ? {} : { tokenizer: typeof tokenizer === 'string' ? tokenizer : tokenizer ? 'none' : '' }
}

function captureBaseProvider(id: string): NativePluginParticipation['provider'] {
    const provider = captureProvider(id)
    return provider && { ...provider, ...(provider.registered && providerTokenizer(provider.name)) }
}

// The `custom` model can change its provider while a send runs.
function captureTokenizers(): NonNullable<NativePluginParticipation['tokenizers']> {
    if (pluginsOffForThisStart) return []
    return [...pluginV2.providers.keys()].map(name => ({ name, registered: true, ...providerTokenizer(name) }))
        .filter(provider => 'tokenizer' in provider)
}

// Request targets outside the base model need only the wrapper name, registration and model flags.
function captureTargetProviders(ids: string[], base?: string, request?: string): NonNullable<NativePluginParticipation['auxProviders']> {
    const providers: NonNullable<NativePluginParticipation['auxProviders']> = []
    for (const id of new Set(ids)) {
        if (id === base || id === request) continue
        const entry = selectedProvider(id)
        if (!entry) continue
        const { name, registered, model } = entry
        const flags = Array.isArray(model?.flags) ? [...model.flags] : []
        providers.push({ name, registered, ...(model && { model: { id: model.id, flags } }) })
    }
    return providers
}

function captureAuxProviders(...modes: ModelModeExtended[]): NonNullable<NativePluginParticipation['auxProviders']> {
    const db = getDatabase()
    const ids: string[] = []
    for (const mode of modes) {
        const separate = db?.seperateModelsForAxModels && db.seperateModels?.[mode]
        const selected = separate || (mode === 'model' ? db?.aiModel : db?.subModel)
        const configured = db?.fallbackModels?.[mode]
        const fallback = Array.isArray(configured) ? configured : []
        ids.push(fallback[0] || selected)
        for (let i = 1; i < fallback.length; i++) ids.push(fallback[i])
    }
    return captureTargetProviders(ids)
}

export function capturePluginParticipation(auxMode?: ModelModeExtended, requestModel?: string,
    fallbackModels?: string[], nestedRequests = false): NativePluginParticipation {
    const count = (registry: {
        [Key in keyof typeof pluginParticipationRegistries]:
            typeof pluginParticipationRegistries[Key] extends 'reported' ? Key : never
    }[keyof typeof pluginParticipationRegistries]) => pluginsOffForThisStart ? 0 : pluginV2[registry].size
    // Compared with the stored `mcp.url`, so in the form the store keeps text.
    const mcpIds = prepareNativePersistenceValue([...registeredCustomPluginMCPs.keys()], 'plugin MCP ids')
    const baseModel = getDatabase()?.aiModel
    const provider = captureBaseProvider(baseModel)
    const selected = fallbackModels?.[0] ? undefined : requestModel
    const requestProvider = selected && selected !== baseModel && captureProvider(selected)
    const fallbackProviders = fallbackModels?.length ? captureTargetProviders(fallbackModels, baseModel, selected) : undefined
    const auxProviders = auxMode && captureAuxProviders(auxMode)
    const scriptProviders = nestedRequests && captureAuxProviders('model', 'submodel', 'memory', 'emotion', 'otherAx', 'translate')
    const viewProviders = nestedRequests && captureAuxProviders('emotion', 'submodel')
    const tokenizers = captureTokenizers()

    return {
        settled: pluginsOffForThisStart || pluginsStarted(),
        editProcess: count('editprocess'),
        editOutput: count('editoutput'),
        replacerBeforeRequest: count('replacerbeforeRequest'),
        replacerAfterRequest: count('replacerafterRequest'),
        chatOutput: count('chatOutput'),
        bodyIntercepters: pluginsOffForThisStart ? 0 : bodyIntercepterStore.length,
        ...(mcpIds.length ? { mcpIds } : {}),
        ...(provider && { provider }),
        ...(requestProvider && { requestProvider }),
        ...(fallbackProviders?.length && { fallbackProviders }),
        ...(auxProviders?.length && { auxProviders }),
        ...(scriptProviders && scriptProviders.length && { scriptProviders }),
        ...(viewProviders && viewProviders.length && { viewProviders }),
        ...(tokenizers.length && { tokenizers }),
    }
}

export const allowedDbKeys = [
    'characters',
    'modules',
    'enabledModules',
    'moduleIntergration',
    'pluginV2',
    'personas',
    'plugins',
    'pluginCustomStorage',
    'temperature',
    'askRemoval',
    'maxContext',
    'maxResponse',
    'frequencyPenalty',
    'PresensePenalty',
    'theme',
    'textTheme',
    'lineHeight',
    'seperateModelsForAxModels',
    'seperateModels',
    'customCSS',
    'guiHTML',
    'colorSchemeName',
    'selectedPersona',
    'characterOrder'
]

export function applyPreparedPluginDatabaseUpdate(
    database: Record<string, unknown>,
    lite: boolean,
): void {
    assertPersistentMutationAllowed()
    const db = getDatabase()
    // The compatibility path has no calling plugin, so nothing it writes gains
    // an owner it did not already have.
    applyPluginDatabaseUpdate(db, database, allowedDbKeys, UNOWNED_PLUGIN_OWNER)
    if (lite) DBState.db = db
    else setDatabase(db)
}

type PluginScriptMode = 'display' | 'output' | 'input' | 'process' | ScriptMode

function resolvePluginScriptMode(name: PluginScriptMode): ScriptMode {
    switch (name) {
        case 'display':
        case 'editdisplay':
            return 'editdisplay'
        case 'output':
        case 'editoutput':
            return 'editoutput'
        case 'input':
        case 'editinput':
            return 'editinput'
        case 'process':
        case 'editprocess':
            return 'editprocess'
        default:
            throw new Error(`script handler named ${name} not found`)
    }
}

export const getV2PluginAPIs = () => {
    return {
        risuFetch: globalFetch,
        nativeFetch: fetchNative,
        getArg: (arg: string) => {
            const db = getDatabase()
            const [name, realArg] = arg.split('::')
            for (const plugin of db.plugins) {
                if (plugin.name === name) {
                    return plugin.realArg[realArg]
                }
            }
        },
        addRisuScriptHandler: (name: PluginScriptMode, func: EditFunction) => {
            pluginV2[resolvePluginScriptMode(name)].add(func)
        },
        removeRisuScriptHandler: (name: PluginScriptMode, func: EditFunction) => {
            pluginV2[resolvePluginScriptMode(name)].delete(func)
        },
        addRisuReplacer: (name: string, func: ReplacerFunction) => {
            if (pluginV2['replacer' + name]) {
                pluginV2['replacer' + name].add(func)
            }
            else {
                throw (`replacer handler named ${name} not found`)
            }
        },
        removeRisuReplacer: (name: string, func: ReplacerFunction) => {
            if (pluginV2['replacer' + name]) {
                pluginV2['replacer' + name].delete(func)
            }
            else {
                throw (`replacer handler named ${name} not found`)
            }
        },
        setArg: (arg: string, value: string | number) => {
            assertPersistentMutationAllowed()
            const db = getDatabase();
            const [name, realArg] = arg.split("::");
            for (const plugin of db.plugins) {
                if (plugin.name === name) {
                    plugin.realArg[realArg] = value;
                }
            }
        },
        loadPlugins: loadPluginsFromPlugin,
        readImage: (path:string, options?: BlobReadOptions) => {
            if(path.startsWith('assets/')){
                //trim assets/ prefix temporarily
                path = path.slice(7);
            }
            if(path.includes('/') || path.includes('\\')){
                throw new Error("readImage path cannot contain '/' or '\\' for security reasons, except assets/ prefix.");
            }
            //re-add assets/ prefix
            return readImage('assets/' + path, options);
        },
        saveAsset: (data:Uint8Array) => {
            return saveAsset(data);
        },

    }
}

// Handlers registered through the shared registry have no per-plugin unload hook,
// so every load starts by draining the previous generation.
export async function resetPluginRuntimeRegistry(
    isCurrent: () => boolean = () => true,
) {
    if (pluginV2.loaded) {
        if (!await runPluginUnloadCallbacks(
            pluginV2.unload,
            isCurrent,
            pluginLoadReentrancy,
        )) return

        if (!isCurrent()) return
        pluginV2.providers.clear()
        pluginV2.providerOptions.clear()
        customProviderStore.set([])
        customV3ProviderMetaStore.splice(0)
        pluginV2.replacerbeforeRequest.clear()
        pluginV2.replacerafterRequest.clear()
        pluginV2.editdisplay.clear()
        pluginV2.editoutput.clear()
        pluginV2.editprocess.clear()
        pluginV2.editinput.clear()
        pluginV2.chatOutput.clear()
    }

    if (!isCurrent()) return
    pluginV2.loaded = true
    markBootSuspect(null)
}

export async function translatorPlugin(text: string, from: string, to: string) {
    return false
}

export async function pluginProcess(arg: {
    prompt_chat: OpenAIChat,
    temperature: number,
    max_tokens: number,
    presence_penalty: number
    frequency_penalty: number
    bias: { [key: string]: string }
} | {}) {
    return {
        success: false,
        content: language.pluginProviderNotFound
    }
}

// Answers to plugin-requested installs and replacements last until the app restarts.
const declinedPluginRequests = new Set<string>()
const carriedPluginApprovals = new Set<string>()
const pendingPluginRequests = new Map<string, Promise<boolean>>()

function canonicalPluginJson(value: unknown): string {
    if (Array.isArray(value)) return `[${value.map(canonicalPluginJson).join(',')}]`
    if (value && typeof value === 'object') {
        return `{${Object.keys(value).sort().flatMap(key => {
            const entry = (value as Record<string, unknown>)[key]
            return entry === undefined ? [] : [`${JSON.stringify(key)}:${canonicalPluginJson(entry)}`]
        }).join(',')}}`
    }
    return JSON.stringify(value) ?? 'null'
}

async function sha256Hex(text: string): Promise<string> {
    const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(text))
    return Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, '0')).join('')
}

// An answer covers one requester, one submitted record and the script it replaces (null for an install).
async function pluginRequestKey(requester: string, plugin: RisuPlugin, replacedScript: string | null): Promise<string> {
    return JSON.stringify([requester, plugin.name, await sha256Hex(canonicalPluginJson(plugin)), replacedScript === null ? null : await sha256Hex(replacedScript)])
}

/**
 * Asks before a plugin installs a plugin or replaces an installed plugin's script.
 * Returns the approved records; `installPlugin` approvals carry over once to the next matching `setDatabase`.
 */
export async function handlePluginInstallViaPlugin(plugins: RisuPlugin[], requester: string, source: 'installPlugin' | 'setDatabase'){
    const approved: RisuPlugin[] = []
    const seen = new Set<string>()
    for (const plugin of plugins) {
        if (plugin?.version !== '3.0' || typeof plugin.name !== 'string' || plugin.name === '*' || seen.has(plugin.name)) continue
        seen.add(plugin.name)
        const installedPlugins: RisuPlugin[] = DBState.db.plugins ?? []
        const installed = installedPlugins.find(value => value.name === plugin.name)
        if (installed && installed.script === plugin.script) continue
        const key = await pluginRequestKey(requester, plugin, installed ? installed.script : null)
        if (declinedPluginRequests.has(key)) continue
        if (source === 'setDatabase' && carriedPluginApprovals.delete(key)) {
            approved.push(plugin)
            continue
        }
        let request = pendingPluginRequests.get(key)
        if (!request) {
            const installedName = (name: string) => {
                const record = installedPlugins.find(value => value.name === name)
                return record ? record.displayName ?? record.name : name
            }
            const messages = language.risuNest.plugins
            const message = !installed
                ? messages.installViaPlugin.replace('{source}', () => installedName(requester)).replaceAll('{plugin}', () => plugin.name)
                : requester === plugin.name
                    ? messages.replaceSelfViaPlugin.replaceAll('{plugin}', () => installedName(plugin.name))
                    : messages.replaceViaPlugin.replace('{source}', () => installedName(requester)).replaceAll('{plugin}', () => installedName(plugin.name))
            request = alertConfirm(message).then(confirmed => {
                if (!confirmed) declinedPluginRequests.add(key)
                return confirmed
            }).finally(() => pendingPluginRequests.delete(key))
            pendingPluginRequests.set(key, request)
        }
        if (!await request) continue
        if (source === 'installPlugin') carriedPluginApprovals.add(key)
        approved.push(plugin)
    }
    return approved
}
