import { save } from './fileSelection'

import { v4 } from 'uuid'
import { isTauriIOS, isTauriAndroid, isTauriDesktop } from '../platform'
import type { RisuModule } from '../process/modules'
import { getDatabase } from './database.svelte'
import {
    NativeFileJobError,
    runNativeModuleCharxExport,
    runNativeRisuModuleExport,
    type NativeFileJobOptions,
    type NativeFileJobResult,
    type NativeModuleCharxExportInput,
} from './nativeFileJobs'
import { getPersistentDataRuntime, getPersistentStorageAuthorityEpoch } from './persistentDataRuntime.svelte'
import type { PersistentRevisionLease } from './persistentDataStore'
import {
    runNativeContentExport,
    withNativeContentExportPin,
    type NativeContentExportPickerDependencies,
    type NativeContentExportRuntime,
} from './nativeContentExportPicker'

interface NativeModuleExportRouteDependencies {
    isDesktop(): boolean
    isAndroid(): boolean
    isIOS?(): boolean
    reserveAndroidDestination?: NativeContentExportPickerDependencies['reserveAndroidDestination']
    chooseDestination(suggestedName: string): Promise<string | null>
    runtime(): NativeContentExportRuntime
    authorityEpoch?(): number
    modules(): RisuModule[]
    acquireCurrentRevision(): Promise<PersistentRevisionLease>
    runExport(
        input: NativeModuleCharxExportInput,
        options?: NativeFileJobOptions,
    ): Promise<NativeFileJobResult>
}

const productionDependencies: NativeModuleExportRouteDependencies = {
    isDesktop: () => isTauriDesktop,
    isAndroid: () => isTauriAndroid,
    isIOS: () => isTauriIOS,
    chooseDestination: (suggestedName) =>
        save({
            defaultPath: suggestedName,
            filters: [{ name: 'Risu module', extensions: ['risum'] }],
        }),
    runtime: getPersistentDataRuntime,
    modules: () => getDatabase().modules,
    acquireCurrentRevision: () => getPersistentDataRuntime().store.acquireCurrentRevision(),
    runExport: runNativeRisuModuleExport,
}

export async function exportNativeModuleRisumFromPicker(
    module: RisuModule,
    options: NativeFileJobOptions = {},
    dependencies: NativeModuleExportRouteDependencies = productionDependencies,
): Promise<NativeFileJobResult | null | undefined> {
    return exportNativeRootModule(module, `${module.name || 'module'}.risum`, 'native-risum-export', options, dependencies)
}

const charxDependencies: NativeModuleExportRouteDependencies = {
    ...productionDependencies,
    chooseDestination: suggestedName => save({
        defaultPath: suggestedName,
        filters: [{ name: 'CharX', extensions: ['charx'] }],
    }),
    authorityEpoch: getPersistentStorageAuthorityEpoch,
    runExport: runNativeModuleCharxExport,
}

export function exportNativeModuleCharxFromPicker(
    module: RisuModule,
    options: NativeFileJobOptions = {},
    dependencies: NativeModuleExportRouteDependencies = charxDependencies,
): Promise<NativeFileJobResult | null | undefined> {
    return exportNativeRootModule(
        module, `${module.name}.module.charx`, 'native-module-charx-export', options, dependencies,
        loadModuleCharxProjector,
    )
}

async function loadModuleCharxProjector() {
    const [{ convertModuleToCharacter }, { createBaseV3 }, { updateLorebooks }] = await Promise.all([
        import('../interchangeability'),
        import('../characterCards'),
        import('../characters'),
    ])
    return (module: RisuModule) => {
        // Loading gives a stored lorebook the current form.
        if (Array.isArray(module.lorebook)) module.lorebook = updateLorebooks(module.lorebook)
        const character = convertModuleToCharacter(module)
        if (!character.image) {
            character.extentions ??= {}
            character.extentions.moduleNoneImage = true
        }
        const card = createBaseV3(character)
        const overlay: RisuModule = {
            name: `${character.name} Module`,
            description: `Module for ${character.name}`,
            id: v4(),
            trigger: card.data.extensions.risuai.triggerscript ?? [],
            regex: card.data.extensions.risuai.customScripts ?? [],
            lorebook: character.globalLore,
            assets: [],
        }
        delete card.data.extensions.risuai.triggerscript
        delete card.data.extensions.risuai.customScripts
        return { card: card as unknown as Record<string, unknown>, module: { ...overlay } }
    }
}

function exportNativeRootModule(
    module: RisuModule,
    suggestedName: string,
    flushReason: string,
    options: NativeFileJobOptions,
    dependencies: NativeModuleExportRouteDependencies,
    loadProjector?: typeof loadModuleCharxProjector,
): Promise<NativeFileJobResult | null | undefined> {
    return runNativeContentExport({
        suggestedName,
        flushReason,
        chooseDestination: name => dependencies.chooseDestination(name),
    }, options, dependencies, 'dialog', async (flow, options) => {
        const moduleIndex = dependencies.modules().findIndex((candidate) => candidate === module)
        if (moduleIndex < 0) throw new Error('Native module export requires the exact root module object')
        const runtime = dependencies.runtime()
        const authorityEpoch = dependencies.authorityEpoch?.()
        const assertAuthority = () => {
            options.signal?.throwIfAborted()
            if (dependencies.authorityEpoch?.() !== authorityEpoch) {
                throw new Error('Library changed while exporting the module')
            }
        }
        await runtime.flushPendingData(flushReason)
        assertAuthority()
        if (dependencies.modules()[moduleIndex] !== module) {
            throw new Error('Native module export identity changed while pinning its revision')
        }
        const request = { moduleIndex, moduleId: module.id, destination: flow.destination }
        try {
            return await dependencies.runExport(request, options)
        } catch (error) {
            if (!loadProjector || !(error instanceof NativeFileJobError) || error.code !== 'native-module-export-declined') throw error
        }
        assertAuthority()
        const project = await loadProjector()
        return withNativeContentExportPin(dependencies.acquireCurrentRevision, async (reader, lease) => {
            const { fields } = await reader.readRootSelection({ fields: ['modules'] })
            assertAuthority()
            const pinned = fields.modules?.[moduleIndex]
            if (dependencies.modules()[moduleIndex] !== module || pinned?.id !== module.id) {
                throw new Error('Module changed before compatibility export')
            }
            return dependencies.runExport({ ...request, lease, ...project(pinned) }, options)
        })
    })
}
