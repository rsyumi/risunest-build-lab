import { language } from '../../lang'
import type { alertData } from '../alert'
import { alertStore } from '../alertQueue'
import type { NativeLuaNotice } from '../storage/nativeGeneration'

function windowOf(title: string, notice: NativeLuaNotice, first: number, dialog: object = {}): alertData {
    const errors = (notice.errors ?? []).slice(first).map(({ script, message }) => script ? `${script}: ${message}` : message)
    if (notice.more) errors.push(language.risuNest.moreScriptErrors)
    return { type: 'error', msg: [title, ...errors].join(errors.length > 1 ? '\n\n' : '\n'), dialog }
}

/**
 * The window of one step's script errors, for a notice that can gain errors. The window grows until the user closes it,
 * and only the errors that come later open another one.
 */
export function createScriptErrorWindow(): (title: string, notice: NativeLuaNotice | undefined) => void {
    let shown: alertData | undefined
    let first = 0
    let seen = 0
    let more = false
    return (title, notice) => {
        const count = notice?.errors?.length ?? 0
        // Status reads can overlap, so an older notice can come late.
        if (!notice || count < seen || (count === seen && (more || !notice.more))) return
        const grown = windowOf(title, notice, first, shown?.dialog)
        if (shown && alertStore.replace(shown, grown)) shown = grown
        else if (count > seen) {
            first = seen
            shown = windowOf(title, notice, first)
            alertStore.set(shown)
        }
        seen = count
        more = !!notice.more
    }
}

/** Shows the script errors of a step that has ended. */
export function showScriptErrors(title: string, notice: NativeLuaNotice | undefined): void {
    createScriptErrorWindow()(title, notice)
}
