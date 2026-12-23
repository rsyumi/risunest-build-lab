import { Buffer as NodeBuffer } from 'node:buffer'
import { createPublicKey, verify } from 'node:crypto'
import { startOpenAiFixture } from './openaiFixture.mjs'

const tokenHost = 'oauth2.googleapis.com'
const tokenUrl = `https://${tokenHost}/token`

type Reply = { status: number; contentType: string; body: string; utf8ChunkEndOffsets?: number[] }
type Step = { kind: 'mint'; reply: Reply } | { kind: 'generate'; reply: Reply; auth: 'minted' | 'stored' }

function validAssertion(form: string, email: string, key: string) {
    const body = new URLSearchParams(form)
    if (body.get('grant_type') !== 'urn:ietf:params:oauth:grant-type:jwt-bearer') return false
    const parts = body.get('assertion')?.split('.')
    if (parts?.length !== 3) return false
    const [header, claims, signature] = parts
    if (!verify('RSA-SHA256', NodeBuffer.from(`${header}.${claims}`), createPublicKey(key), NodeBuffer.from(signature, 'base64url'))) return false
    const { iss, scope, aud, iat, exp } = JSON.parse(NodeBuffer.from(claims, 'base64url').toString())
    return JSON.parse(NodeBuffer.from(header, 'base64url').toString()).alg === 'RS256'
        && iss === email && scope === 'https://www.googleapis.com/auth/cloud-platform'
        && aud === tokenUrl && Number.isSafeInteger(iat) && exp === iat + 3600
}

/** Map just this Send's two HTTPS destinations onto the owned fixture. Keep credentials off the capture. */
export function vertexExchange(wire: Awaited<ReturnType<typeof startOpenAiFixture>>, options: {
    email: string; key: string; token: string; generationUrl: string; steps: Step[]
}) {
    const { email, key, token, generationUrl, steps } = options
    wire.reset()
    wire.script(steps.map(({ reply, kind }) => ({
        kind: 'text', status: reply.status, contentType: reply.contentType,
        body: kind === 'mint' && reply.status === 200 ? JSON.stringify({ access_token: token }) : reply.body,
    })))
    let unexpected: string | undefined
    const forward = globalThis.fetch
    const fetch = async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        if (url !== tokenUrl && url !== generationUrl || wire.requestCount >= steps.length) {
            unexpected ??= url === tokenUrl ? 'extra mint' : url === generationUrl ? 'extra generation' : 'other destination'
            throw new Error('Unexpected Vertex request')
        }
        const { host, pathname, search } = new URL(url)
        const headers = new Headers(init?.headers)
        headers.set('x-fixture-host', host)
        return forward(wire.origin + pathname + search, { ...init, headers })
    }
    const capture = (caseId: string) => {
        if (unexpected || wire.requestCount !== steps.length) {
            throw new Error(`Unexpected Vertex exchange in ${caseId}, received ${wire.requestCount} requests for ${steps.length} steps (${unexpected ?? "incomplete"})`)
        }
        return steps.map((step, index) => {
            const { headers, method, path, text } = wire.requests[index]
            const expected = new URL(step.kind === 'mint' ? tokenUrl : generationUrl)
            const host = headers['x-fixture-host']
            const contentType = headers['content-type']
            if (method !== 'POST' || host !== expected.host || path !== expected.pathname + expected.search) {
                throw new Error(`Unexpected Vertex destination at step ${index}`)
            }
            const request = { ...step, method, host, path, contentType }
            if (step.kind === 'mint') {
                if (headers.authorization || contentType !== 'application/x-www-form-urlencoded' || !validAssertion(text, email, key)) {
                    throw new Error('Invalid Vertex mint request')
                }
                return request
            }
            if (contentType !== 'application/json' || headers.authorization !== `Bearer ${token}`) {
                throw new Error('Invalid Vertex generation headers')
            }
            return { ...request, body: text }
        })
    }
    return { fetch, capture }
}
