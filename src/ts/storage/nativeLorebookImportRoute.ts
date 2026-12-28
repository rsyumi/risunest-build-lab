import type { loreBook } from './database.svelte'
import { importNativeEditorJsonFromPicker } from './nativeEditorJsonImportRoute'
import type { PreparedNativeLorebookJsonContent } from './nativeFileJobs'

export function importNativeLorebookFromPicker(
    append: (entries: loreBook[], signal: AbortSignal) => Promise<void>,
    parseCompatibility: (data: Uint8Array) => loreBook[],
    multiple = false,
): Promise<void> {
    return importNativeEditorJsonFromPicker({
        destination: 'lorebookJson', label: 'Lorebook', extensions: ['json', 'lorebook'],
        operationKey: multiple ? 'module-lorebook-import' : 'lorebook-editor-import', multiple,
        limitCode: 'native-lorebook-import-limit', parseCompatibility,
        map: content => (content as PreparedNativeLorebookJsonContent).nativeMapping.entries,
    }, append)
}
