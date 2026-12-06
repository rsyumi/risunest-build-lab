import { save } from '@tauri-apps/plugin-dialog'
import { alertError } from '../alert'
import { language } from '../../lang'
import { normalizeDownloadFileName } from '../downloadFileName'
import { isTauriAndroid, isTauriDesktop, isTauriIOS } from '../platform'
import { runNativeContentExport } from './nativeContentExportPicker'
import { runNativeAllChatsExport, type NativeChatExportScope } from './nativeFileJobs'
import { getPersistentDataRuntime, getPersistentStorageAuthorityEpoch } from './persistentDataRuntime.svelte'
import { alertPartialDestinationWarning } from './risuSaveFileRoute'

export async function exportNativeAllChatsFromPicker(
    characterId: string,
    fileName: string,
    authorityEpoch: number,
    scope: NativeChatExportScope = {},
): Promise<boolean> {
    const suggestedName = normalizeDownloadFileName(fileName)
    try {
        const result = await runNativeContentExport({
            suggestedName,
            flushReason: scope.conversationId === undefined ? 'export-all-chats' : 'export-chat',
            androidSourceKind: scope.format === 'txt' ? 'download' : undefined,
            chooseDestination: () => save({ defaultPath: suggestedName }),
        }, {}, {
            isDesktop: () => isTauriDesktop,
            isAndroid: () => isTauriAndroid,
            isIOS: () => isTauriIOS,
            runtime: getPersistentDataRuntime,
        }, 'inline', (flow, options) => {
            if (getPersistentStorageAuthorityEpoch() !== authorityEpoch) {
                throw new Error(language.risuSaveRevisionConflict)
            }
            return runNativeAllChatsExport({
                characterId,
                ...scope,
                destination: flow.destination,
                expectedRevision: flow.expectedRevision,
            }, options)
        })
        return Boolean(result)
    } catch (error) {
        if (!(error instanceof DOMException) || error.name !== 'AbortError') throw error
        alertPartialDestinationWarning(error, language.screenshotPartialDestinationMayRemain, alertError)
        return false
    }
}
