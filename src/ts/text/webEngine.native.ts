// The app evaluates text natively, so nothing calls this engine there.
import type * as Engine from './webEngine'

const unavailable = (): never => { throw new Error('The TypeScript text engine is not in this build') }

export const evaluateTexts: typeof Engine.evaluateTexts = unavailable
export const runEditProcess: typeof Engine.runEditProcess = unavailable
export const runEditDisplay: typeof Engine.runEditDisplay = unavailable
export const renderChatTemplate: typeof Engine.renderChatTemplate = unavailable
export const activateLore: typeof Engine.activateLore = unavailable
export const renderMarkdownTexts: typeof Engine.renderMarkdownTexts = unavailable
export const renderPostTranslation: typeof Engine.renderPostTranslation = unavailable
export const renderReleaseNotes: typeof Engine.renderReleaseNotes = unavailable
