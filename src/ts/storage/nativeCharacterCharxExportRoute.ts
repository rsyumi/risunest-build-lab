import { prepareCharacterPortraitRendition } from './characterPortraitRendition'
import { save } from './fileSelection'

import { isTauriIOS, isTauriAndroid, isTauriDesktop } from '../platform'
import type { CharacterDetail, PersistentRevisionLease } from './persistentDataStore'
import { getPersistentDataStore } from './persistentDataStoreFactory'
import { readPinnedCharacterDetail } from './persistentRecordIterator'
import {
    runNativeCharacterExportWithFallback,
    runNativeCharacterCharxExport,
    type NativeCharacterCharxExportInput,
    type NativeFileJobOptions,
    type NativeFileJobResult,
} from './nativeFileJobs'
import { getPersistentDataRuntime } from './persistentDataRuntime.svelte'
import {
    runNativeContentExport,
    withNativeContentExportPin,
    type NativeContentExportPickerDependencies,
} from './nativeContentExportPicker'

interface NativeCharacterCharxPickerInput {
    characterId: string
    suggestedName: string
    container?: 'appended-charx-jpeg'
    projectCharacter(character: CharacterDetail): {
        card: Record<string, unknown>
        module: Record<string, unknown>
    }
}

interface NativeCharacterCharxExportRuntime {
    readonly revision: number
    flushPendingData(reason: string): Promise<void>
}

interface NativeCharacterCharxExportRouteDependencies {
    isDesktop(): boolean
    isAndroid(): boolean
    isIOS?(): boolean
    reserveAndroidDestination?: NativeContentExportPickerDependencies['reserveAndroidDestination']
    chooseDestination(
        suggestedName: string,
        container: NativeCharacterCharxPickerInput['container'],
    ): Promise<string | null>
    runtime(): NativeCharacterCharxExportRuntime
    acquireCurrentRevision(): Promise<PersistentRevisionLease>
    preparePortrait?: typeof prepareCharacterPortraitRendition
    runExport(
        input: NativeCharacterCharxExportInput,
        options?: NativeFileJobOptions,
    ): Promise<NativeFileJobResult>
}

const productionDependencies: NativeCharacterCharxExportRouteDependencies = {
    isDesktop: () => isTauriDesktop,
    isAndroid: () => isTauriAndroid,
    isIOS: () => isTauriIOS,
    chooseDestination: (suggestedName, container) =>
        save({
            defaultPath: suggestedName,
            filters: [
                container === 'appended-charx-jpeg'
                    ? { name: 'CharX JPEG', extensions: ['jpeg'] }
                    : { name: 'CharX', extensions: ['charx'] },
            ],
        }),
    runtime: getPersistentDataRuntime,
    acquireCurrentRevision: () => getPersistentDataStore().acquireCurrentRevision(),
    preparePortrait: prepareCharacterPortraitRendition,
    runExport: runNativeCharacterCharxExport,
}

export async function exportNativeCharacterCharxFromPicker(
    input: NativeCharacterCharxPickerInput,
    options: NativeFileJobOptions = {},
    dependencies: NativeCharacterCharxExportRouteDependencies = productionDependencies,
): Promise<NativeFileJobResult | null | undefined> {
    return runNativeContentExport({
        suggestedName: input.suggestedName,
        flushReason: 'native-character-charx-export',
        chooseDestination: name => dependencies.chooseDestination(name, input.container),
    }, options, dependencies, 'dialog', async (flow, options) => {
        const request = {
            characterId: input.characterId,
            destination: flow.destination,
            ...(input.container ? { container: input.container } : {}),
        }
        const preparePortrait = input.container ? dependencies.preparePortrait : undefined
        return runNativeCharacterExportWithFallback(options.signal, project => {
            if (!project && !preparePortrait) return dependencies.runExport(request, options)
            return withNativeContentExportPin(dependencies.acquireCurrentRevision, async (reader, lease) => {
                const character = await readPinnedCharacterDetail(reader, input.characterId)
                const rendition = await preparePortrait?.(character, reader, 'appended-charx-jpeg', options.signal)
                try {
                    return await dependencies.runExport({
                        ...request,
                        lease,
                        ...(rendition ? { portraitRendition: rendition.descriptor } : {}),
                        ...(project ? input.projectCharacter(character) : {}),
                    }, options)
                } finally { await rendition?.release() }
            })
        })
    })
}
