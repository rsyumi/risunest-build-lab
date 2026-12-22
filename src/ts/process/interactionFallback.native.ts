import { language } from 'src/lang'
import type * as engine from './interactionFallback'

// Chat interactions run natively. What the native engine declines ends with a message.

export const usesTypeScript: typeof engine.usesTypeScript = () => false

const decline = async (): Promise<never> => {
    throw new Error(language.risuNest.nativeGeneration.interaction)
}

export const runInteractionInTypeScript: typeof engine.runInteractionInTypeScript = decline

export const runTriggerCommandInTypeScript: typeof engine.runTriggerCommandInTypeScript = decline
