import type { requestDataResponse } from './request'

/**
 * Reads the reply of a caller that wants one text, whether the provider streamed it or not. `onText` gets the text so far.
 * A list of choices answers with its first one.
 */
export async function readSingleReply(response: requestDataResponse, onText: (text: string) => void):
    Promise<{ type: 'success' | 'fail', result: string }> {
    if (response.type === 'fail') return { type: 'fail', result: response.result }
    if (response.type === 'multiline') return { type: 'success', result: response.result[0]?.[1] ?? '' }
    if (response.type === 'success') return { type: 'success', result: response.result }
    const reader = response.result.getReader()
    let result = ''
    while (true) {
        const { done, value } = await reader.read()
        if (done) return { type: 'success', result }
        result = value[Object.keys(value)[0]] ?? result
        onText(result)
    }
}
