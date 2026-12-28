/** A string as the app core takes and returns it: UTF-16 units when it holds an isolated surrogate. */
export type WireText = string | { u: number[] }

const isolatedSurrogate = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/

export function wire(value: string): WireText {
    // Not in every supported WebView; where present it skips the slow scan of long texts.
    const isWellFormed = (String.prototype as { isWellFormed?: (this: string) => boolean }).isWellFormed
    if (typeof value !== 'string' || isWellFormed?.call(value) || !isolatedSurrogate.test(value)) return value
    const u = new Array<number>(value.length)
    for (let index = 0; index < value.length; index++) u[index] = value.charCodeAt(index)
    return { u }
}

export function read(value: WireText): string {
    if (typeof value === 'string') return value
    let text = ''
    for (let index = 0; index < value.u.length; index += 8192) text += String.fromCharCode(...value.u.slice(index, index + 8192))
    return text
}
