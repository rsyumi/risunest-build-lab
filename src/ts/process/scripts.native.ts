import { nextDisplayListenerOrder } from './luaDisplayTimeouts'
import { processNativeDisplay } from './nativeDisplayScripts'
import type * as engine from './scripts'
import { beginDisplayScriptRun } from './scriptTimeoutNotice'

// Scripts run natively. The page keeps the turn of a display pass, its plugin hooks and what the pass writes.

export { exportRegex } from './editorJsonExport'
export { importRegex } from './regexImport'
export { resetScriptCache } from './scriptResultCache'

export const processScriptFull: typeof engine.processScriptFull = async (char, data, mode, _chatID, _cbsConditions, options = {}) => {
    options.signal?.throwIfAborted()
    if (mode !== 'editdisplay') throw new Error('The TypeScript script engine is not in this build')
    // A text that belongs to no message the app core can name shows without its display scripts.
    if (!options.nativeDisplay) {
        console.warn('Display scripts left out: no message')
        return { data, emoChanged: false }
    }
    const endDisplayRun = beginDisplayScriptRun()
    try {
        const displayRequestOrder = options.displayRequestOrder ?? nextDisplayListenerOrder()
        return await processNativeDisplay(char, data, { ...options, displayRequestOrder }, options.nativeDisplay)
    } finally {
        endDisplayRun()
    }
}
