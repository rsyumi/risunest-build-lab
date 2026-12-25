/** The error a plugin streams as text or bytes, up to where the stream broke if it did. Only an abort rejects. */
export async function readPluginError(content: ReadableStream<string | Uint8Array>, signal?: AbortSignal): Promise<string> {
    const reader = (signal ? content.pipeThrough(new TransformStream(), { signal }) : content).getReader()
    const decoder = new TextDecoder()
    let text = ''
    try {
        for (;;) {
            const { done, value } = await reader.read()
            if (done) return text + decoder.decode()
            text += typeof value === 'string' ? value : decoder.decode(value, { stream: true })
        }
    } catch (error) {
        if (signal?.aborted) throw error
        console.error(error)
        return text || String(error)
    }
}
