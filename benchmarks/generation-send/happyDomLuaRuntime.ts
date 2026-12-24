import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import outputLuaWasmUrl from '../../src/ts/process/lua/worker.wasm?url'

type LuaRuntime = typeof import('../../src/ts/process/luaRuntime')

// wasmoon takes its Node loader only when neither `document` nor `location` exists, and happy-dom defines both, so the
// first Lua script loads the module with them hidden. Use as the `vi.mock` factory of `src/ts/process/luaRuntime`.
export async function luaRuntimeWithNodeLoader(importOriginal: () => Promise<LuaRuntime>) {
    const actual = await importOriginal()
    return { ...actual, createLuaFactory: async (...args: Parameters<LuaRuntime['createLuaFactory']>) => {
        const hidden = ['document', 'location'].map(name => [name, Object.getOwnPropertyDescriptor(globalThis, name)] as const)
        for (const [name] of hidden) Object.defineProperty(globalThis, name, { value: undefined, configurable: true, writable: true })
        try {
            const factory = await actual.createLuaFactory(...args)
            // The module finishes loading only when this resolves, so the globals stay hidden until then.
            const load = (factory as unknown as { getLuaModule?: () => Promise<unknown> }).getLuaModule
            if (typeof load !== 'function') throw new Error('wasmoon LuaFactory has no getLuaModule to await its module load')
            await load.call(factory)
            return factory
        } finally {
            for (const [name, descriptor] of hidden) {
                if (descriptor) Object.defineProperty(globalThis, name, descriptor)
                else delete (globalThis as Record<string, unknown>)[name]
            }
        }
    } } satisfies LuaRuntime
}

// Serve the Lua assets from the checkout when an oracle intercepts the runtime's fetches.
export function luaAssetResponse(input: RequestInfo | URL): Response | null {
    const url = String(input)
    if (url === '/lua/json.lua') return new Response(readFileSync(resolve('public/lua/json.lua'), 'utf8'))
    if (url === outputLuaWasmUrl) {
        const wasm = readFileSync(resolve('src/ts/process/lua/worker.wasm'))
        return new Response(new Uint8Array(wasm), { headers: { 'Content-Type': 'application/wasm' } })
    }
    return null
}
