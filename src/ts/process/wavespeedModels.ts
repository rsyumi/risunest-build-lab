import { globalFetch } from '../globalApi.svelte'

export interface WavespeedModel {
    model_id: string
    name: string
    base_price?: number | string | null
    type: 'text-to-image' | 'image-to-image'
    supportsImageInput: boolean
    supportsLoras: boolean
}

export type Result = { models: WavespeedModel[] } | { error: 'fetch' | 'parse' | 'invalid' }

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
    const result = await pageModels(key, signal)
    signal.throwIfAborted()
    if ('models' in result) result.models.sort((a, b) => a.name.localeCompare(b.name))
    return result
}
