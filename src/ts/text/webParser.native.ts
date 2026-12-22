// The app evaluates text natively, so nothing calls this engine there.
import type * as Engine from './webParser'

const unavailable = (): never => { throw new Error('The TypeScript text engine is not in this build') }

export const parseChatML: typeof Engine.parseChatML = unavailable
export const applyMarkdownToNode: typeof Engine.applyMarkdownToNode = unavailable
export const parseMarkdownSafe: typeof Engine.parseMarkdownSafe = unavailable
export const risuChatParser: typeof Engine.risuChatParser = unavailable
export const getRegexExecutionPlan: typeof Engine.getRegexExecutionPlan = unavailable
export const processScriptFull: typeof Engine.processScriptFull = unavailable
