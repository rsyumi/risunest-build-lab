import { Exit, process } from './host.mjs'

// The entry of the driver on a phone. The runner evaluates it once for each task of its plan: `checks` or `measure` and the options of that file.
const [task, ...options] = globalThis.native.task
process.argv = options
try {
    if (task === 'checks') await import('../../run.mjs')
    else await import('../baseline.mjs')
    globalThis.native.finish(process.exitCode)
} catch (error) {
    if (!(error instanceof Exit)) { console.error(error); globalThis.native.finish(2) }
}
