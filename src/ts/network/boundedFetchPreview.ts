const limit = 256 * 1024
const marker = '\n[Body preview truncated]'

export function previewFetchRequest(text: string): string {
    // A slice of a string keeps the whole string in memory, so the cut text is copied.
    return text.length > limit ? new TextDecoder().decode(new TextEncoder().encode(text.slice(0, limit))) + marker : text
}
