import { invoke } from '@tauri-apps/api/core'
import { consumeBoundedNativeMediaOutput, invokeWithBoundedNativeMediaInput } from '../../storage/nativeMediaIpc'

const PNG_SIGNATURE = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]

/**
 * The PNG the canvas would write for `image`, written natively. Rejects for a picture
 * the canvas has to draw.
 */
export async function nativeReencodePng(image: Uint8Array): Promise<Uint8Array> {
    const result = await invokeWithBoundedNativeMediaInput(invoke, {
        data: image,
        directCommand: 'native_media_reencode_png',
        streamedFinishCommand: 'native_media_reencode_png_finish',
        args: {},
    })
    const output = await consumeBoundedNativeMediaOutput(invoke, result, value => {
        const metadata = value as { mime?: unknown, size?: unknown } | null
        if (!metadata || metadata.mime !== 'image/png') {
            throw new TypeError('Invalid native PNG output')
        }
        return metadata
    })
    if (output.metadata.size !== output.data.byteLength
        || PNG_SIGNATURE.some((byte, index) => output.data[index] !== byte)) {
        throw new TypeError('Invalid native PNG bytes')
    }
    return output.data
}
