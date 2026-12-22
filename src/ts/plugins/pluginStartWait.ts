import { language } from '../../lang'
import { pluginStartupGate } from './pluginStartupGate'

/** About how long a request waits for plugins that are starting. */
const LIMIT_MS = 10_000
const POLL_MS = 50

let starting = () => false
let waitedOut = false

/** `isStarting` says whether a plugin still has to register its providers and hooks. */
export function configurePluginStartWait(isStarting: () => boolean): void {
    starting = isStarting
}

/** The plugins are loaded again, so the next request waits for them again. */
export function restartPluginStartWait(): void {
    waitedOut = false
}

/** Whether a request can use the plugins: all have started, or an earlier request waited for the rest long enough. */
export function pluginsStarted(): boolean {
    return !pluginStartupGate.holding && (waitedOut || !(pluginStartupGate.checking || starting()))
}

/**
 * Waits until the plugins have started. A script that does not finish must not keep the user from sending, so past the
 * limit this and later requests go on with what the plugins registered so far, which the user is told once per load.
 * It returns at once while plugins wait for the first sync, for which a request is refused.
 */
export async function waitForPluginStart(signal?: AbortSignal, limitMs = LIMIT_MS): Promise<void> {
    const until = Date.now() + limitMs
    while (!pluginsStarted() && !pluginStartupGate.holding && !signal?.aborted) {
        if (Date.now() >= until) {
            waitedOut = true
            // The alerts load the stores and with them the plugins, which register here as they load.
            const { alertToast } = await import('../alert')
            alertToast(language.risuNest.pluginStartup.notReady)
            return
        }
        await new Promise(resolve => setTimeout(resolve, Math.min(POLL_MS, limitMs)))
    }
}
