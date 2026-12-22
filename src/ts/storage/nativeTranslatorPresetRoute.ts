import { normalizeDownloadFileName } from '../downloadFileName'
import { isTauriAndroid, isTauriDesktop, isTauriIOS } from '../platform'
import type { TranslatorPreset } from '../translator/presets'
import { discardAndroidSafSource, pickAndroidTranslatorPresetSource } from './androidSafBridge'
import { open, save } from './fileSelection'
import { discardIOSFile, pickIOSFile } from './iosFiles'
import { readNativeTranslatorPreset, writeNativeTranslatorPreset, type NativeFileJobOptions } from './nativeFileJobs'

type TranslatorPresetImportOptions = NativeFileJobOptions & { allowAllExtensions?: boolean }

async function importFromPicker(options: TranslatorPresetImportOptions): Promise<unknown> {
    if (isTauriAndroid) {
        const picked = await pickAndroidTranslatorPresetSource(options.signal, options.allowAllExtensions)
        if (!picked) return null
        const { source, displayName } = picked
        if (source.type !== 'androidSpool') throw new Error('Invalid translator preset source')
        try {
            return await readNativeTranslatorPreset(source, displayName, options)
        } finally {
            await discardAndroidSafSource(source.token)
        }
    }
    if (isTauriIOS) {
        const picked = await pickIOSFile(options.signal)
        if (!picked) return null
        try {
            return await readNativeTranslatorPreset({ type: 'desktopPath', path: picked.path }, picked.name, options)
        } finally {
            await discardIOSFile(picked.path)
        }
    }
    if (!isTauriDesktop) throw new Error('Native translator preset import requires Tauri')
    const path = await open({
        multiple: false,
        filters: options.allowAllExtensions ? undefined : [{ name: 'Translator preset', extensions: ['risutl'] }],
    })
    if (typeof path !== 'string') return null
    return readNativeTranslatorPreset({ type: 'desktopPath', path }, path.split(/[\\/]/).at(-1) || path, options)
}

export async function runNativeTranslatorPresetImport(options: TranslatorPresetImportOptions = {}): Promise<unknown> {
    options.signal?.throwIfAborted()
    try {
        const preset = await importFromPicker(options)
        options.signal?.throwIfAborted()
        return preset
    } catch (error) {
        if (!options.signal?.aborted && error instanceof DOMException && error.name === 'AbortError') return null
        throw error
    }
}

export async function runNativeTranslatorPresetExport(
    input: { preset: TranslatorPreset; fileName: string },
    options: NativeFileJobOptions = {},
): Promise<true | null> {
    options.signal?.throwIfAborted()
    if (!isTauriDesktop && !isTauriAndroid && !isTauriIOS) throw new Error('Native translator preset export requires Tauri')
    const suggestedName = normalizeDownloadFileName(input.fileName)
    try {
        if (isTauriDesktop) {
            const path = await save({ defaultPath: suggestedName })
            options.signal?.throwIfAborted()
            if (!path) return null
            await writeNativeTranslatorPreset(input.preset, { type: 'desktopPath', path }, options)
        } else {
            await writeNativeTranslatorPreset(input.preset, {
                type: isTauriIOS ? 'iosFiles' : 'androidSaf',
                suggestedName,
            }, options)
        }
        return true
    } catch (error) {
        if (!options.signal?.aborted && error instanceof DOMException && error.name === 'AbortError') return null
        throw error
    }
}
