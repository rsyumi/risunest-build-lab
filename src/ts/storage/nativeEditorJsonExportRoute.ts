import { isTauriAndroid, isTauriIOS } from '../platform'
import { reserveAndroidSafDestination, withAndroidSafDestination } from './androidSafBridge'
import { save } from './fileSelection'
import { stageNativeDownload } from './nativeDownloadHandoff'
import { runSharedNativeFileOperation } from './nativeFileJobManager'
import { runNativeEditorJsonExport, type NativeCharacterCharxExportDestination } from './nativeFileJobs'

export function exportNativeEditorJson(
    format: 'lorebook' | 'regex' | 'trigger',
    suggestedName: string,
    dataJson: string,
): Promise<boolean> {
    return runSharedNativeFileOperation('export', `editor-json-export:${crypto.randomUUID()}`, async context => {
        const { signal, onStatus } = context
        signal.throwIfAborted()
        let destination: NativeCharacterCharxExportDestination
        if (isTauriAndroid) {
            const reservation = await reserveAndroidSafDestination(suggestedName, 'download', signal)
            destination = { type: 'androidSaf', suggestedName, reservation }
        } else if (isTauriIOS) {
            destination = { type: 'iosFiles', suggestedName }
        } else {
            const path = await save({ defaultPath: suggestedName })
            if (!path) return false
            destination = { type: 'desktopPath', path }
        }
        return withAndroidSafDestination(destination.type === 'androidSaf' ? destination.reservation : undefined, async () => {
            context.protect()
            signal.throwIfAborted()
            const source = await stageNativeDownload(dataJson, signal)
            try {
                await runNativeEditorJsonExport({ format, sourcePath: source.path, destination }, { signal, onStatus })
                return true
            } finally {
                await source.release().catch(error => console.error('Editor export cleanup failed', error))
            }
        })
    }, { format: 'content', protectAfterPicker: true })
}
