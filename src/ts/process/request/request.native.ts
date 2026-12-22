import { language } from 'src/lang'
import { pluginStartupGate } from '../../plugins/pluginStartupGate'
import { getDatabase } from '../../storage/database.svelte'
import { holdModelCall } from '../generationBackground'
import type { requestChatData as RequestChatData } from './request'
import type { ModelModeExtended } from './shared'

export function selectRequestModel(mode: ModelModeExtended, staticModel?: string): string {
    const db = getDatabase()
    return staticModel || (db.seperateModelsForAxModels && db.seperateModels[mode])
        || (mode === 'model' ? db.aiModel : db.subModel)
}

/** Runs one auxiliary request natively. A request the native engine does not take fails with a message. */
export const requestChatData: typeof RequestChatData = (arg, model, abortSignal = null, boundary) =>
    holdModelCall(async signal => {
        if (pluginStartupGate.refuse()) return { type: 'fail', result: language.risuNest.pluginStartup.requestRefused }
        if (!boundary) {
            const { requestNativeAux } = await import('./nativeAuxRequest')
            const response = await requestNativeAux(arg, model, signal ?? null)
            if (response) return response
            if (signal?.aborted) return { type: 'fail', result: 'Aborted' }
        }
        return { type: 'fail', result: language.risuNest.nativeGeneration.unsupported }
    }, abortSignal ?? boundary?.signal ?? arg.pluginDispatch?.signal)
