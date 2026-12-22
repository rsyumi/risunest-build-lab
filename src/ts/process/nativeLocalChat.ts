export interface LocalChatMessage {
    role: string
    content: string
}

// The page holds one WebLLM engine. Chats take turns, so stopping one never interrupts another.
let turn: Promise<unknown> = Promise.resolve()
const hosts = new Set<object>()

function takeTurn<T>(run: () => Promise<T>): Promise<T> {
    const result = turn.then(run)
    turn = result.catch(() => {})
    return result
}

/** One summary HypaV3 requests from a chat model of this page. The model stays loaded until `host` releases it. */
export function runLocalChat(host: object, messages: LocalChatMessage[], model: string, signal: AbortSignal): Promise<string> {
    hosts.add(host)
    return takeTurn(async () => {
        signal.throwIfAborted()
        const { chatCompletion } = await import('./webllm')
        return chatCompletion(messages, model, {
            max_tokens: 8192,
            temperature: 0,
            extra_body: { enable_thinking: false },
        }, signal)
    })
}

/** Unloads the model once no host uses it. A chat still loading or stopping finishes first. */
export async function releaseLocalChat(host: object | undefined): Promise<void> {
    if (!host || !hosts.delete(host)) return
    await takeTurn(async () => {
        if (hosts.size) return
        const { unloadEngine } = await import('./webllm')
        await unloadEngine()
    }).catch(() => {})
}
