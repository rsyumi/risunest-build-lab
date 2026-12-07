import { Sha256 } from '@aws-crypto/sha256-js'

/** A canonical text up to this length is its own digest, which is never longer than the hashed form. */
const INLINE_LENGTH = 40

const HEX = Array.from({ length: 256 }, (_, byte) => byte.toString(16).padStart(2, '0'))

// The hash would encode a string through the global Buffer, which the WebView polyfills slowly.
const encoder = new TextEncoder()

/**
 * Identifies a canonical JSON text: a short text is kept as it is, a longer one by its length and the
 * first 128 bits of its SHA-256 hash. A JSON text never starts with `#`, so the two forms never meet.
 * JSON.stringify escapes lone surrogates, so the UTF-8 the hash reads is distinct for distinct texts.
 */
export function canonicalJsonDigest(json: string): string {
    if (json.length <= INLINE_LENGTH) return json
    const hash = new Sha256()
    hash.update(encoder.encode(json))
    const bytes = hash.digestSync()
    let digest = `#${json.length.toString(36)}:`
    for (let index = 0; index < 16; index++) digest += HEX[bytes[index]]
    return digest
}

/** Whether a canonical JSON text has a digest; a text whose length the digest rules out is not hashed. */
export function canonicalJsonHasDigest(json: string | undefined, digest: string | undefined): boolean {
    if (json === undefined || digest === undefined || json.length <= INLINE_LENGTH) return json === digest
    return digest.startsWith(`#${json.length.toString(36)}:`) && canonicalJsonDigest(json) === digest
}
