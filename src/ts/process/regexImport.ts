import { alertError } from '../alert'
import { isTauri } from '../platform'
import type { customscript } from '../storage/database.svelte'
import { selectSingleFile } from '../util'

export async function importRegex(existing?: customscript[]): Promise<customscript[]> {
    const scripts = existing ?? []
    const append = (incoming: customscript[]) => {
        for (const script of incoming) scripts.push(script)
    }
    if (isTauri) {
        try {
            const { importNativeRegexFromPicker } = await import('../storage/nativeEditorJsonImportRoute')
            await importNativeRegexFromPicker(async incoming => append(incoming), parseRegexFile)
        } catch (error) {
            if (!(error instanceof DOMException && error.name === 'AbortError')) {
                alertError(error && typeof error === 'object' && 'code' in error && error.code === 'invalid-regex-file'
                    ? 'File invaid or corrupted' : error)
            }
        }
        return scripts
    }
    const filedata = (await selectSingleFile(['json']))?.data
    if (!filedata) return scripts
    try {
        append(parseRegexFile(filedata))
    } catch (error) {
        alertError(error)
    }
    return scripts
}

function parseRegexFile(bytes: Uint8Array): customscript[] {
    const imported = JSON.parse(Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength).toString('utf-8'))
    if (imported.type !== 'regex' || !imported.data) {
        alertError('File invaid or corrupted')
        return []
    }
    const datas = imported.data
    if (Array.isArray(datas)) return datas
    const scripts: customscript[] = []
    for (const script of datas) scripts.push(script)
    return scripts
}
