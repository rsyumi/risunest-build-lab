import type * as engine from './interactionFallback'
import { unsupportedInteractionMessage } from './nativeRefusalMessage'

// Chat interactions run natively. What the native engine declines ends with a message.

export const usesTypeScript: typeof engine.usesTypeScript = () => false

const decline = async (_interaction: unknown, _context: unknown, declined?: string): Promise<never> => {
    throw new Error(unsupportedInteractionMessage(declined))
}

export const runInteractionInTypeScript: typeof engine.runInteractionInTypeScript = decline

export const runTriggerCommandInTypeScript: typeof engine.runTriggerCommandInTypeScript = decline
