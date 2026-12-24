/** An image a model answered with, which the reply names as `key`. */
export interface ReplyImage {
    key: string
    data: string
}

export async function storeReplyImage({ key, data }: ReplyImage, signal?: AbortSignal): Promise<void> {
    const { writeInlayImage } = await import('./files/inlays')
    signal?.throwIfAborted()
    await writeInlayImage(new Image(), { id: key, data: Buffer.from(data, 'base64') })
}
