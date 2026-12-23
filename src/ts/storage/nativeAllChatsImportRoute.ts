import { readFile } from '@tauri-apps/plugin-fs'
import { isTauriMobile } from '../platform'
import { fileAccept } from '../util'
import { open } from './fileSelection'
import { runSharedNativeFileOperation } from './nativeFileJobManager'
import { NativeFileJobError, runNativeAllChatsImport, type NativeChatImportReceipt } from './nativeFileJobs'
import { getPersistentDataRuntime } from './persistentDataRuntime.svelte'

type PickedChat = NativeChatImportReceipt | { kind: 'empty' } | { kind: 'compatibility'; name: string; data: Uint8Array } | null

export async function importNativeAllChatsFromPicker(
    characterId: string,
    extensions: string[],
    isCurrent: () => boolean,
    jsonlNames: () => { userName: string; characterName: string },
): Promise<PickedChat> {
    const runtime = getPersistentDataRuntime()
    try {
        return await runSharedNativeFileOperation<PickedChat>('import', 'chat-list-import:' + crypto.randomUUID(), async context => {
            const expectedGeneration = await runtime.store.readLibraryIdentity?.()
            if (!isCurrent()) return null
            const consume = async (path: string, name: string, readCompatibility: () => Promise<Uint8Array>, bytes?: number): Promise<PickedChat> => {
                context.signal.throwIfAborted()
                if (!isCurrent()) return null
                const generation = await runtime.store.readLibraryIdentity?.()
                if (expectedGeneration !== generation || !isCurrent()) return null
                context.protect()
                context.setSource({ name, bytes })
                const jsonl = name.endsWith('jsonl')
                if (jsonl && !expectedGeneration) throw new Error('Chat import requires an active library')
                if (expectedGeneration && (jsonl || name.endsWith('json'))) {
                    const result = await runNativeAllChatsImport(runtime, {
                        source: { type: 'desktopPath', path }, characterId, expectedGeneration,
                    }, { signal: context.signal, onStatus: context.onStatus, isCurrent, jsonl: jsonl ? jsonlNames : undefined })
                    if (result?.kind !== 'compatibility') return result
                    if (expectedGeneration !== await runtime.store.readLibraryIdentity?.() || !isCurrent()) return null
                    return { ...result, name }
                }
                if (!name.endsWith('json') && !name.endsWith('html')) return null
                const data = await readCompatibility()
                context.signal.throwIfAborted()
                return expectedGeneration === await runtime.store.readLibraryIdentity?.() && isCurrent()
                    ? { kind: 'compatibility', name, data }
                    : null
            }
            if (isTauriMobile) {
                const { withNativeSelectedPath } = await import('./nativeFileSelection')
                return withNativeSelectedPath({ accept: fileAccept(extensions), signal: context.signal },
                    (file, read) => consume(file.path, file.name, read, file.bytes))
            }
            const path = await open({
                multiple: false,
                filters: [{ name: 'Chat files', extensions }],
            })
            if (typeof path !== 'string' || !path) return null
            const name = path.split(/[\\/]/).at(-1) || path
            return consume(path, name, () => readFile(path))
        }, { presentation: 'inline', format: 'content', protectAfterPicker: true })
    } catch (error) {
        if (error instanceof DOMException && error.name === 'AbortError') return null
        if (error instanceof NativeFileJobError && error.code === 'no-data') return { kind: 'empty' }
        throw error
    }
}
