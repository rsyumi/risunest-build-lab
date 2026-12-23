import type { triggerscript } from './triggers'
import { language } from 'src/lang'
import { alertError, alertNormal } from '../alert'
import { downloadFile } from '../globalApi.svelte'
import { isTauri } from '../platform'
import { type customscript, type loreBook, getDatabase } from '../storage/database.svelte'

export function exportRegex(scripts?: customscript[]) {
    return exportEditorJson('regex', scripts ?? getDatabase().globalscript)
}

export function exportLorebookEntries(entries: loreBook[]) {
    return exportEditorJson('lorebook', entries)
}

export function exportTriggers(triggers: triggerscript[]) {
    return exportEditorJson('trigger', triggers)
}

async function exportEditorJson(format: 'regex' | 'lorebook' | 'trigger', data: customscript[] | loreBook[] | triggerscript[]) {
    const name = format === 'trigger' ? `triggers-${Date.now()}.json`
        : format === 'regex' ? 'regexscript_export.json' : 'lorebook_export.json'
    try {
        const indent = format === 'trigger' ? 2 : undefined
        if (isTauri) {
            // Capture the selected draft before yielding to the picker or another editor.
            const dataJson = JSON.stringify(data, null, indent)
            const { exportNativeEditorJson } = await import('../storage/nativeEditorJsonExportRoute')
            if (!await exportNativeEditorJson(format, name, dataJson)) return
        } else {
            const file = format === 'trigger' ? data : format === 'regex' ? { type: 'regex', data } : { type: 'risu', ver: 1, data }
            if (!await downloadFile(name, Buffer.from(JSON.stringify(file, null, indent), 'utf-8'))) return
        }
        if (format !== 'trigger') alertNormal(language.successExport)
    } catch (error) {
        const cancelled = error instanceof DOMException && error.name === 'AbortError'
        if (error && typeof error === 'object' && 'warningCodes' in error) {
            const { hasPartialDestinationWarning } = await import('../storage/risuSaveFileRoute')
            if (hasPartialDestinationWarning(error)) {
                const message = 'message' in error ? String(error.message) : String(error)
                const warning = language.screenshotPartialDestinationMayRemain
                alertError(cancelled ? warning : `${message} ${warning}`)
                return
            }
        }
        if (!cancelled) alertError(error)
    }
}
