import { readFile } from '@tauri-apps/plugin-fs'
import type { customscript } from './database.svelte'
import { isTauriMobile } from '../platform'
import { fileAccept } from '../util'
import { open } from './fileSelection'
import { runSharedNativeFileOperation } from './nativeFileJobManager'
import {
    NativeFileJobError, prepareNativeContentImport, type PreparedNativeContent,
    type PreparedNativeRegexJsonContent,
} from './nativeFileJobs'

export function importNativeRegexFromPicker(
    append: (scripts: customscript[], signal: AbortSignal) => Promise<void>,
    parseCompatibility: (data: Uint8Array) => customscript[],
): Promise<void> {
    return importNativeEditorJsonFromPicker({
        destination: 'regexJson', label: 'Regex scripts', extensions: ['json'],
        limitCode: 'native-regex-import-limit', parseCompatibility,
        map: content => (content as PreparedNativeRegexJsonContent).nativeMapping.scripts,
        // Each caller owns its result array; sharing a pending picker would lose the second result.
        operationKey: `regex-editor-import:${crypto.randomUUID()}`,
    }, append)
}

interface EditorJsonImport<T> {
    destination: 'lorebookJson' | 'regexJson'
    label: string
    extensions: string[]
    limitCode: string
    operationKey: string
    parseCompatibility(data: Uint8Array): T[]
    map(content: PreparedNativeContent): T[]
}

export function importNativeEditorJsonFromPicker<T>(
    { destination, label, extensions, limitCode, operationKey, parseCompatibility, map }: EditorJsonImport<T>,
    append: (items: T[], signal: AbortSignal) => Promise<void>,
): Promise<void> {
    return runSharedNativeFileOperation('import', operationKey, async context => {
        const accept = fileAccept(extensions)
        const readEntries = async (path: string, name: string, readCompatibility: () => Promise<Uint8Array>, bytes?: number) => {
            context.signal.throwIfAborted()
            context.protect()
            context.setSource({ name, bytes })
            const receipt = await prepareNativeContentImport(
                { type: 'desktopPath', path }, name,
                { signal: context.signal, onStatus: context.onStatus }, undefined, destination,
            ).catch(error => {
                if (!(error instanceof NativeFileJobError) || error.code !== limitCode) throw error
                return null
            })
            if (!receipt) {
                context.signal.throwIfAborted()
                const data = await readCompatibility()
                context.signal.throwIfAborted()
                return parseCompatibility(data)
            }
            try {
                return map(receipt.content)
            } finally {
                // The editor adopts only entries; no prepared assets need finalizing.
                await receipt.cancel().catch(() => console.warn('Could not release the prepared editor import'))
            }
        }
        let entries: T[] | null
        if (isTauriMobile) {
            const { withNativeSelectedPath } = await import('./nativeFileSelection')
            entries = await withNativeSelectedPath({ accept, signal: context.signal },
                (file, read) => readEntries(file.path, file.name, read, file.bytes))
        } else {
            const path = await open({ multiple: false, filters: accept === '*' ? undefined : [{ name: label, extensions }] })
            if (typeof path !== 'string' || !path) return
            const name = path.split(/[\\/]/).at(-1) || path
            if (accept !== '*' && !extensions.some(extension => name.toLowerCase().endsWith(`.${extension}`))) return
            entries = await readEntries(path, name, () => readFile(path))
        }
        context.signal.throwIfAborted()
        if (entries?.length) await append(entries, context.signal)
    }, { format: 'content', protectAfterPicker: true })
}
