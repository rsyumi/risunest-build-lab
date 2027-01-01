import { isTauri } from '../platform'
import { selectDomFiles } from '../storage/fileSelection'
import type { PreparedNativeTriggerJsonContent } from '../storage/nativeFileJobs'
import { isTriggerArray } from './triggerJson'
import type { triggerscript } from './triggers'

function parseTriggers(text: string): triggerscript[] {
    const items: unknown = JSON.parse(text)
    return isTriggerArray(items) ? items : []
}

export async function importTriggers(): Promise<triggerscript[]> {
    try {
        if (!isTauri) {
            const [file] = await selectDomFiles({ accept: '.json' })
            return file ? parseTriggers(await file.text()) : []
        }
        const { importNativeEditorJsonFromPicker } = await import('../storage/nativeEditorJsonImportRoute')
        let result: triggerscript[] = []
        await importNativeEditorJsonFromPicker<triggerscript>({
            destination: 'triggerJson', label: 'Triggers', extensions: ['json'],
            operationKey: `trigger-editor-import:${crypto.randomUUID()}`,
            limitCode: 'native-trigger-import-limit',
            parseCompatibility: bytes => parseTriggers(new TextDecoder().decode(bytes)),
            map: content => (content as PreparedNativeTriggerJsonContent).nativeMapping.triggers,
        }, async items => { result = items })
        return result
    } catch (error) {
        if (!(error instanceof DOMException && error.name === 'AbortError')) {
            console.error('Import error:', error)
        }
        return []
    }
}
