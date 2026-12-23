// The app build answers each module below with its `.native` sibling. Only the type check reads this file, and it fails
// when a sibling exports a name its module does not have, or with other parameters or another result.

type Arguments<T> = T extends (...args: infer A) => unknown ? A : never

type Class<Parameters extends unknown[], Instance> = new (...args: Parameters) => Instance

type Differing<Sibling, Module> = {
    [K in keyof Sibling]: K extends keyof Module
        ? [Sibling[K], Module[K]] extends [Class<infer A, infer I>, Class<infer B, infer J>]
            // Private members make two classes differ. No list names a public member the sibling lacks, so it fails here.
            ? [A, B, Differing<I, J> | Exclude<keyof J, keyof I>] extends [B, A, never] ? never : K
            : [Sibling[K], Arguments<Sibling[K]>, Arguments<Module[K]>] extends [Module[K], Arguments<Module[K]>, Arguments<Sibling[K]>]
                ? never : K
        : K
}[keyof Sibling]

type Matching<Difference extends never> = Difference

export type NativeSiblings = [
    Matching<Differing<typeof import('./plugins/risunestLuaSyntaxCheck.native'), typeof import('./plugins/risunestLuaSyntaxCheck')>>,
    Matching<Differing<typeof import('./tokenizer.native'), typeof import('./tokenizer')>>,
    Matching<Differing<typeof import('./process/index.svelte.native'), typeof import('./process/index.svelte')>>,
    Matching<Differing<typeof import('./process/lorebook.svelte.native'), typeof import('./process/lorebook.svelte')>>,
    Matching<Differing<typeof import('./process/scriptings.native'), typeof import('./process/scriptings')>>,
    Matching<Differing<typeof import('./process/triggers.native'), typeof import('./process/triggers')>>,
    Matching<Differing<typeof import('./process/interactionFallback.native'), typeof import('./process/interactionFallback')>>,
    Matching<Differing<typeof import('./process/scripts.native'), typeof import('./process/scripts')>>,
    Matching<Differing<typeof import('./process/inputFallback.native'), typeof import('./process/inputFallback')>>,
    Matching<Differing<typeof import('./process/request/request.native'), typeof import('./process/request/request')>>,
    Matching<Differing<typeof import('./process/memory/hanuraiMemory.native'), typeof import('./process/memory/hanuraiMemory')>>,
    Matching<Differing<typeof import('./process/memory/hypamemory.native'), typeof import('./process/memory/hypamemory')>>,
    Matching<Differing<typeof import('./process/memory/hypav2.native'), typeof import('./process/memory/hypav2')>>,
    Matching<Differing<typeof import('./process/memory/hypav3.native'), typeof import('./process/memory/hypav3')>>,
    Matching<Differing<typeof import('./process/memory/supaMemory.native'), typeof import('./process/memory/supaMemory')>>,
    Matching<Differing<typeof import('./process/stableDiff.native'), typeof import('./process/stableDiff')>>,
    Matching<Differing<typeof import('./process/tts.native'), typeof import('./process/tts')>>,
    Matching<Differing<typeof import('./process/wavespeedModels.native'), typeof import('./process/wavespeedModels')>>,
    Matching<Differing<typeof import('./process/mcp/mcplib.native'), typeof import('./process/mcp/mcplib')>>,
    Matching<Differing<typeof import('./process/mcp/remoteClient.native'), typeof import('./process/mcp/remoteClient')>>,
    Matching<Differing<typeof import('./translator/webTranslator.native'), typeof import('./translator/webTranslator')>>,
    Matching<Differing<typeof import('./text/webEngine.native'), typeof import('./text/webEngine')>>,
    Matching<Differing<typeof import('./text/webParser.native'), typeof import('./text/webParser')>>,
    Matching<Differing<typeof import('./parser/parser.svelte.native'), typeof import('./parser/parser.svelte')>>,
    Matching<Differing<typeof import('./parser/nativeDisplayRouting.native'), typeof import('./parser/nativeDisplayRouting')>>,
    Matching<Differing<typeof import('./gui/codearea/cbsMonaco.native'), typeof import('./gui/codearea/cbsMonaco')>>,
]
