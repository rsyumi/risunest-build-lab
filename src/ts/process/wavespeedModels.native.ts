import { Channel, invoke } from '@tauri-apps/api/core'
import { wire, type ServiceResponse } from '../nativeServices'
import type * as Page from './wavespeedModels'
import type { Result } from './wavespeedModels'

async function nativeModels(key: string, signal: AbortSignal): Promise<Result> {
    let session: number | undefined
    const cancel = () => {
        if (session === undefined) return
        void invoke('native_image_cancel', { session }).catch(() => {})
        session = undefined
    }
    const onStarted = new Channel<number>(id => {
        session = id
        if (signal.aborted) cancel()
    })
    signal.addEventListener('abort', cancel, { once: true })
    try {
        const request = { wavespeedModels: wire(key) }
        const response = await invoke<ServiceResponse<Result>>('native_image_start', { request, onStarted })
        if ('done' in response) return response.done
        if ('need' in response) {
            session = response.session
            cancel()
        }
        return { error: 'fetch' }
    } catch {
        cancel()
        return { error: 'fetch' }
    } finally {
        signal.removeEventListener('abort', cancel)
    }
}

export const loadWavespeedModels: typeof Page.loadWavespeedModels = async (key, signal) => {
    signal.throwIfAborted()
    const result = await nativeModels(key, signal)
    signal.throwIfAborted()
    if ('models' in result) result.models.sort((a, b) => a.name.localeCompare(b.name))
    return result
}
