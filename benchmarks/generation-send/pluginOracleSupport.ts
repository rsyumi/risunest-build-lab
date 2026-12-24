import { executePluginV3, getV3PluginInstance, loadV3Plugins, type RisuaiAPIV3 } from '../../src/ts/plugins/apiV3/v3.svelte'
import type { OpenAIChat } from '../../src/ts/process/index.svelte'
import type { RisuPlugin } from '../../src/ts/plugins/plugins.svelte'
import { localforageInstance } from '../../src/ts/plugins/localforage.testSupport'
import { createLocalPluginPermissionStore, installPluginPermissionStore } from '../../src/ts/storage/nativePluginPermissions'

const plugin: RisuPlugin = {
    name: 'synthetic-provider-oracle', version: '3.0', enabled: true, script: '',
    realArg: {}, arguments: {}, customLink: [], argMeta: {},
}

export async function loadSyntheticPlugin(denied = false) {
    const permissions = createLocalPluginPermissionStore(() => localforageInstance(new Map()) as unknown as LocalForage)
    const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(plugin.script))
    const hash = Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, '0')).join('')
    for (const permission of denied ? ['replacer'] : ['provider', 'replacer']) {
        await permissions.grant(hash, permission)
        await permissions.recordGrant(plugin.name, permission, Date.now())
    }
    installPluginPermissionStore(permissions)
    await executePluginV3(plugin)
    return Reflect.get(getV3PluginInstance(plugin.name)!.host, 'apiFactory') as RisuaiAPIV3
}

export async function unloadSyntheticPlugin() {
    await loadV3Plugins([])
    installPluginPermissionStore(null)
}

export type SubrequestPlugin = 'replacers' | 'hooks' | 'provider' | 'stream' | 'throw'

export async function recordSubrequestPlugin(plugin: SubrequestPlugin, retryProvider = false) {
    const api = await loadSyntheticPlugin()
    const tape: { kind: string; mode: string; input: unknown; output?: unknown; error?: string }[] = []
    // Snapshot at callback time. The TS retry loop reuses messages and the transport may mutate the body.
    function record<T>(kind: string, mode: string, input: unknown, output: T): T {
        tape.push(JSON.parse(JSON.stringify({ kind, mode, input, output })))
        return output
    }
    await api.addRisuReplacer('beforeRequest', (input: OpenAIChat[], mode: string) => {
        if (plugin === 'throw' && mode !== 'model') {
            const error = 'Synthetic before failure'
            tape.push({ kind: 'before', mode, input, error })
            throw new Error(error)
        }
        return record('before', mode, input, mode === 'model' ? input :
            input.map((message, index) => index === 0 ? { ...message, content: message.content + '!' } : message))
    })
    await api.addRisuReplacer('afterRequest', (input: string, mode: string) =>
        record('after', mode, input, mode === 'model' ? input : input + '!'))
    if (plugin === 'hooks') {
        await api.registerBodyIntercepter((input, label) => record('body', label, input, { ...input, synthetic: true }))
    }
    if (plugin === 'provider') {
        await api.addProvider('synthetic', async input => {
            const success = !retryProvider
            retryProvider = false
            const content = success ? 'Synthetic summary A.' : 'Temporary failure'
            return record('provider', input.mode, input, { success, content })
        })
    }
    if (plugin === 'stream') {
        await api.addProvider('synthetic', async input => {
            const chunks = ['Synthetic ', 'summary A.']
            record('provider', input.mode, input, { success: true, chunks })
            return { success: true, content: new ReadableStream<string>({ start(controller) {
                for (const chunk of chunks) controller.enqueue(chunk)
                controller.close()
            } }) }
        })
    }
    return tape
}
