import { language } from 'src/lang'
import { pluginStartupGate } from '../../plugins/pluginStartupGate'
import { getDatabase } from '../../storage/database.svelte'
import { holdModelCall } from '../generationBackground'
import type { requestChatData as RequestChatData, requestDataResponse, requestPluginModel as RequestPluginModel } from './request'
import type { ModelModeExtended } from './shared'

export function selectRequestModel(mode: ModelModeExtended, staticModel?: string): string {
    const db = getDatabase()
    return staticModel || (db.seperateModelsForAxModels && db.seperateModels?.[mode])
        || (mode === 'model' ? db.aiModel : db.subModel)
}

async function requestNative(arg: Parameters<typeof RequestChatData>[0], model: ModelModeExtended, signal: AbortSignal | undefined,
    caller?: 'plugin'): Promise<requestDataResponse> {
    if (pluginStartupGate.refuse()) return { type: 'fail', result: language.risuNest.pluginStartup.requestRefused }
    const { requestNativeAux } = await import('./nativeAuxRequest')
    return requestNativeAux(arg, model, signal ?? null, caller)
}

/** The output scripts that hand over a `boundary` run in Rust, so no caller in the app has one. */
export const requestChatData: typeof RequestChatData = (arg, model, abortSignal = null) =>
    holdModelCall(signal => requestNative(arg, model, signal), abortSignal ?? arg.pluginDispatch?.signal)

export const requestPluginModel: typeof RequestPluginModel = (arg, model, abortSignal = null) =>
    holdModelCall(signal => requestNative(arg, model, signal, 'plugin'), abortSignal)
