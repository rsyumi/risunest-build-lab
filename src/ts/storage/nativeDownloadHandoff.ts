import { invoke } from '@tauri-apps/api/core'

const pieceBytes = 1024 * 1024

function* downloadPieces(data: Uint8Array | string) {
    if (typeof data !== 'string') {
        for (let offset = 0; offset < data.length; offset += pieceBytes) yield data.subarray(offset, offset + pieceBytes)
        return
    }
    const encoder = new TextEncoder()
    const bytes = new Uint8Array(Math.min(pieceBytes, data.length * 3))
    for (let index = 0; index < data.length;) {
        // The extra code unit keeps a surrogate pair at the piece boundary intact.
        const { read, written } = encoder.encodeInto(data.slice(index, index + pieceBytes + 1), bytes)
        index += read
        yield bytes.subarray(0, written)
    }
}

export async function stageNativeDownload(data: Uint8Array | string, signal?: AbortSignal) {
    signal?.throwIfAborted()
    const path = await invoke<string>('native_download_handoff_create')
    const release = () => invoke<void>('native_download_handoff_cleanup', { path })
    try {
        let offset = 0
        for (const chunk of downloadPieces(data)) {
            signal?.throwIfAborted()
            const written = await invoke<number>('native_download_handoff_append', {
                path, offset, chunk: Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength).toString('base64'),
            })
            offset += chunk.length
            if (written !== offset) throw new Error('Download handoff length differs from the written bytes')
        }
        signal?.throwIfAborted()
        return { path, release }
    } catch (error) {
        await release().catch(() => {})
        throw error
    }
}
