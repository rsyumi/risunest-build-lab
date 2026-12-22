import { language } from 'src/lang'
import { pluginStartupGate } from '../../plugins/pluginStartupGate'
import { getDatabase } from '../../storage/database.svelte'
import { holdModelCall } from '../generationBackground'
import { unsupportedReplyMessage } from '../nativeRefusalMessage'
import type { requestChatData as RequestChatData, requestDataResponse, requestPluginModel as RequestPluginModel } from './request'
import type { ModelModeExtended } from './shared'

export function selectRequestModel(mode: ModelModeExtended, staticModel?: string): string {
    const db = getDatabase()
    return staticModel || (db.seperateModelsForAxModels && db.seperateModels[mode])
        || (mode === 'model' ? db.aiModel : db.subModel)
}

async function requestNative(arg: Parameters<typeof RequestChatData>[0], model: ModelModeExtended, signal: AbortSignal | undefined,
    caller?: 'plugin'): Promise<requestDataResponse> {
    if (pluginStartupGate.refuse()) return { type: 'fail', result: language.risuNest.pluginStartup.requestRefused }
    if (arg.nativeAux || caller) {
        const { requestNativeAux } = await import('./nativeAuxRequest')
        const response = await requestNativeAux(arg, model, signal ?? null, caller)
        if (response) return response
        if (signal?.aborted) return { type: 'fail', result: 'Aborted' }
    }
    return { type: 'fail', result: unsupportedReplyMessage() }
}

/**
 * Runs one auxiliary request natively. A caller that does not take a native reply (`nativeAux`), and a request the
 * native engine declines, fail with a message before any provider is called.
 */
export const requestChatData: typeof RequestChatData = (arg, model, abortSignal = null, boundary) =>
    holdModelCall(signal => requestNative(boundary ? { ...arg, nativeAux: false } : arg, model, signal),
        abortSignal ?? boundary?.signal ?? arg.pluginDispatch?.signal)

export const requestPluginModel: typeof RequestPluginModel = (arg, model, abortSignal = null) =>
    holdModelCall(signal => requestNative(arg, model, signal, 'plugin'), abortSignal)
