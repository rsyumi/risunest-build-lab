// @vitest-environment node
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { resolve } from 'node:path'
import { expect, it, vi } from 'vitest'
import { LuaFactory } from 'wasmoon'
import { LuaAsyncifyRuntime } from '../../src/ts/process/luaAsyncifyRuntime'
import { luaCodeWrapper } from '../../src/ts/process/luaCodeWrapper'
import { createLuaFactory, runLuaSource } from '../../src/ts/process/luaRuntime'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

vi.mock('wasmoon/dist/glue.wasm?url', () => ({ default: createRequire(import.meta.url).resolve('wasmoon/dist/glue.wasm') }))

const handler = 'onStart'
type PromiseCase = OracleCase & { code: string }
type Outcome = { seen: string[], value?: unknown, failed?: string, stuck?: true }

const json = readFileSync('public/lua/json.lua', 'utf8').replaceAll('\r\n', '\n')
/** Longer than any promise of these cases needs, so nothing written after the handler ended is missed. */
const settled = () => new Promise(done => setTimeout(done, 20))
/** A handler that waits for a promise nothing settles never ends. */
const stuck = Symbol('stuck')
const within = <T>(run: Promise<T>) => Promise.race([run, new Promise<typeof stuck>(done => setTimeout(done, 1_000, stuck))])
// A real reply arrives as a message, never within the jobs that already wait.
const answers = { answer: (word: string) => new Promise(done => setTimeout(done, 2, word)) }
const text = (error: unknown) => String((error as Error)?.message ?? error).split('\nstack traceback:')[0]

/** The engine of the page's own thread, called as `runScripted` calls a handler. */
async function onPage(source: string): Promise<Outcome> {
    const seen: string[] = []
    let open = true
    const factory = await createLuaFactory()
    await factory.mountFile('json.lua', json)
    const engine = await factory.createEngine({ injectObjects: true, enableProxy: false, functionTimeout: 5_000 })
    engine.global.set('seen', (line: string) => { if (open) seen.push(line) })
    engine.global.set('answer', answers.answer)
    try {
        await runLuaSource(engine, source)
        const value = await within(engine.global.get(handler)('key'))
        open = false
        if (value === stuck) return { seen, stuck: true }
        return { seen, value: described(value) }
    } catch (error) {
        open = false
        return { seen, failed: text(error) }
    } finally {
        await settled()
        engine.global.close()
    }
}

/** The engine of the app, which runs each handler in its own Lua thread inside a worker. */
async function inWorker(source: string): Promise<Outcome> {
    const seen: string[] = []
    const factory = new LuaFactory(resolve('src/ts/process/lua/worker.wasm'))
    await factory.mountFile('json.lua', json)
    const engine = await factory.createEngine({ injectObjects: true, enableProxy: false })
    const promises = new Map<number, Promise<unknown>>()
    const callbacks: Record<string, (value: string) => unknown> = { ...answers, seen: line => { seen.push(line) } }
    const runtime = new LuaAsyncifyRuntime(engine, 5_000, async (name, args) => {
        // A host reply arrives outside the native entry in the real worker.
        await Promise.resolve()
        const result = callbacks[name](args[0] as string)
        if (!(result instanceof Promise)) return { value: result }
        promises.set(promises.size, result)
        return { promise: promises.size - 1 }
    }, id => promises.get(id)!)
    try {
        for (const name of Object.keys(callbacks)) runtime.register(name)
        await runtime.initialize(source)
        const value = await within(runtime.invoke(handler, ['key']))
        if (value === stuck) return { seen, stuck: true }
        return { seen, value: described(value) }
    } catch (error) {
        return { seen, failed: text(error) }
    } finally {
        await settled()
        runtime.abandon()
    }
}

/** Of a handler's result the app reads whether it is `false`. */
function described(value: unknown): unknown {
    return value === undefined ? 'undefined' : value === null || typeof value === 'boolean' ? value : typeof value
}

it('records what a value is after a promise, in both Lua engines', async () => {
    // A promise a script forgot rejects with nobody to see it, as it does in the app.
    const ignored = () => {}
    process.on('unhandledRejection', ignored)
    const set = readOracleCases<PromiseCase>('lua', 'promises')
    const [helper, ...cases] = set.cases
    const results: unknown[] = [null]
    for (const { code } of cases) {
        const source = luaCodeWrapper(helper.code + code)
        const page = await onPage(source)
        const worker = await inWorker(source)
        results.push(JSON.stringify(page) === JSON.stringify(worker) ? { both: page } : { page, worker })
    }
    process.off('unhandledRejection', ignored)
    expect(['written', 'matched']).toContain(settleOracle(set, results, {
        generator: import.meta.url,
        tsSources: ['src/ts/process/luaCodeWrapper.ts', 'src/ts/process/luaRuntime.ts', 'src/ts/process/luaAsyncifyRuntime.ts', 'public/lua/json.lua'],
    }))
}, 120_000)
