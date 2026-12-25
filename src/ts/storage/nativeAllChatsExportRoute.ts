import { save } from '@tauri-apps/plugin-dialog'
import { alertError } from '../alert'
import { language } from '../../lang'
import { normalizeDownloadFileName } from '../downloadFileName'
import { isTauriAndroid, isTauriDesktop, isTauriIOS } from '../platform'
import { presentContentExportError } from './fileOperationErrorPresentation'
import { runNativeContentExport } from './nativeContentExportPicker'
import { NativeFileJobError, runNativeAllChatsExport, type NativeChatExportScope } from './nativeFileJobs'
import { getPersistentDataRuntime, getPersistentStorageAuthorityEpoch } from './persistentDataRuntime.svelte'
import { hasPartialDestinationWarning } from './risuSaveFileRoute'

export async function exportNativeAllChatsFromPicker(
    characterId: string,
    fileName: string,
    authorityEpoch: number,
    scope: NativeChatExportScope = {},
): Promise<boolean> {
    const suggestedName = normalizeDownloadFileName(fileName)
    const html = scope.format === 'html'
    const startedAt = Date.now()
    try {
        const result = await runNativeContentExport({
            suggestedName,
            flushReason: scope.conversationId === undefined ? 'export-all-chats' : 'export-chat',
            androidSourceKind: scope.format === 'txt' || html ? 'download' : undefined,
            chooseDestination: () => save({ defaultPath: suggestedName }),
        }, {}, {
            isDesktop: () => isTauriDesktop,
            isAndroid: () => isTauriAndroid,
            isIOS: () => isTauriIOS,
            runtime: getPersistentDataRuntime,
        }, html ? 'dialog' : 'inline', (flow, options) => {
            if (getPersistentStorageAuthorityEpoch() !== authorityEpoch) {
                if (html) throw new NativeFileJobError('revision-conflict', language.risuSaveRevisionConflict)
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
        if (html) {
            presentContentExportError(error, startedAt)
            return false
        }
        const cancelled = error instanceof DOMException && error.name === 'AbortError'
        if (hasPartialDestinationWarning(error)) {
            const warning = language.screenshotPartialDestinationMayRemain
            const message = error && typeof error === 'object' && 'message' in error ? String(error.message) : String(error)
            alertError(cancelled ? warning : `${message} ${warning}`)
        } else if (!cancelled) {
            throw error
        }
        return false
    }
}
