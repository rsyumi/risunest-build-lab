import type { customscript } from '../storage/database.svelte'

/** Whether a script of this mode runs `@@action`, written in its output or in its flags. */
export function runsRegexAction(script: customscript, mode: string, action: string): boolean {
    return script.type === mode && (script.out.startsWith('@@' + action)
        || !!script.ableFlag && [...(script.flag ?? '').matchAll(/<(.+?)>/g)].some(([, items]) => items.split(',').some((item) => item.trim() === action)))
}
