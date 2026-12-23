import { Channel, invoke } from '@tauri-apps/api/core'
import { globalFetch } from '../globalApi.svelte'
import { wire, type ServiceResponse } from '../nativeServices'
import { nativeImageRoute } from './nativeImage'

export interface WavespeedModel {
    model_id: string
    name: string
    base_price?: number | string | null
    type: 'text-to-image' | 'image-to-image'
    supportsImageInput: boolean
    supportsLoras: boolean
}

type Result = { models: WavespeedModel[] } | { error: 'fetch' | 'parse' | 'invalid' }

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

async function pageModels(key: string, signal: AbortSignal): Promise<Result> {
    const result = await globalFetch('https://api.wavespeed.ai/api/v3/models', {
        method: 'GET',
        headers: { Authorization: `Bearer ${key}` },
        abortSignal: signal,
    })
    if (!result.ok || !result.data) return { error: 'fetch' }

    let response
    try {
        response = typeof result.data === 'string' ? JSON.parse(result.data) : result.data
    } catch {
        return { error: 'parse' }
    }
    if (response?.code !== 200 || !Array.isArray(response.data)) return { error: 'invalid' }

    const models = response.data
        .filter((model: any) => model.type === 'text-to-image' || model.type === 'image-to-image')
        .map((model: any) => ({
            model_id: model.model_id,
            name: model.name,
            base_price: model.base_price,
            type: model.type,
            supportsImageInput: model.type === 'image-to-image',
            supportsLoras: model.api_schema?.api_schemas?.some((schema: any) =>
                schema.request_schema?.properties?.loras !== undefined
            ) ?? false,
        }))
    return { models }
}

export async function loadWavespeedModels(key: string, signal: AbortSignal): Promise<Result> {
    signal.throwIfAborted()
    const result = await (nativeImageRoute() ? nativeModels : pageModels)(key, signal)
    signal.throwIfAborted()
    if ('models' in result) result.models.sort((a, b) => a.name.localeCompare(b.name))
    return result
}
