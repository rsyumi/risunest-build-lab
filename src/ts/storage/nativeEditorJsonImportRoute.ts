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
    destination: 'lorebookJson' | 'regexJson' | 'triggerJson' | 'hypaV3PresetJson'
    label: string
    extensions: string[]
    limitCode: string
    operationKey: string
    isCurrent?: () => boolean
    multiple?: boolean
    parseCompatibility(data: Uint8Array): T[]
    map(content: PreparedNativeContent): T[]
}

export function importNativeEditorJsonFromPicker<T>(
    { destination, label, extensions, limitCode, operationKey, isCurrent, parseCompatibility, map, multiple = false }: EditorJsonImport<T>,
    append: (items: T[], signal: AbortSignal) => Promise<void>,
): Promise<void> {
    return runSharedNativeFileOperation('import', operationKey, async context => {
        if (isCurrent && !isCurrent()) return
        const accept = fileAccept(extensions)
        const failures: string[] = []
        const report = (name: string, error: unknown) => {
            failures.push(`${name}: ${error instanceof Error ? error.message : String(error)}`)
        }
        const readEntries = async (path: string, name: string, readCompatibility: () => Promise<Uint8Array>, bytes?: number) => {
            context.signal.throwIfAborted()
            context.protect()
            context.setSource({ name, bytes })
            const receipt = await prepareNativeContentImport(
                { type: 'desktopPath', path }, name,
                { signal: context.signal, onStatus: context.onStatus }, undefined, destination,
            ).catch(error => {
                if (multiple && error instanceof NativeFileJobError && error.code === 'invalid-source') {
                    report(name, error)
                    return undefined
                }
                if (!(error instanceof NativeFileJobError) || error.code !== limitCode) throw error
                return null
            })
            if (receipt === undefined) return []
            if (!receipt) {
                context.signal.throwIfAborted()
                const data = await readCompatibility().catch(error => {
                    if (!multiple) throw error
                    report(name, error)
                    return null
                })
                context.signal.throwIfAborted()
                if (!data) return []
                return parseCompatibility(data)
            }
            try {
                return map(receipt.content)
            } finally {
                // The editor adopts only entries; no prepared assets need finalizing.
                await receipt.cancel().catch(() => console.warn('Could not release the prepared editor import'))
            }
        }
        let selected: T[] | null = null
        const consume = async (path: string, name: string, read: () => Promise<Uint8Array>, bytes?: number) => {
            const entries = await readEntries(path, name, read, bytes)
            context.signal.throwIfAborted()
            if (!entries.length) return
            if (multiple) await append(entries, context.signal)
            else selected = entries
        }
        try {
            if (isTauriMobile) {
                const { forEachNativeSelectedPath } = await import('./nativeFileSelection')
                await forEachNativeSelectedPath({
                    accept, multiple, signal: context.signal, isCurrent,
                    onRejected: multiple ? (file, error) => report(file.name, error) : undefined,
                }, (file, read) => consume(file.path, file.name, read, file.bytes))
            } else {
                const paths = await open({ multiple, filters: accept === '*' ? undefined : [{ name: label, extensions }] })
                for (const path of Array.isArray(paths) ? paths : [paths]) {
                    if (!path) continue
                    const name = path.split(/[\\/]/).at(-1) || path
                    if (accept !== '*' && !extensions.some(extension => name.toLowerCase().endsWith(`.${extension}`))) continue
                    await consume(path, name, () => readFile(path))
                }
            }
            context.signal.throwIfAborted()
            // A single editor mutation may navigate, so release the selected file before applying it.
            if (selected) await append(selected, context.signal)
        } finally {
            if (failures.length && !context.signal.aborted) {
                const { alertError } = await import('../alert')
                alertError(failures.join('\n'))
            }
        }
    }, { format: 'content', protectAfterPicker: true })
}
