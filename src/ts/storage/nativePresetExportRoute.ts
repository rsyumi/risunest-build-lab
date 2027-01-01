import { save } from './fileSelection'
import { stageNativeDownload } from './nativeDownloadHandoff'
import { isTauriDesktop, isTauriAndroid, isTauriIOS } from '../platform'
import { normalizeDownloadFileName } from '../downloadFileName'
import { getPersistentDataRuntime } from './persistentDataRuntime.svelte'
import { withPersistentRevisionLease } from './persistentRecordIterator'
import { readPersistentPresetBody } from './presetWorkingSetOperations'
import { NativeFileJobError, runNativePresetExport, type NativeFileJobOptions, type NativePresetExportInput } from './nativeFileJobs'
import { runNativeContentExport, type NativeContentExportPickerDependencies } from './nativeContentExportPicker'
import type { botPreset } from './database.svelte'

interface NativePresetExportDependencies extends NativeContentExportPickerDependencies {
    chooseDestination(name: string, format: 'json' | 'risup'): Promise<string | null>
    readPreset(index: number): Promise<botPreset>
    runExport: typeof runNativePresetExport
    stage(bytes: Uint8Array, signal?: AbortSignal): Promise<{ path: string; release(): Promise<void> }>
}

const productionDependencies: NativePresetExportDependencies = {
    isDesktop: () => isTauriDesktop,
    isAndroid: () => isTauriAndroid,
    isIOS: () => isTauriIOS,
    runtime: getPersistentDataRuntime,
    chooseDestination: (name, format) => save({
        defaultPath: name,
        filters: [{ name: format === 'json' ? 'JSON preset' : 'Risu preset', extensions: [format] }],
    }),
    readPreset: async index => withPersistentRevisionLease(
        await getPersistentDataRuntime().store.acquireCurrentRevision(),
        reader => readPersistentPresetBody(reader, reader.revision, index),
    ),
    runExport: runNativePresetExport,
    stage: stageNativeDownload,
}

export function redactPresetForExport(preset: botPreset): botPreset {
    return { ...preset, openAIKey: '', forceReplaceUrl: '', forceReplaceUrl2: '', proxyKey: '', textgenWebUIStreamURL: '', textgenWebUIBlockingURL: '' }
}

export async function exportNativePresetFromPicker(
    input: {
        presetIndex: number
        preset: botPreset
        format: 'json' | 'risup'
        assertIdentity(): void
        encodeFallback(preset: botPreset): Promise<Uint8Array>
    },
    options: NativeFileJobOptions = {},
    dependencies: NativePresetExportDependencies = productionDependencies,
): Promise<{ data: botPreset; published: boolean } | undefined> {
    if (!dependencies.isDesktop() && !dependencies.isAndroid() && !dependencies.isIOS?.()) return undefined
    input.assertIdentity()
    const suggestedName = normalizeDownloadFileName(`${input.preset.name}_preset.${input.format}`)
    let selectedData = redactPresetForExport(input.preset)
    const result = await runNativeContentExport({
        suggestedName,
        flushReason: 'native-preset-export',
        chooseDestination: () => dependencies.chooseDestination(suggestedName, input.format),
    }, options, dependencies, 'inline', async (flow, options) => {
        input.assertIdentity()
        const presetId = input.preset.id
        if (typeof presetId !== 'string' || !presetId) throw new Error('Native preset export requires a stable identity')
        const request: NativePresetExportInput = {
            presetIndex: input.presetIndex, presetId, destination: flow.destination, format: input.format,
        }
        try {
            await dependencies.runExport(request, options)
        } catch (error) {
            if (!(error instanceof NativeFileJobError) || error.code !== 'native-preset-export-declined') throw error
            input.assertIdentity()
            const pinned = await dependencies.readPreset(input.presetIndex)
            input.assertIdentity()
            if (pinned.id !== presetId) throw new Error('Preset identity changed before compatibility export')
            selectedData = redactPresetForExport(pinned)
            const bytes = await input.encodeFallback(selectedData)
            options.signal?.throwIfAborted()
            const staged = await dependencies.stage(bytes, options.signal)
            try {
                input.assertIdentity()
                await dependencies.runExport({ ...request, compatibilitySourcePath: staged.path }, options)
            } finally {
                await staged.release().catch(error => console.error('Preset export cleanup failed', error))
            }
        }
        return { data: selectedData, published: true }
    }).catch(error => {
        if (!options.signal?.aborted && error instanceof DOMException && error.name === 'AbortError') {
            return { data: selectedData, published: false }
        }
        throw error
    })
    return result === null ? { data: selectedData, published: false } : result
}
