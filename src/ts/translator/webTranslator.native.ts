import type * as Page from './webTranslator'
import { nativeRunTranslator } from './nativeTranslation'

/** Reached when the translator setting changes between two parts of a text, whose next part the app core translates. */
export const webTranslate: typeof Page.webTranslate = async (text, arg, db) => {
    try {
        return (await nativeRunTranslator(text, true, arg.from, arg.to, db, false, 'throw')).value
    } catch (error) {
        if (error instanceof Error && error.message.startsWith('ERR::')) return error.message
        throw error
    }
}
