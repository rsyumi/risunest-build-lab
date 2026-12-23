// What the app's `fetch` does with a provider request URL before any network access, for the oracles' fetch stubs:
// `new Request` throws for a URL that does not parse on its own or that has credentials, and the HTTP plugin answers a
// `data:` URL with its decoded body and refuses every other scheme but HTTP.
const platformFetch = globalThis.fetch

export type FetchTarget = { url: string; data?: Response }

export async function fetchTarget(input: unknown): Promise<FetchTarget> {
    const url = new URL(input instanceof URL ? input.href : String(input))
    if (url.username !== '' || url.password !== '') throw new TypeError('Request cannot be constructed from a URL that includes credentials')
    if (url.protocol === 'data:') return { url: url.href, data: await platformFetch(url.href) }
    if (url.protocol !== 'http:' && url.protocol !== 'https:') throw new TypeError(`url scheme not supported: ${url.protocol}`)
    return { url: url.href }
}
