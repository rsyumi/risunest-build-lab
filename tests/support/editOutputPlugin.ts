import { localforageInstance } from '../../src/ts/plugins/localforage.testSupport'

/** Installs a synthetic V3 handler that reads persisted messages through the public plugin API. */
export async function installEditOutputReader(
    target: { characterId: string; conversationId: string },
    edit: (text: string, latest: string) => string | Promise<string>,
) {
    const { createLocalPluginPermissionStore, installPluginPermissionStore } = await import('../../src/ts/storage/nativePluginPermissions')
    const { hasher } = await import('../../src/ts/parser/parser.svelte')
    const v3 = await import('../../src/ts/plugins/apiV3/v3.svelte')
    const plugin = {
        name: 'synthetic-editoutput-reader', version: '3.0', enabled: true, script: '',
        realArg: {}, arguments: {}, customLink: [], argMeta: {},
    } satisfies import('../../src/ts/plugins/plugins.svelte').RisuPlugin
    const permissions = createLocalPluginPermissionStore(() => localforageInstance(new Map()) as unknown as LocalForage)
    const hash = await hasher(new TextEncoder().encode(plugin.script))
    for (const permission of ['db', 'replacer'] as const) {
        await permissions.grant(hash, permission)
        await permissions.recordGrant(plugin.name, permission, Date.now())
    }
    installPluginPermissionStore(permissions)
    await v3.executePluginV3(plugin)
    // The empty script has nothing left to register.
    const frame = document.querySelector<HTMLIFrameElement>('iframe[data-risu-plugin-frame]')
    window.dispatchEvent(new MessageEvent('message', { source: frame?.contentWindow, data: { type: 'SCRIPT_SETTLED' } }))
    const api = Reflect.get(v3.getV3PluginInstance(plugin.name)!.host, 'apiFactory') as import('../../src/ts/plugins/apiV3/v3.svelte').RisuaiAPIV3
    const handler = async (text: string) => {
        const page = await api.queryConversationMessages({ ...target, startIndex: 0, limit: 10 })
        const latest = page?.messages.at(-1)
        if (!latest) throw new Error('No messages in the synthetic conversation')
        return edit(text, latest.data)
    }
    await api.addRisuScriptHandler('editoutput', handler)
    return async () => {
        try {
            await api.removeRisuScriptHandler('editoutput', handler)
            await v3.loadV3Plugins([])
        } finally {
            installPluginPermissionStore(null)
        }
    }
}
