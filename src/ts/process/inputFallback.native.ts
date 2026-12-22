import { language } from 'src/lang'
import type * as engine from './inputFallback'

// The input stage runs natively. What it declines ends the send with a message.

const decline = async (): Promise<never> => {
    throw new Error(language.risuNest.nativeGeneration.unsupported)
}

export const runInputTrigger: typeof engine.runInputTrigger = decline

export const runInputScripts: typeof engine.runInputScripts = decline

export const runWindowedInput: typeof engine.runWindowedInput = decline
