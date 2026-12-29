import { prepareCharacterPortraitRendition } from './characterPortraitRendition'
import { save } from './fileSelection'

import { isTauriIOS, isTauriAndroid, isTauriDesktop } from '../platform'
import type { CharacterDetail, PersistentRevisionLease } from './persistentDataStore'
import { getPersistentDataStore } from './persistentDataStoreFactory'
import { readPinnedCharacterDetail } from './persistentRecordIterator'
import {
    runNativeCharacterExportWithFallback,
    runNativeCharacterCardExport,
    type NativeCharacterCardExportInput,
    type NativeFileJobOptions,
    type NativeFileJobResult,
} from './nativeFileJobs'
import { getPersistentDataRuntime } from './persistentDataRuntime.svelte'
import {
    runNativeContentExport,
    withNativeContentExportPin,
    type NativeContentExportPickerDependencies,
} from './nativeContentExportPicker'

interface NativeCharacterCardPickerInput {
    characterId: string
    suggestedName: string
    format: NativeCharacterCardExportInput['format']
    projectCharacter(character: CharacterDetail): Record<string, unknown>
}

interface NativeCharacterCardExportRuntime {
    readonly revision: number
    flushPendingData(reason: string): Promise<void>
}

interface NativeCharacterCardExportRouteDependencies {
    isDesktop(): boolean
    isAndroid(): boolean
    isIOS?(): boolean
    reserveAndroidDestination?: NativeContentExportPickerDependencies['reserveAndroidDestination']
    chooseDestination(
        suggestedName: string,
        format: NativeCharacterCardPickerInput['format'],
    ): Promise<string | null>
    runtime(): NativeCharacterCardExportRuntime
    acquireCurrentRevision(): Promise<PersistentRevisionLease>
    preparePortrait?: typeof prepareCharacterPortraitRendition
    runExport(
        input: NativeCharacterCardExportInput,
        options?: NativeFileJobOptions,
    ): Promise<NativeFileJobResult>
}

const productionDependencies: NativeCharacterCardExportRouteDependencies = {
    isDesktop: () => isTauriDesktop,
    isAndroid: () => isTauriAndroid,
    isIOS: () => isTauriIOS,
    chooseDestination: (suggestedName, format) =>
        save({
            defaultPath: suggestedName,
            filters: [
                {
                    name:
                        format === 'json-card'
                            ? 'JSON character card'
                            : 'PNG character card',
                    extensions: [format === 'json-card' ? 'json' : 'png'],
                },
            ],
        }),
    runtime: getPersistentDataRuntime,
    acquireCurrentRevision: () => getPersistentDataStore().acquireCurrentRevision(),
    preparePortrait: prepareCharacterPortraitRendition,
    runExport: runNativeCharacterCardExport,
}

export async function exportNativeCharacterCardFromPicker(
    input: NativeCharacterCardPickerInput,
    options: NativeFileJobOptions = {},
    dependencies: NativeCharacterCardExportRouteDependencies = productionDependencies,
): Promise<NativeFileJobResult | null | undefined> {
    return runNativeContentExport({
        suggestedName: input.suggestedName,
        flushReason: 'native-character-card-export',
        chooseDestination: name => dependencies.chooseDestination(name, input.format),
    }, options, dependencies, 'dialog', async (flow, options) => {
        const request = { characterId: input.characterId, destination: flow.destination, format: input.format }
        const preparePortrait = input.format === 'json-card' ? undefined : dependencies.preparePortrait
        return runNativeCharacterExportWithFallback(options.signal, project => {
            if (!project && !preparePortrait) return dependencies.runExport(request, options)
            return withNativeContentExportPin(dependencies.acquireCurrentRevision, async (reader, lease) => {
                const character = await readPinnedCharacterDetail(reader, input.characterId)
                const rendition = await preparePortrait?.(character, reader, 'png-card', options.signal)
                try {
                    return await dependencies.runExport({
                        ...request,
                        lease,
                        ...(rendition ? { portraitRendition: rendition.descriptor } : {}),
                        ...(project ? { metadata: input.projectCharacter(character) } : {}),
                    }, options)
                } finally { await rendition?.release() }
            })
        })
    })
}
