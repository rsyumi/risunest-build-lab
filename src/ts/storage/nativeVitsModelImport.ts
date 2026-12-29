import { basename } from '@tauri-apps/api/path'
import { isTauriMobile } from '../platform'
import { fileAccept } from '../util'
import { open } from './fileSelection'
import { runSharedNativeFileOperation } from './nativeFileJobManager'
import { runNativeVitsModelImport } from './nativeFileJobs'
import { getPersistentDataRuntime } from './persistentDataRuntime.svelte'

export async function importNativeVitsModelFromPicker(characterId: string): Promise<void> {
    const runtime = getPersistentDataRuntime()
    const authority = runtime.getStorageAuthorityEpoch()
    const isCurrent = () => runtime.getStorageAuthorityEpoch() === authority
    try {
        await runSharedNativeFileOperation('import', 'vits-model:' + crypto.randomUUID(), async context => {
            const expectedGeneration = await runtime.store.readLibraryIdentity?.()
            context.signal.throwIfAborted()
            if (!isCurrent()) return
            if (!expectedGeneration) throw new Error('The current library is unavailable')
            const consume = async (path: string, displayName: string, bytes?: number) => {
                context.signal.throwIfAborted()
                if (!isCurrent() || await runtime.store.readLibraryIdentity?.() !== expectedGeneration) return
                context.protect()
                context.setSource({ name: displayName, bytes })
                await runNativeVitsModelImport(runtime, {
                    source: { type: 'desktopPath', path }, displayName, characterId, expectedGeneration,
                }, { signal: context.signal, onStatus: context.onStatus, isCurrent })
            }
            const extensions = ['zip']
            if (isTauriMobile) {
                const { withNativeSelectedPath } = await import('./nativeFileSelection')
                await withNativeSelectedPath({ accept: fileAccept(extensions), signal: context.signal },
                    file => consume(file.path, file.name, file.bytes))
            } else {
                const path = await open({ multiple: false, filters: [{ name: 'zip', extensions }] })
                if (typeof path === 'string' && path) await consume(path, await basename(path))
            }
        }, { format: 'content', protectAfterPicker: true })
    } catch (error) {
        if (!(error instanceof DOMException && error.name === 'AbortError')) throw error
    }
}
