import type * as engine from './inputFallback'
import { unsupportedInteractionMessage } from './nativeRefusalMessage'

// The input stage runs natively, and scripts the native engine declines end the send with a message.

export const usesTypeScript: typeof engine.usesTypeScript = () => false

const decline = async (): Promise<never> => {
    throw new Error(unsupportedInteractionMessage())
}

export const runInputTrigger: typeof engine.runInputTrigger = decline

export const runInputScripts: typeof engine.runInputScripts = decline

export const runWindowedInput: typeof engine.runWindowedInput = decline
