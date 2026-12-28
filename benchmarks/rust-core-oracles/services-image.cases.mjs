// Writes the case files the image generation oracle (services-image.oracle.test.ts) reads: `generateAIImage` for the
// providers webui, NovelAI, dalle, stability, Comfy (legacy and workflow), kei, fal, Imagen, openai-compat and wavespeed,
// plus the provider selection, under
// tests/fixtures/rust-core/services/image. The cases are deterministic and use synthetic values only.
//
// A case assigns `db` over `baseDb`, deletes the keys listed in `unset`, and calls `generateAIImage` once with `call`.
// `replies` answers its requests in order, whichever transport sends one; a request the platform refuses throws
// instead and takes no reply, and the reply to a `data:` URL is what the data URL processor gives for it. A reply is JSON (`json`), text (`text`), bytes (`base64`), a thrown `TypeError`
// (`throws`) or, on a native request only, the string the HTTP plugin rejects with (`rejects`). `engine` names the part of the alert or the rejection that the TypeScript code writes; what follows it is
// text of the JavaScript engine (a `SyntaxError` or `TypeError` message), which the Rust replay compares by error name
// only. `engine: ''` marks a message that is engine text as a whole.
//
// `now` is what `Date.now()` returns. `boundaryTape` stands for the randomness the WebView draws for a multipart
// boundary: sixteen values, each picking one character of `----WebKitFormBoundary` and its sixteen-character suffix.
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { crc32 } from 'node:zlib'

const out = process.argv[2] ?? resolve(dirname(fileURLToPath(import.meta.url)), '../../tests/fixtures/rust-core/services/image')
mkdirSync(out, { recursive: true })

const baseDb = {
    sdProvider: 'webui',
    usePlainFetch: false,
    webUiUrl: 'http://127.0.0.1:7860/',
    sdSteps: 30,
    sdCFG: 7,
    sdConfig: {
        width: 512, height: 512, sampler_name: 'Euler a', script_name: '', denoising_strength: 0.7, enable_hr: false,
        hr_scale: 1.25, hr_upscaler: 'Latent',
    },
    openAIKey: 'synthetic-openai-key',
    dallEQuality: 'standard',
    stabilityModel: 'sd3-large',
    stabllityStyle: '',
    falModel: 'fal-ai/flux/dev',
    falLoraScale: 1,
    ImagenModel: 'imagen-4.0-generate-001',
    ImagenImageSize: '1K',
    ImagenAspectRatio: '1:1',
    ImagenPersonGeneration: 'allow_all',
    google: { accessToken: 'synthetic-google-key', projectId: '' },
    openaiCompatImage: {
        url: 'https://images.example.test/v1/images/generations', key: 'synthetic-compat-key', model: 'synthetic-image-model',
        size: '1024x1024', quality: 'auto',
    },
}

const now = 1_767_225_600_000
const boundaryTape = [0.01, 0.12, 0.25, 0.37, 0.5, 0.62, 0.75, 0.87, 0.99, 0.05, 0.3, 0.45, 0.7, 0.8, 0.9, 0.95]

function write(name, cases) {
    writeFileSync(`${out}/${name}.cases.json`, JSON.stringify({ schema: 1, now, boundaryTape, baseDb, cases }, null, 2) + '\n')
}

const inlay = (prompt = 'a castle on a hill', neg = 'blurry') => ({ prompt, neg, returnSdData: 'inlay' })
const emotion = (prompt = 'a castle on a hill', neg = 'blurry', returnSdData = '') => ({ prompt, neg, returnSdData })

const json = (value, status) => ({ ...(status ? { status } : {}), json: value })
const text = (value, status) => ({ ...(status ? { status } : {}), text: value })
const bytes = (base64, status, headers) => ({ ...(status ? { status } : {}), ...(headers ? { headers } : {}), base64 })
const fetchFailed = { throws: 'fetch failed' }

const jsonLooking = '{"subject": "한글 \\"quoted\\" \\\\ 😀", "n": 1}\n<tag a="b">'
const loneSurrogate = 'castle \ud800 tail'

function writeSet(name, defaults, entries) {
    write(name, entries.map(([id, call, replies, extra = {}]) => ({
        id, ...extra, db: { ...defaults, ...extra.db }, call, replies,
    })))
}

function writeWebui() {
    const images = json({ images: ['iVBORw0KGgo='], parameters: {}, info: '{}' })
    writeSet('webui', { sdProvider: 'webui' }, [
        ['webui-inlay', inlay(), [images]],
        ['webui-emotion', emotion(), [images]],
        ['webui-emotion-returns-mode', emotion('p', 'n', 'kept-value'), [images]],
        ['webui-url-keeps-query-and-fragment', inlay(), [images], { db: { webUiUrl: 'http://127.0.0.1:7860/some/path?x=1&y=a b#frag' } }],
        ['webui-url-normalized', inlay(), [images], { db: { webUiUrl: '  HTTP://LocalHost:80  ' } }],
        ['webui-url-without-slashes', inlay(), [images], { db: { webUiUrl: 'http:127.0.0.1:7861' } }],
        ['webui-url-backslashes', inlay(), [images], { db: { webUiUrl: 'https:\\\\sd.example.test\\ui\\' } }],
        ['webui-url-dot-segments', inlay(), [images], { db: { webUiUrl: 'http://127.0.0.1:7860/a/../b/./c' } }],
        ['webui-url-invalid', inlay(), [], { db: { webUiUrl: 'not a url' }, engine: '' }],
        ['webui-url-empty', emotion(), [], { db: { webUiUrl: '' }, engine: '' }],
        ['webui-url-credentials', inlay(), [], { db: { webUiUrl: 'http://user:secret@127.0.0.1:7860/' }, engine: '"' }],
        ['webui-url-opaque-scheme', inlay(), [], { db: { webUiUrl: 'localhost:7860' }, engine: '"' }],
        ['webui-settings', inlay(), [images], {
            db: {
                sdSteps: 50, sdCFG: 9.5,
                sdConfig: {
                    width: 768, height: 1024, sampler_name: 'DPM++ 2M Karras', script_name: 'x', denoising_strength: 0.35,
                    enable_hr: true, hr_scale: 2, hr_upscaler: '4x-UltraSharp',
                },
            },
        }],
        ['webui-config-partial', inlay(), [images], { db: { sdConfig: { width: 640, sampler_name: null, extra: [1, 2] } } }],
        ['webui-config-malformed', inlay(), [images], { db: { sdConfig: 'malformed', sdSteps: '25', sdCFG: { scale: 7 } } }],
        ['webui-plain-fetch', inlay(), [images], { db: { usePlainFetch: true } }],
        ['webui-prompt-json-looking', inlay(jsonLooking, 'neg "x" \\ \u0001'), [images]],
        ['webui-prompt-lone-surrogate', inlay(loneSurrogate, '\udc00'), [images]],
        ['webui-inlay-http-error-json', inlay(), [json({ error: 'OutOfMemoryError', detail: 'CUDA out of memory' }, 500)]],
        ['webui-emotion-http-error-json', emotion(), [json({ detail: 'Not Found' }, 404)]],
        ['webui-inlay-http-error-text', inlay(), [text('Bad gateway', 502)], { engine: '"' }],
        ['webui-inlay-not-json', inlay(), [text('<html>not json</html>')], { engine: '"' }],
        ['webui-emotion-empty-body', emotion(), [text('')], { engine: '"' }],
        ['webui-inlay-transport-error', inlay(), [fetchFailed]],
        ['webui-emotion-transport-error', emotion(), [fetchFailed]],
        ['webui-inlay-missing-images', inlay(), [json({ parameters: {} })]],
        ['webui-emotion-missing-images', emotion(), [json({})]],
        ['webui-inlay-null-body', inlay(), [json(null)]],
        ['webui-inlay-string-body', inlay(), [json('just text')]],
        ['webui-inlay-empty-images', inlay(), [json({ images: [] })]],
        ['webui-inlay-image-object', inlay(), [json({ images: [{ data: 'x' }] })]],
        ['webui-emotion-image-number', emotion(), [json({ images: [42] })]],
        ['webui-inlay-image-to-string-key', inlay(), [json({ images: [{ toString: 'not callable' }] })]],
        // URL forms `new URL` accepts and serializes, and ones it refuses.
        ['webui-url-ipv6', inlay(), [images], { db: { webUiUrl: 'http://[::1]:7860/old?q#f' } }],
        ['webui-url-numeric-host', inlay(), [images], { db: { webUiUrl: 'http://0x7f.1:7860' } }],
        ['webui-url-empty-user-info', inlay(), [images], { db: { webUiUrl: 'http://@127.0.0.1:7860/' } }],
        ['webui-url-tab-and-spaces', inlay(), [images], { db: { webUiUrl: ' http://sd.example.test:1/a\t/b?x ' } }],
        ['webui-url-numeric-invalid', inlay(), [], { db: { webUiUrl: 'http://1.2.3.4.5:7860', sdConfig: null }, engine: '' }],
        ['webui-url-punycode-invalid', inlay(), [], { db: { webUiUrl: 'http://xn--a.example.test:7860' }, engine: '' }],
        ['webui-url-host-space', inlay(), [], { db: { webUiUrl: 'http://sd example.test:7860' }, engine: '' }],
        ['webui-url-relative', inlay(), [], { db: { webUiUrl: '/sdapi' }, engine: '' }],
        ['webui-url-non-special-host', inlay(), [], { db: { webUiUrl: 'foo://sd.example.test/x?q' }, engine: '"' }],
        ['webui-url-non-special-path', inlay(), [], { db: { webUiUrl: 'FOO:/x?q#f' }, engine: '"' }],
        ['webui-url-non-special-opaque', inlay(), [], { db: { webUiUrl: 'foo:x?q' }, engine: '"' }],
        // The plugin reads a `data:` URL itself; the path setter leaves its opaque path alone.
        ['webui-url-data', inlay(), [images], { db: { webUiUrl: `data:application/json,${JSON.stringify(images.json)}` } }],
    ])
}

function writeDalle() {
    const image = json({ created: 1, data: [{ b64_json: 'iVBORw0KGgo=', revised_prompt: 'x' }] })
    writeSet('dalle', { sdProvider: 'dalle' }, [
        ['dalle-inlay', inlay(), [image]],
        ['dalle-emotion', emotion(), [image]],
        ['dalle-emotion-returns-mode', emotion('p', 'n', 'kept-value'), [image]],
        ['dalle-quality-hd', inlay(), [image], { db: { dallEQuality: 'hd' } }],
        ['dalle-quality-empty', inlay(), [image], { db: { dallEQuality: '' } }],
        ['dalle-quality-number', inlay(), [image], { db: { dallEQuality: 2 } }],
        ['dalle-key-empty', inlay(), [image], { db: { openAIKey: '' } }],
        ['dalle-key-number', inlay(), [image], { db: { openAIKey: 12345 } }],
        ['dalle-key-above-latin1', inlay(), [], { db: { openAIKey: 'synthetic키' }, engine: '"' }],
        ['dalle-plain-fetch', inlay(), [image], { db: { usePlainFetch: true } }],
        ['dalle-prompt-json-looking', inlay(jsonLooking, 'ignored'), [image]],
        ['dalle-prompt-lone-surrogate', inlay(loneSurrogate), [image]],
        ['dalle-inlay-error-status-with-image', inlay(), [json({ data: [{ b64_json: 'QUJD' }] }, 400)]],
        ['dalle-inlay-http-error-json', inlay(), [json({ error: { message: 'Your request was rejected', type: 'invalid_request_error' } }, 400)]],
        ['dalle-inlay-http-error-text', inlay(), [text('upstream connect error', 503)], { engine: '"' }],
        ['dalle-inlay-transport-error', inlay(), [fetchFailed]],
        ['dalle-inlay-missing-data', inlay(), [json({ data: [] })]],
        ['dalle-inlay-b64-number', inlay(), [json({ data: [{ b64_json: 5 }] })]],
        ['dalle-inlay-b64-object', inlay(), [json({ data: [{ b64_json: { a: 1 } }] })]],
        ['dalle-inlay-b64-to-string-key', inlay(), [json({ data: [{ b64_json: { toString: 1 } }] })]],
        ['dalle-emotion-missing-data', emotion(), [json({ data: [{}] })]],
        ['dalle-emotion-http-error-object', emotion(), [json({ error: { message: 'Billing hard limit reached' } }, 400)]],
        ['dalle-emotion-http-error-null', emotion(), [json(null, 500)]],
        ['dalle-emotion-http-error-number', emotion(), [json(7, 500)]],
        ['dalle-emotion-http-error-bool', emotion(), [json(true, 500)]],
        ['dalle-emotion-http-error-string', emotion(), [json('quota exceeded 한글', 429)]],
        ['dalle-emotion-http-error-array', emotion(), [json([72, 105, 300, -1, '65', null, 1.9], 400)]],
        ['dalle-emotion-http-error-image-to-string-key', emotion(), [json({ data: [{ b64_json: { toString: 1 } }] }, 500)]],
        ['dalle-emotion-http-error-string-lead-surrogates', emotion(), [json('x\ud800\ud800', 429)]],
        ['dalle-emotion-http-error-string-lone-surrogates', emotion(), [json('\udc00a𐀀\ud800b\ud800', 429)]],
        ['dalle-emotion-http-error-array-invalid-utf8',emotion(), [json([240, 159, 152, 128, 226, 130, 65, 237, 160, 128, 192, 128, 226, 130], 400)]],
        ['dalle-emotion-http-error-length-text', emotion(), [json({ length: 'x', 0: 72 }, 400)]],
        ['dalle-emotion-http-error-length-null', emotion(), [json({ length: null }, 500)]],
        ['dalle-emotion-http-error-length-negative', emotion(), [json({ length: -1, 0: 72 }, 400)]],
        ['dalle-emotion-http-error-array-like', emotion(), [json({ length: 2, 0: 72, 1: 105, 2: 33 }, 400)]],
        ['dalle-emotion-http-error-array-like-fraction', emotion(), [json({ length: 2.9, 0: 300, 1: '65', '01': 66, x: 1 }, 400)]],
        ['dalle-emotion-http-error-array-like-sparse', emotion(), [json({ length: 3, 1: [105] }, 400)]],
        ['dalle-emotion-http-error-length-too-large', emotion(), [json({ length: 3000000000 }, 400)]],
        ['dalle-emotion-http-error-buffer-json', emotion(), [json({ type: 'Buffer', data: [72, 105] }, 400)]],
        ['dalle-emotion-http-error-buffer-json-not-array', emotion(), [json({ type: 'Buffer', data: 'Hi' }, 400)]],
        ['dalle-emotion-http-error-value-of-number', emotion(), [json({ valueOf: 1 }, 400)], { engine: '' }],
        ['dalle-emotion-http-error-value-of-false', emotion(), [json({ valueOf: false }, 400)]],
        ['dalle-emotion-http-error-value-of-empty', emotion(), [json({ valueOf: '', length: 2 }, 400)]],
        ['dalle-emotion-http-error-value-of-null', emotion(), [json({ valueOf: null, length: 1, 0: 72 }, 400)]],
        ['dalle-emotion-http-error-text', emotion(), [text('Service Unavailable', 503)], { engine: '' }],
        ['dalle-emotion-transport-error', emotion(), [fetchFailed]],
    ])
}

function writeStability() {
    const png = bytes('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYGD4DwABBAEAwS2OUAAAAABJRU5ErkJggg==')
    const key = { stabilityKey: 'synthetic-stability-key' }
    writeSet('stability', { sdProvider: 'stability', ...key }, [
        ['stability-sd3-inlay', inlay(), [png]],
        ['stability-sd3-emotion', emotion(), [png]],
        ['stability-emotion-returns-mode', emotion('p', 'n', 'kept-value'), [png]],
        ['stability-other-model', inlay(), [png], { db: { stabilityModel: 'sd3.5-large-turbo' } }],
        ['stability-core-style', inlay(), [png], { db: { stabilityModel: 'core', stabllityStyle: 'anime' } }],
        ['stability-core-no-style', inlay(), [png], { db: { stabilityModel: 'core', stabllityStyle: '' } }],
        ['stability-ultra', inlay(), [png], { db: { stabilityModel: 'ultra', stabllityStyle: 'anime' } }],
        ['stability-key-absent', inlay(), [png], { unset: ['stabilityKey'] }],
        ['stability-key-padded', inlay(), [png], { db: { stabilityKey: '  padded-key\t' } }],
        ['stability-key-above-latin1', inlay(), [], { db: { stabilityKey: 'synthetic키' }, engine: '' }],
        ['stability-prompt-newlines', inlay('line one\nline two\rline three\r\nend', 'neg\nline'), [png]],
        ['stability-prompt-json-looking', inlay(jsonLooking, '"quoted neg"'), [png]],
        ['stability-prompt-lone-surrogate', inlay(loneSurrogate, 'neg'), [png]],
        ['stability-plain-fetch-ignored', inlay(), [png], { db: { usePlainFetch: true } }],
        ['stability-http-error-json', inlay(), [text('{"name":"bad_request","errors":["prompt: is required"]}', 400)]],
        ['stability-emotion-http-error-text', emotion(), [text('Internal error 한글', 500)]],
        ['stability-http-error-bom', inlay(), [text('﻿{"errors":["x"]}', 403)]],
        ['stability-http-error-invalid-utf8', inlay(), [bytes('4oJB4oI=', 500)]],
        ['stability-json-success-is-image', inlay(), [bytes('eyJmaW5pc2hfcmVhc29uIjoiQ09OVEVOVF9GSUxURVJFRCJ9', 200, { 'content-type': 'application/json' })]],
        ['stability-empty-success', inlay(), [text('')]],
        ['stability-transport-error', inlay(), [fetchFailed]],
        ['stability-emotion-transport-error', emotion(), [fetchFailed]],
    ])
}

function writeFal() {
    const image = json({ images: [{ url: 'https://fal.media/files/synthetic/image.png', width: 512, height: 512 }], seed: 1 })
    const token = { falToken: 'synthetic-fal-token' }
    const lora = (falLora, extra = {}) => ({ falModel: 'fal-ai/flux-lora', falLora, ...extra })
    writeSet('fal', { sdProvider: 'fal', ...token }, [
        ['fal-dev-inlay', inlay(), [image]],
        ['fal-emotion-returns-empty', emotion(), [image]],
        ['fal-emotion-ignores-mode', emotion('p', 'n', 'kept-value'), [image]],
        ['fal-size-from-sd-config', inlay(), [image], { db: { sdConfig: { width: 896, height: '1152' } } }],
        ['fal-lora-plain-path', inlay(), [image], { db: lora('https://example.test/loras/style.safetensors', { falLoraScale: 0.8 }) }],
        ['fal-lora-civitai', inlay(), [image], { db: lora('civitai:12345@67890') }],
        ['fal-lora-urn', inlay(), [image], { db: lora('urn:air:flux1:lora:civitai:111@222@333') }],
        ['fal-lora-civitai-without-version', inlay(), [image], { db: lora('civitai:999') }],
        ['fal-lora-missing', inlay(), [], { db: { falModel: 'fal-ai/flux-lora' } }],
        ['fal-lora-null', inlay(), [], { db: lora(null) }],
        ['fal-pro-drops-safety-checker', inlay(), [image], { db: { falModel: 'fal-ai/flux-pro' } }],
        ['fal-model-path-encoding', inlay(), [image], { db: { falModel: 'fal-ai/some model/한?x=1#f' } }],
        ['fal-token-absent', inlay(), [image], { unset: ['falToken'] }],
        ['fal-plain-fetch', inlay(), [image], { db: { usePlainFetch: true } }],
        ['fal-prompt-json-looking', inlay(jsonLooking, 'unused'), [image]],
        ['fal-http-error-json', inlay(), [json({ detail: [{ loc: ['body', 'prompt'], msg: 'field required' }] }, 422)]],
        ['fal-emotion-http-error-json', emotion(), [json({ detail: 'Unauthorized' }, 401)]],
        ['fal-http-error-text', inlay(), [text('Gateway Timeout', 504)], { engine: '"' }],
        ['fal-missing-url', inlay(), [json({ images: [] })]],
        ['fal-empty-url', emotion(), [json({ images: [{ url: '' }] })]],
        ['fal-transport-error', inlay(), [fetchFailed]],
        ['fal-model-dot-segments', inlay(), [image], { db: { falModel: 'fal-ai/../flux/dev' } }],
    ])
}

function writeImagen() {
    const image = json({ predictions: [{ bytesBase64Encoded: 'iVBORw0KGgo=', mimeType: 'image/jpeg' }] })
    writeSet('imagen', { sdProvider: 'Imagen' }, [
        ['imagen-4-inlay', inlay(), [image]],
        ['imagen-ultra', inlay(), [image], { db: { ImagenModel: 'imagen-4.0-ultra-generate-001', ImagenImageSize: '2K' } }],
        ['imagen-3-without-size', inlay(), [image], { db: { ImagenModel: 'imagen-3.0-generate-002' } }],
        ['imagen-fast-without-size', inlay(), [image], { db: { ImagenModel: 'imagen-4.0-fast-generate-001' } }],
        ['imagen-emotion-mode-ignored', emotion(), [image]],
        ['imagen-aspect-and-person', inlay(), [image], { db: { ImagenAspectRatio: '16:9', ImagenPersonGeneration: 'dont_allow' } }],
        ['imagen-settings-malformed', inlay(), [image], { db: { ImagenAspectRatio: 3, ImagenPersonGeneration: null, ImagenImageSize: ['1K'] } }],
        ['imagen-key-encoding', inlay(), [image], { db: { google: { accessToken: 'a b"c<d>#frag', projectId: '' } } }],
        ['imagen-key-empty', inlay(), [image], { db: { google: { accessToken: '', projectId: '' } } }],
        ['imagen-model-encoding', inlay(), [image], { db: { ImagenModel: 'custom model' } }],
        ['imagen-plain-fetch', inlay(), [image], { db: { usePlainFetch: true } }],
        ['imagen-prompt-json-looking', inlay(jsonLooking), [image]],
        ['imagen-mime-missing', inlay(), [json({ predictions: [{ bytesBase64Encoded: 'QUJD' }] })]],
        ['imagen-mime-empty', emotion(), [json({ predictions: [{ bytesBase64Encoded: 'QUJD', mimeType: '' }] })]],
        ['imagen-http-error-json', inlay(), [json({ error: { code: 400, message: 'Invalid prompt', status: 'INVALID_ARGUMENT' } }, 400)]],
        ['imagen-http-error-text', emotion(), [text('Forbidden', 403)], { engine: '"' }],
        ['imagen-missing-predictions', inlay(), [json({})]],
        ['imagen-filtered-prediction', inlay(), [json({ predictions: [{ raiFilteredReason: 'filtered' }] })]],
        ['imagen-transport-error', inlay(), [fetchFailed]],
    ])
}

function writeOpenaiCompat() {
    const image = json({ data: [{ b64_json: 'iVBORw0KGgo=' }] })
    const config = (fields) => ({ openaiCompatImage: { ...baseDb.openaiCompatImage, ...fields } })
    writeSet('openai-compat', { sdProvider: 'openai-compat' }, [
        ['compat-inlay', inlay(), [image]],
        ['compat-emotion', emotion(), [image]],
        ['compat-emotion-returns-mode', emotion('p', 'n', 'kept-value'), [image]],
        ['compat-no-key', inlay(), [image], { db: config({ key: '' }) }],
        ['compat-no-model', inlay(), [image], { db: config({ model: '' }) }],
        ['compat-default-size-and-quality', inlay(), [image], { db: config({ size: '', quality: '' }) }],
        ['compat-model-number', inlay(), [image], { db: config({ model: 3, size: 0 }) }],
        ['compat-url-missing', inlay(), [], { db: config({ url: '' }) }],
        ['compat-url-missing-emotion', emotion(), [], { db: { openaiCompatImage: { key: 'k' } } }],
        ['compat-url-invalid', inlay(), [], { db: config({ url: 'not a url' }), engine: '"' }],
        ['compat-url-credentials', emotion(), [], { db: config({ url: 'https://user:pw@images.example.test/v1' }), engine: '"' }],
        ['compat-local-url', inlay(), [image], { db: config({ url: 'http://127.0.0.1:5000/v1/images/generations?api-version=1' }) }],
        ['compat-key-above-latin1', inlay(), [], { db: config({ key: '키' }), engine: '"' }],
        ['compat-plain-fetch', inlay(), [image], { db: { usePlainFetch: true } }],
        ['compat-prompt-json-looking', inlay(jsonLooking), [image]],
        ['compat-inlay-error-status-with-image', inlay(), [json({ data: [{ b64_json: 'QUJD' }] }, 500)]],
        ['compat-inlay-http-error-json', inlay(), [json({ error: { message: 'model not found' } }, 404)]],
        ['compat-emotion-http-error-json', emotion(), [json({ error: { message: 'model not found' } }, 404)]],
        ['compat-emotion-http-error-image-to-string-key', emotion(), [json({ data: [{ b64_json: { toString: 1 } }] }, 500)]],
        ['compat-emotion-missing-data', emotion(), [json({ data: null })]],
        ['compat-inlay-not-json', inlay(), [text('Internal Server Error', 500)], { engine: '"' }],
        ['compat-inlay-transport-error', inlay(), [fetchFailed]],
        ['compat-emotion-transport-error', emotion(), [fetchFailed]],
        ['compat-url-numeric-invalid', inlay(), [], { db: config({ url: 'http://256.1.1.1:8080/v1/images' }), engine: '"' }],
    ])
}

function writeSelection() {
    writeSet('selection', {}, [
        ['selection-empty-provider', inlay(), [], { db: { sdProvider: '' } }],
        ['selection-empty-provider-emotion', emotion(), [], { db: { sdProvider: '' } }],
        ['selection-unknown-provider', inlay(), [], { db: { sdProvider: 'midjourney' } }],
        ['selection-case-differs', inlay(), [], { db: { sdProvider: 'WebUI' } }],
        ['selection-imagen-lower-case', emotion(), [], { db: { sdProvider: 'imagen' } }],
        ['selection-number-provider', inlay(), [], { db: { sdProvider: 7 } }],
    ])
}

// NovelAI. A case also lists the values `Math.random` returns (`random`), `generateAIImage`'s `options`, the character
// (its `image` left out when `character` has none), the bytes `readImage` returns per path (`assets`, base64; another
// path throws) and the PNG the canvas encodes (`canvas`, base64; null for no blob). Archives and images are built here
// from stored deflate blocks or fixed bytes, so the fixtures do not depend on a compressor.
const u16 = value => { const out = Buffer.alloc(2); out.writeUInt16LE(value); return out }
const u32 = value => { const out = Buffer.alloc(4); out.writeUInt32LE(value); return out }
const be32 = value => { const out = Buffer.alloc(4); out.writeUInt32BE(value); return out }

function storedDeflate(data) {
    const blocks = []
    for (let at = 0; at < data.length || blocks.length === 0; at += 65535) {
        const block = data.subarray(at, at + 65535)
        blocks.push(Buffer.from([at + 65535 >= data.length ? 1 : 0]), u16(block.length), u16(~block.length & 0xffff), block)
    }
    return Buffer.concat(blocks)
}

function adler32(data) {
    let a = 1, b = 0
    for (const byte of data) { a = (a + byte) % 65521; b = (b + a) % 65521 }
    return ((b << 16) | a) >>> 0
}

function pngChunk(type, data) {
    const body = Buffer.concat([Buffer.from(type, 'latin1'), data])
    return Buffer.concat([be32(data.length), body, be32(crc32(body))])
}

// An RGB PNG of one colour.
function png(width, height, rgb = [200, 40, 40]) {
    const header = Buffer.alloc(13)
    header.writeUInt32BE(width, 0)
    header.writeUInt32BE(height, 4)
    header[8] = 8
    header[9] = 2
    const row = Buffer.from([0, ...Array.from({ length: width }, () => rgb).flat()])
    const pixels = Buffer.concat(Array.from({ length: height }, () => row))
    const stream = Buffer.concat([Buffer.from([0x78, 0x01]), storedDeflate(pixels), be32(adler32(pixels))])
    return Buffer.concat([Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]), pngChunk('IHDR', header), pngChunk('IDAT', stream), pngChunk('IEND', Buffer.alloc(0))])
}

// A zip archive. An entry is stored (method 0) or deflated with stored blocks (method 8) unless it brings its
// `compressed` bytes; its name is UTF-8 with the UTF-8 flag, or Latin-1 without it.
function zip(entries, comment = '') {
    const locals = []
    const centrals = []
    let offset = 0
    for (const { name, data, method = 0, compressed, latin1 = false } of entries) {
        const nameBytes = Buffer.from(name, latin1 ? 'latin1' : 'utf8')
        const body = compressed ?? (method === 8 ? storedDeflate(data) : data)
        const fields = [u16(latin1 ? 0 : 0x0800), u16(method), u16(0), u16(0x21), u32(crc32(data)), u32(body.length), u32(data.length), u16(nameBytes.length), u16(0)]
        const local = Buffer.concat([u32(0x04034b50), u16(20), ...fields, nameBytes, body])
        centrals.push(Buffer.concat([u32(0x02014b50), u16(20), u16(20), ...fields, u16(0), u16(0), u16(0), u32(0), u32(offset), nameBytes]))
        locals.push(local)
        offset += local.length
    }
    const directory = Buffer.concat(centrals)
    const note = Buffer.from(comment)
    return Buffer.concat([
        ...locals, directory, u32(0x06054b50), u16(0), u16(0), u16(entries.length), u16(entries.length), u32(directory.length), u32(offset), u16(note.length), note,
    ])
}

// The raw deflate stream of `deflatedText`, fixed Huffman codes with one back reference.
const deflatedText = 'synthetic deflated image bytes, synthetic deflated image bytes'
const deflatedStream = '2baecc2bc9482dc94c5648494dcb492c494d51c8cc4d4c4f5548aa2c492dd65128c62b0f00'

const naiConfig = {
    width: 1024, height: 1024, sampler: 'k_euler_ancestral', noise_schedule: 'karras', steps: 28, scale: 5, cfg_rescale: 0, sm: true,
    sm_dyn: false, noise: 0, strength: 0.6, image: '', base64image: '', InfoExtracted: 1, autoSmea: false, legacy_uc: false, use_coords: false,
    v4_prompt: { caption: { base_caption: '', char_captions: [] }, use_coords: false, use_order: true },
    v4_negative_prompt: { caption: { base_caption: '', char_captions: [] }, legacy_uc: false },
    variety_plus: false, decrisp: false, reference_mode: '', character_image: '', character_base64image: '', style_aware: false,
}

function writeNovelai() {
    const b64 = (data) => Buffer.from(data).toString('base64')
    const entry = (name, content, extra = {}) => ({ name, data: Buffer.from(content), ...extra })
    const archive = (...entries) => bytes(b64(zip(entries)))
    const image = archive(entry('image_0.png', 'synthetic png bytes'))
    const nai = (fields) => ({ NAIImgConfig: { ...naiConfig, ...fields } })
    const model = (NAIImgModel) => ({ NAIImgModel })
    const vibe = (encodings, fields = {}) => nai({ reference_mode: 'vibe', vibe_data: { identifier: 'synthetic', version: 1, encodings }, ...fields })
    const encoding = (value, informationExtracted = 1) => ({ encoding: value, params: { information_extracted: informationExtracted } })
    const stored = (fields) => nai({ reference_mode: 'character', character_image: 'reference.png', ...fields })
    const ownImage = 'assets/synthetic-character.png'
    const ownJpeg = 'assets/synthetic-character.jpg'
    const assets = { [ownImage]: b64(png(3, 7)) }
    const canvas = b64(png(2, 2, [0, 0, 0]))
    const jpeg = b64(readFileSync(resolve(dirname(fileURLToPath(import.meta.url)), '../../tests/fixtures/images/still.jpg')))
    const reference = b64(png(5, 4))
    if (!reference.slice(16).includes('A')) throw new Error('the padded reference needs an A to percent-encode')
    const padded = `${reference.slice(0, 8)} \n${reference.slice(8, 16)}\t${reference.slice(16).replace('A', '%41')}  `
    const emptySource = { db: { NAII2I: true }, character: { image: ownImage }, assets: { [ownImage]: '' } }
    const entries = [
        ['novelai-inlay', inlay(), [image]],
        ['novelai-emotion', emotion(), [image]],
        ['novelai-emotion-returns-mode', emotion('p', 'n', 'kept-value'), [image]],
        ['novelai-v45-curated', inlay(), [image], { db: model('nai-diffusion-4-5-curated') }],
        ['novelai-v4-full', inlay(), [image], { db: model('nai-diffusion-4-full') }],
        ['novelai-v4-curated', inlay(), [image], { db: model('nai-diffusion-4-curated-preview') }],
        ['novelai-v3', inlay(), [image], { db: { ...model('nai-diffusion-3'), ...nai({ decrisp: true, sm: false, sm_dyn: true }) } }],
        ['novelai-furry-v3', inlay(), [image], { db: model('nai-diffusion-furry-3') }],
        ['novelai-v2', inlay(), [image], { db: model('nai-diffusion-2') }],
        ['novelai-other-model', inlay(), [image], { db: model('synthetic-model') }],
        ['novelai-model-array', inlay(), [image], { db: model(['nai-diffusion-3']) }],
        ['novelai-model-number', inlay(), [], { db: model(3), engine: '' }],
        ['novelai-orientation-landscape', inlay(), [image], { db: nai({ width: 640, height: 1024 }), options: { orientation: 'landscape' } }],
        ['novelai-orientation-portrait', emotion(), [image], { db: nai({ width: 1024, height: 640 }), options: { orientation: 'portrait' } }],
        ['novelai-orientation-string-size', inlay(), [image], { db: nai({ width: '832', height: 1216 }), options: { orientation: 'landscape' } }],
        ['novelai-orientation-size-missing', inlay(), [image], { db: nai({ width: undefined }), options: { orientation: 'portrait' } }],
        ['novelai-size-as-stored', inlay(), [image], { db: nai({ width: '768', height: null }) }],
        ['novelai-orientation-array-size', inlay(), [image], { db: nai({ width: [832], height: [] }), options: { orientation: 'portrait' } }],
        ['novelai-orientation-to-string-key', inlay(), [], { db: nai({ width: { toString: 1 } }), options: { orientation: 'landscape' } }],
        ['novelai-variety-plus-object-size', inlay(), [image], { db: nai({ variety_plus: true, width: { w: 1 } }) }],
        ['novelai-variety-plus-v45', inlay(), [image], { db: nai({ variety_plus: true, width: 832, height: 1216 }) }],
        ['novelai-variety-plus-v4', inlay(), [image], { db: { ...model('nai-diffusion-4-full'), ...nai({ variety_plus: true }) } }],
        ['novelai-variety-plus-v3', inlay(), [image], { db: { ...model('nai-diffusion-3'), ...nai({ variety_plus: true, width: 640 }) } }],
        ['novelai-variety-plus-other-model', inlay(), [image], { db: { ...model('synthetic-model'), ...nai({ variety_plus: true }) } }],
        ['novelai-variety-plus-other-model-throwing-size', inlay(), [image], { db: { ...model('nai-diffusion-2'), ...nai({ variety_plus: true, width: { toString: 1 } }) } }],
        ['novelai-variety-plus-bad-size', inlay(), [image], { db: nai({ variety_plus: true, width: 'wide' }) }],
        ['novelai-config-sparse', inlay(), [image], { db: { NAIImgConfig: { width: 512, height: 768 } } }],
        ['novelai-config-values-as-stored', inlay(), [image], {
            db: nai({ sampler: ['k_euler'], steps: '28', scale: null, cfg_rescale: { x: 1 }, noise_schedule: true, legacy_uc: 'yes' }),
        }],
        ['novelai-seed-bounds', inlay(), [image], { random: [0, 0.9999999999999999, 0.5] }],
        ['novelai-key-empty', inlay(), [image], { db: { NAIApiKey: '' } }],
        ['novelai-key-number', inlay(), [image], { db: { NAIApiKey: 12345 } }],
        ['novelai-key-above-latin1', inlay(), [], { db: { NAIApiKey: 'synthetic키' }, engine: '' }],
        ['novelai-plain-fetch', inlay(), [image], { db: { usePlainFetch: true } }],
        ['novelai-url-invalid', emotion(), [], { db: { NAIImgUrl: 'not a url' }, engine: '' }],
        ['novelai-prompt-weighting', inlay('a (castle), \\(literal\\), ((strong)) ♧ ♤ \\\\(x', 'neg (kept)'), [image]],
        ['novelai-prompt-json-looking', inlay(jsonLooking, jsonLooking), [image]],
        ['novelai-prompt-lone-surrogate', inlay(loneSurrogate, '\udc00'), [image]],
        ['novelai-characters', inlay('two (friends)', 'fog'), [image], {
            options: { characters: [{ prompt: '1girl, (red hair), \\(cosplay\\)', negative: 'hat, (cap)', x: 0.25, y: 0.5 }, { prompt: '1boy' }] },
        }],
        ['novelai-characters-placed-automatically', inlay(), [image], { options: { characters: [{ prompt: 'a', x: 0, y: 0 }, { prompt: 'b' }] } }],
        ['novelai-characters-one-placed-by-y', emotion(), [image], { options: { characters: [{ prompt: 'a' }, { prompt: 'b', y: 0.1 }] } }],
        ['novelai-characters-position-bounds', inlay(), [image], {
            options: { characters: [{ prompt: 'a', x: -1, y: 1.5 }, { prompt: 'b', x: '0.5', y: null }, { prompt: 'c', x: 0.9, y: 1e-9 }] },
        }],
        ['novelai-characters-coords-forced-on', inlay(), [image], { options: { characters: [{ prompt: 'a' }], use_coords: true } }],
        ['novelai-characters-coords-forced-off', inlay(), [image], { options: { characters: [{ prompt: 'a', x: 0.3 }], use_coords: false } }],
        ['novelai-characters-coords-not-a-boolean', inlay(), [image], { options: { characters: [{ prompt: 'a', x: 0.3 }], use_coords: 'false' } }],
        ['novelai-coords-without-characters', inlay(), [image], { options: { use_coords: true } }],
        ['novelai-characters-empty', inlay(), [image], { options: { characters: [], use_coords: null } }],
        ['novelai-characters-not-a-list', inlay(), [image], { options: { characters: { prompt: 'a', x: 0.3 } } }],
        ['novelai-characters-odd-entries', inlay(), [image], { options: { characters: [null, {}, 'text', 5, ['x'], { prompt: null, negative: null }] } }],
        ['novelai-characters-prompt-not-text', inlay(), [], { options: { characters: [{ prompt: 5 }] }, engine: '' }],
        ['novelai-characters-prompt-before-the-model', inlay(), [], { db: model(3), options: { characters: [{ prompt: { a: 1 } }] }, engine: '' }],
        ['novelai-characters-negative-as-stored', inlay(), [image], { options: { characters: [{ prompt: '', negative: 5 }, { prompt: 'b', negative: { a: [1] } }] } }],
        ['novelai-characters-lone-surrogate', inlay(), [image], { options: { characters: [{ prompt: loneSurrogate, negative: '\udc00' }] } }],
        ['novelai-characters-with-orientation', inlay(), [image], {
            db: nai({ width: 640, height: 1024 }), options: { orientation: 'landscape', characters: [{ prompt: 'a', x: 0.4, y: 0.6 }] },
        }],
        ['novelai-characters-v3', inlay(), [image], { db: model('nai-diffusion-3'), options: { characters: [{ prompt: 'a', x: 0.4 }] } }],
        ['novelai-characters-v4-with-variety-plus', inlay(), [image], {
            db: { ...model('nai-diffusion-4-full'), ...nai({ variety_plus: true }) }, options: { characters: [{ prompt: 'a', x: 0.4 }] },
        }],
        ['novelai-characters-with-a-character-reference', inlay(), [image], {
            db: stored({ character_base64image: reference }), canvas, options: { characters: [{ prompt: 'a', x: 0.4 }] },
        }],
        ['novelai-characters-with-i2i', inlay(), [image], {
            db: { NAII2I: true, ...nai({ image: 'source.png', base64image: 'QUJD' }) }, options: { characters: [{ prompt: 'a', x: 0.4 }] },
        }],
        ['novelai-vibe-first-encoding', inlay(), [image], {
            db: vibe({ 'v4-5full': { first: encoding('ENC-FIRST'), second: encoding('ENC-SECOND') } }, { reference_strength_multiple: [0.7, 0.2] }),
        }],
        ['novelai-vibe-selection', inlay(), [image], {
            db: vibe({ v4full: { a: encoding('ENC-A', 1), b: encoding('ENC-B', 0.5) } }, { vibe_model_selection: 'v4full', InfoExtracted: 0.5 }),
        }],
        ['novelai-vibe-selection-default-information', inlay(), [image], {
            db: vibe({ v4curated: { a: encoding('ENC-A', 0.7), b: encoding('ENC-B', 1) } }, { vibe_model_selection: 'v4curated', InfoExtracted: 0 }),
        }],
        ['novelai-vibe-selection-strict', inlay(), [image], {
            db: vibe({ 'v4-5full': { a: encoding('ENC-A', 1) } }, { vibe_model_selection: 'v4-5full', InfoExtracted: '1' }),
        }],
        ['novelai-vibe-selection-unicode-key', inlay(), [image], { db: vibe({ '모델': { a: encoding('ENC-U') } }, { vibe_model_selection: '모델' }) }],
        ['novelai-vibe-model-group-missing', inlay(), [image], { db: vibe({ v4full: { a: encoding('ENC-A') } }) }],
        ['novelai-vibe-default-strength', inlay(), [image], { db: vibe({ 'v4-5full': { a: encoding('ENC-A') } }, { reference_strength_multiple: [] }) }],
        ['novelai-vibe-strength-string', inlay(), [image], { db: vibe({ 'v4-5full': { a: encoding('ENC-A') } }, { reference_strength_multiple: 'xyz' }) }],
        ['novelai-vibe-other-model', inlay(), [image], { db: { ...model('nai-diffusion-3'), ...vibe({ 'v4-5full': { a: encoding('ENC-A') } }) } }],
        ['novelai-vibe-index-keys-first', inlay(), [image], { db: vibe({ 'v4-5full': { b: encoding('ENC-B'), 10: encoding('ENC-10'), 2: encoding('ENC-2') } }) }],
        ['novelai-vibe-encoding-missing', inlay(), [image], { db: vibe({ 'v4-5full': { a: { params: {} } } }) }],
        ['novelai-vibe-entry-without-params', inlay(), [], { db: vibe({ 'v4-5full': { a: { encoding: 'ENC-A' } } }, { vibe_model_selection: 'v4-5full' }) }],
        ['novelai-vibe-empty-key', inlay(), [image], { db: vibe({ 'v4-5full': { '': encoding('ENC-EMPTY') } }) }],
        ['novelai-character-stored-image', inlay(), [image], { db: stored({ character_base64image: reference }), canvas }],
        ['novelai-character-own-image', emotion(), [image], { db: nai({ reference_mode: 'character' }), character: { image: ownImage }, assets, canvas }],
        ['novelai-character-own-jpeg', inlay(), [image], { db: nai({ reference_mode: 'character' }), character: { image: ownJpeg }, assets: { [ownJpeg]: jpeg }, canvas }],
        ['novelai-character-style-aware', inlay(), [image], {
            db: { ...model('nai-diffusion-4-5-curated'), ...stored({ style_aware: true, character_base64image: b64(png(8, 2)) }) }, canvas,
        }],
        ['novelai-character-no-blob', inlay(), [image], { db: stored({ character_base64image: reference }), canvas: null }],
        ['novelai-character-padded-base64', inlay(), [image], { db: stored({ character_base64image: padded }), canvas }],
        ['novelai-character-asset-missing', inlay(), [], { db: nai({ reference_mode: 'character' }), character: { image: 'assets/missing.png' } }],
        ['novelai-character-image-undefined', inlay(), [], { db: nai({ reference_mode: 'character' }), character: {} }],
        ['novelai-character-other-model', inlay(), [image], { db: { ...model('nai-diffusion-4-full'), ...nai({ reference_mode: 'character' }) }, character: { image: ownImage }, assets }],
        ['novelai-character-not-an-image', inlay(), [], { db: stored({ character_base64image: b64('not an image at all') }) }],
        ['novelai-character-invalid-base64', emotion(), [], { db: stored({ character_base64image: 'not base64!' }) }],
        ['novelai-character-stored-to-string-key', inlay(), [image], { db: stored({ character_base64image: { toString: 1 } }) }],
        ['novelai-character-empty-asset', inlay(), [], { db: nai({ reference_mode: 'character' }), character: { image: ownImage }, assets: { [ownImage]: '' } }],
        ['novelai-i2i-stored-image', inlay(), [image], { db: { NAII2I: true, ...nai({ image: 'source.png', base64image: 'QUJD' }) } }],
        ['novelai-i2i-own-image', emotion(), [image], { db: { NAII2I: true, ...nai({ strength: 0, noise: 0.25 }) }, character: { image: ownImage }, assets }],
        ['novelai-i2i-asset-missing', inlay(), [], { db: { NAII2I: true }, character: { image: 'assets/missing.png' } }],
        ['novelai-i2i-with-character-reference', inlay(), [image], {
            db: { NAII2I: true, ...nai({ reference_mode: 'character' }) }, character: { image: ownImage }, assets, canvas,
        }],
        ['novelai-i2i-no-source-error-json', inlay(), [json({ statusCode: 400, message: 'missing input' }, 400)], emptySource],
        ['novelai-i2i-no-source-error-text', emotion(), [text('Unauthorized', 401)], { ...emptySource, engine: '' }],
        ['novelai-i2i-no-source-ok-object', inlay(), [json({ ok: true })], emptySource],
        ['novelai-i2i-no-source-ok-null', emotion(), [json(null)], emptySource],
        ['novelai-zip-jpg-before-png', inlay(), [archive(entry('notes.txt', 'n'), entry('b.JPG', 'jpeg bytes'), entry('c.png', 'png bytes'))]],
        ['novelai-zip-png-before-jpeg', emotion(), [archive(entry('image_0.png', 'png first'), entry('x.jpeg', 'jpeg second'))]],
        ['novelai-zip-no-image', inlay(), [archive(entry('readme.txt', 'x'), entry('image.webp', 'y'))]],
        ['novelai-zip-no-entries', emotion(), [archive()]],
        ['novelai-not-a-zip', inlay(), [bytes(b64('PK this is not an archive'))]],
        ['novelai-not-a-zip-emotion', emotion(), [bytes(b64('{"error":"a JSON body with status 200"}'))]],
        ['novelai-zip-deflated', inlay(), [archive(entry('image.png', 'stored deflate blocks', { method: 8 }))]],
        ['novelai-zip-fixed-huffman', inlay(), [archive(entry('image.png', deflatedText, { method: 8, compressed: Buffer.from(deflatedStream, 'hex') }))]],
        ['novelai-zip-unknown-method', inlay(), [archive(entry('image.png', 'x', { method: 12 }))]],
        ['novelai-zip-unknown-method-elsewhere', emotion(), [archive(entry('image.png', 'ok'), entry('other.bin', 'x', { method: 99 }))]],
        ['novelai-zip-duplicate-name', inlay(), [archive(entry('a.png', 'first'), entry('b.png', 'second'), entry('a.png', 'third'))]],
        ['novelai-zip-latin1-name', inlay(), [archive(entry('bild-ä.PNG', 'latin1 named', { latin1: true }))]],
        ['novelai-zip-comment', inlay(), [bytes(b64(zip([entry('image.png', 'commented')], 'synthetic comment')))]],
        ['novelai-zip-empty-image', emotion(), [archive(entry('empty.png', ''))]],
        ['novelai-http-error-text', inlay(), [bytes(b64('Internal error 한글'), 500)]],
        ['novelai-http-error-json-emotion', emotion(), [bytes(b64('{"statusCode":402,"message":"An active subscription is required"}'), 402)]],
        ['novelai-transport-error', inlay(), [fetchFailed]],
        ['novelai-transport-error-emotion', emotion(), [fetchFailed]],
        ['novelai-url-ipv6', inlay(), [image], { db: { NAIImgUrl: 'http://[::1]:7860/old?q#f' } }],
    ]
    const defaults = {
        sdProvider: 'novelai', NAIImgUrl: 'https://image.novelai.example.test/ai/generate-image', NAIApiKey: 'synthetic-nai-key',
        NAIImgModel: 'nai-diffusion-4-5-full', NAII2I: false, NAIImgConfig: naiConfig,
    }
    writeSet('novelai', defaults, entries.map(([id, call, replies, extra = {}]) => [id, call, replies, { random: [0.5, 0.25, 0.75], ...extra }]))
}

writeWebui()
writeDalle()
writeStability()
writeFal()
writeImagen()
writeOpenaiCompat()
writeSelection()
writeNovelai()

// The polling providers (comfy, comfyui, wavespeed) and kei. `Date.now()` starts at `now` and moves only by the
// `setTimeout` delays the code waits out and by a reply's `elapse`, the milliseconds its request took. `random` is the
// `Math.random()` tape of a case; `character.image` is the character's stored image, which `readImage` reads through
// the file plugin's `readFile` as `asset` says (`base64` bytes, `missing` for nothing, or a string it `throws`);
// `fallbackToken` is `localStorage.fallbackRisuToken`, absent when the case leaves it out; `hub: 'nightly'` selects
// the nightly account server.
const pixel = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYGD4DwABBAEAwS2OUAAAAABJRU5ErkJggg=='
const comfyWorkflow = {
    3: {
        class_type: 'KSampler',
        inputs: { seed: 156680208700286, steps: 20, cfg: 8, sampler_name: 'euler', model: ['4', 0], positive: ['6', 0], negative: ['7', 0], latent_image: ['5', 0] },
    },
    4: { class_type: 'CheckpointLoaderSimple', inputs: { ckpt_name: 'synthetic.safetensors' } },
    5: { class_type: 'EmptyLatentImage', inputs: { width: 512, height: 512, batch_size: 1 } },
    6: { class_type: 'CLIPTextEncode', inputs: { text: '{{risu_prompt}}, masterpiece', clip: ['4', 1] } },
    7: { class_type: 'CLIPTextEncode', inputs: { text: 'lowres, {{risu_neg}}', clip: ['4', 1] } },
    9: { class_type: 'SaveImage', inputs: { filename_prefix: 'risu', images: ['8', 0] } },
}
const comfyConfig = { workflow: JSON.stringify(comfyWorkflow), posNodeID: '6', posInputName: 'text', negNodeID: '7', negInputName: 'text', timeout: 30 }
const comfy = (fields) => ({ comfyConfig: { ...comfyConfig, ...fields } })
const workflow = (value) => comfy({ workflow: typeof value === 'string' ? value : JSON.stringify(value) })
const arrayInputs = (fields) => comfy({ workflow: JSON.stringify({ 6: { inputs: ['a', 'b'] }, 7: { inputs: {} } }), ...fields })
const promptId = 'synthetic-prompt-0001'
const submitted = json({ prompt_id: promptId, number: 1, node_errors: {} })
const pending = json({})
const imageInfo = { filename: 'risu_00001_.png', subfolder: '', type: 'output' }
const finished = (outputs = { 9: { images: [imageInfo] } }, id = promptId) => json({ [id]: { prompt: [], outputs, status: { status_str: 'success', completed: true } } })
const view = bytes(pixel)
const generated = [submitted, finished(), view]
const slow = (reply, elapse) => ({ ...reply, elapse })
// One ComfyUI answer that serves as the submission, the history and the view.
const dataComfy = JSON.stringify({ prompt_id: 'data-prompt', 'data-prompt': { outputs: { 9: { images: [{ filename: 'a.png', subfolder: '', type: 'output' }] } } } })
const pluginFailed = (url) => ({ rejects: `error sending request for url (${url})` })

function writeComfy() {
    writeSet('comfy', { sdProvider: 'comfy', comfyUiUrl: 'http://127.0.0.1:8188', ...comfy({}) }, [
        ['comfy-inlay', inlay(), generated],
        ['comfy-emotion', emotion(), generated],
        ['comfy-emotion-returns-mode', emotion('p', 'n', 'kept-value'), generated],
        ['comfy-polls-until-finished', inlay(), [submitted, pending, slow(pending, 250), finished(), view]],
        ['comfy-timeout', inlay(), [submitted, pending, pending, pending], { db: comfy({ timeout: 2 }) }],
        ['comfy-timeout-slow-history', emotion(), [submitted, slow(pending, 1500)], { db: comfy({ timeout: 1 }) }],
        ['comfy-timeout-zero', inlay(), [submitted, pending], { db: comfy({ timeout: 0 }) }],
        ['comfy-timeout-text', inlay(), [submitted, pending, pending], { db: comfy({ timeout: '1' }) }],
        ['comfy-timeout-missing-polls-on', inlay(), [submitted, pending, pending, pending, finished(), view], { db: comfy({ timeout: undefined }) }],
        ['comfy-url-api', inlay(), generated, { db: { comfyUiUrl: 'http://127.0.0.1:8188/api' } }],
        ['comfy-url-api-query-dropped', inlay(), generated, { db: { comfyUiUrl: 'http://127.0.0.1:8188/x?q=1/api' } }],
        ['comfy-url-base-path-dropped', inlay(), generated, { db: { comfyUiUrl: 'HTTP://Comfy.Example.Test:8188/ui/index.html?x=1#f' } }],
        ['comfy-url-invalid', inlay(), [], { db: { comfyUiUrl: 'not a url' }, engine: '' }],
        ['comfy-url-opaque', inlay(), [], { db: { comfyUiUrl: 'localhost:8188' }, engine: '' }],
        ['comfy-url-credentials', inlay(), [], { db: { comfyUiUrl: 'http://user:pw@127.0.0.1:8188' }, engine: 'Error: "' }],
        ['comfy-workflow-not-json', inlay(), [], { db: workflow('not json'), engine: '' }],
        ['comfy-workflow-empty', inlay(), [], { db: workflow(''), engine: '' }],
        ['comfy-workflow-null', inlay(), [], { db: workflow('null') }],
        ['comfy-node-missing', inlay(), [], { db: comfy({ posNodeID: '99' }) }],
        ['comfy-node-string', inlay(), [], { db: workflow({ 6: 'text', 7: { inputs: {} } }) }],
        ['comfy-inputs-string', inlay(), [], { db: workflow({ 6: { inputs: 'abc' } }) }],
        ['comfy-inputs-string-index', inlay(), [], { db: comfy({ workflow: '{"6":{"inputs":"abc"}}', posInputName: '1' }) }],
        ...[['index', '1'], ['index-past-the-end', '4'], ['index-not-canonical', '01'], ['name', 'text'], ['inherited-name', 'map'], ['proto', '__proto__']]
            .map(([id, posInputName]) => [`comfy-inputs-array-${id}`, inlay(), generated, { db: arrayInputs({ posInputName }) }]),
        ...[['shorter', '1'], ['longer', ' 0x4 '], ['empty', '']]
            .map(([id, length]) => [`comfy-inputs-array-length-${id}`, inlay(length), generated, { db: arrayInputs({ posInputName: 'length' }) }]),
        ...[['text', 'a castle'], ['negative', '-1'], ['fraction', '1.5'], ['too-long', '4294967296']]
            .map(([id, length]) => [`comfy-inputs-array-length-${id}`, inlay(length), [], { db: arrayInputs({ posInputName: 'length' }) }]),
        ...[['object', {}, 'constructor'], ['object-proto', {}, '__proto__'], ['object-array-name', {}, 'map'], ['array', [], 'map'], ['array-string-name', [], 'trim'],
            ['string', '"s"', 'trim'], ['string-array-name', '"s"', 'map'], ['number', '3', 'toFixed'], ['number-string-name', '3', 'trim'], ['boolean', 'true', 'valueOf']]
            .map(([id, prompt, posNodeID]) => [`comfy-node-inherited-${id}`, inlay(), [], { db: comfy({ ...workflow(prompt).comfyConfig, posNodeID }) }]),
        ['comfy-new-input-then-same-node', inlay(), generated, { db: comfy({ posInputName: 'extra', negNodeID: '6' }) }],
        ['comfy-proto-input', inlay(), generated, { db: comfy({ posInputName: '__proto__' }) }],
        ['comfy-submit-http-error', inlay(), [json({ error: { type: 'prompt_outputs_failed_validation', message: 'Prompt outputs failed validation' }, node_errors: {} }, 400)]],
        ['comfy-submit-not-json', inlay(), [text('Internal Server Error', 500)], { engine: 'Error: "' }],
        ['comfy-submit-transport-error', inlay(), [fetchFailed]],
        ['comfy-submit-null', inlay(), [json(null)]],
        ['comfy-submit-without-id', inlay(), [json({ number: 1 }), finished(undefined, 'undefined'), view]],
        ['comfy-submit-numeric-id', inlay(), [json({ prompt_id: 42 }), finished(undefined, '42'), view]],
        ['comfy-prompt-id-to-string-throws', inlay(), [json({ prompt_id: { toString: 1 } })]],
        ['comfy-history-transport-error', inlay(), [submitted, pluginFailed('http://127.0.0.1:8188/history')]],
        ['comfy-history-not-json', inlay(), [submitted, text('busy')], { engine: '' }],
        ['comfy-history-null', inlay(), [submitted, json(null)]],
        ['comfy-history-without-outputs', inlay(), [submitted, json({ [promptId]: { status: {} } })]],
        ['comfy-history-without-images', inlay(), [submitted, finished({ 9: {} })]],
        ['comfy-history-first-image-of-later-output', inlay(), [submitted, finished({ 8: { images: [] }, 9: { images: [{ ...imageInfo, filename: 'b.png' }] }, 10: { text: ['x'] } }), view]],
        ['comfy-history-null-output', inlay(), [submitted, finished({ 9: null })]],
        ['comfy-history-null-output-after-image', inlay(), [submitted, finished({ 9: { images: [imageInfo] }, 10: null })]],
        ['comfy-view-params-encoded', inlay(), [submitted, finished({ 9: { images: [{ filename: 'risu image+1&x=ü.png', subfolder: 'a b/c', type: 'temp' }] } }), view]],
        ['comfy-view-params-missing', inlay(), [submitted, finished({ 9: { images: [{ filename: 'a.png' }] } }), view]],
        ['comfy-view-http-error', inlay(), [submitted, finished(), bytes('Tm90IEZvdW5k', 404)]],
        ['comfy-view-transport-error', emotion(), [submitted, finished(), pluginFailed('http://127.0.0.1:8188/view?filename=risu_00001_.png&subfolder=&type=output')]],
        ['comfy-plain-fetch', inlay(), generated, { db: { usePlainFetch: true } }],
        ['comfy-prompt-special', inlay('a "q" $& \\ 한글', 'n \ud800'), generated],
        // URL forms `new URL` accepts and serializes, and ones it refuses.
        ['comfy-url-ipv6', inlay(), generated, { db: { comfyUiUrl: 'http://[::1]:8188' } }],
        ['comfy-url-api-dot-segments', inlay(), generated, { db: { comfyUiUrl: 'http://127.0.0.1:8188/a/../api' } }],
        ['comfy-url-numeric-host', inlay(), generated, { db: { comfyUiUrl: 'http://0x7f.1:8188' } }],
        ['comfy-url-missing-slashes', inlay(), generated, { db: { comfyUiUrl: 'http:127.0.0.1:8188' } }],
        ['comfy-url-empty-user-info', inlay(), generated, { db: { comfyUiUrl: 'http://:@127.0.0.1:8188' } }],
        ['comfy-url-punycode-invalid', inlay(), [], { db: { comfyUiUrl: 'http://xn--a.example.test:8188' }, engine: '' }],
        ['comfy-url-host-space', inlay(), [], { db: { comfyUiUrl: 'http://comfy example.test:8188' }, engine: '' }],
        ['comfy-url-refused-scheme', inlay(), [], { db: { comfyUiUrl: 'foo://comfy.example.test/api' }, engine: 'Error: "' }],
        ['comfy-url-data-relative', inlay(), [], { db: { comfyUiUrl: 'data:application/json,{}' }, engine: '' }],
        // The plugin reads a `data:` URL itself, and the fragment holds the path `createUrl` appends, so every request
        // reads the same JSON; the query of `/view` becomes part of the body.
        ['comfy-url-data-api', inlay(), [text(dataComfy), text(dataComfy), text(`${dataComfy}?filename=a.png&subfolder=&type=output`)], {
            db: { comfyUiUrl: `data:application/json,${dataComfy}#/api` },
        }],
    ])
}

function writeComfyui() {
    const seeds = {
        3: { inputs: { seed: 1, noise_seed: 2, text: '{{risu_prompt}}' } },
        10: { inputs: { seed: 3.5, steps: 4 } },
        11: { inputs: { seed: '5', text: '{{risu_neg}}' } },
    }
    const patterns = { 6: { inputs: { text: '<{{risu_prompt}}|{{risu_prompt}}>', other: '{{risu_neg}}{{risu_neg}}{{risu_prompt' } } }
    writeSet('comfyui', { sdProvider: 'comfyui', comfyUiUrl: 'http://127.0.0.1:8188', ...comfy({}) }, [
        ['comfyui-inlay', inlay(), generated, { random: [0.123456789] }],
        ['comfyui-emotion', emotion(), generated, { random: [0.5] }],
        ['comfyui-emotion-returns-mode', emotion('p', 'n', 'kept-value'), generated, { random: [0] }],
        ['comfyui-seeds', inlay(), generated, { db: workflow(seeds), random: [0.1, 0.9999999999] }],
        ['comfyui-replacement-patterns', inlay('cat $& $$ $` $\' $1 $<n> dog', 'neg $&'), generated, { db: workflow(patterns) }],
        ['comfyui-prompt-holds-neg-marker', inlay('a {{risu_neg}} b', 'NEG'), generated, { db: workflow(patterns) }],
        ['comfyui-array-inputs', inlay(), generated, { db: workflow({ 3: { inputs: ['{{risu_prompt}}', 5, { x: '{{risu_neg}}' }, null] } }) }],
        ['comfyui-string-inputs', inlay(), [], { db: workflow({ 3: { inputs: 'abc' } }) }],
        ['comfyui-empty-string-inputs', inlay(), generated, { db: workflow({ 3: { inputs: '' }, 4: { inputs: 5 }, 5: { inputs: true } }) }],
        ['comfyui-null-node', inlay(), [], { db: workflow({ 3: { inputs: {} }, 4: null }) }],
        ['comfyui-node-without-inputs', inlay(), [], { db: workflow({ 3: { class_type: 'x' } }) }],
        ['comfyui-text-node', inlay(), [], { db: workflow({ 3: 'abc' }) }],
        ['comfyui-workflow-array', inlay(), generated, { db: workflow([{ inputs: { text: '{{risu_prompt}}', seed: 1 } }]), random: [0.75] }],
        ['comfyui-workflow-null', inlay(), [], { db: workflow('null') }],
        ['comfyui-workflow-number', inlay(), generated, { db: workflow('5') }],
        ['comfyui-workflow-string', inlay(), [], { db: workflow('"ab"') }],
        ['comfyui-workflow-empty-string', inlay(), generated, { db: workflow('""') }],
        ['comfyui-duplicate-keys', inlay(), generated, { db: workflow('{"3":{"inputs":{"seed":1,"text":"{{risu_prompt}}","seed":2}},"2":{"inputs":{}}}'), random: [0.5] }],
        ['comfyui-workflow-not-json', inlay(), [], { db: workflow('{"3":'), engine: '' }],
        ['comfyui-legacy-fields-ignored', inlay(), generated, { db: comfy({ posNodeID: '99', posInputName: '__proto__' }), random: [0.3] }],
        ['comfyui-polls-then-finishes', inlay(), [submitted, slow(pending, 400), pending, finished(), view], { random: [0.2] }],
        ['comfyui-timeout', emotion(), [submitted, pending, pending], { db: comfy({ timeout: 1 }), random: [0.2] }],
        ['comfyui-lone-surrogate-prompt', inlay('a \ud800 b', '\udc00'), generated, { random: [0.4] }],
        ['comfyui-url-ipv6', inlay(), generated, { db: { comfyUiUrl: 'http://[::1]:8188' }, random: [0.5] }],
    ])
}

function writeWavespeed() {
    const config = { key: 'synthetic-wavespeed-key', model: 'wavespeed-ai/flux-dev', loras: [], reference_mode: '', reference_image: '', reference_base64image: '' }
    const wave = (fields) => ({ wavespeedImage: { ...config, ...fields } })
    const taskId = 'synthetic-task-0001'
    const accepted = json({ code: 200, message: 'success', data: { id: taskId, status: 'created' } })
    const task = (status, outputs = []) => json({ code: 200, message: 'success', data: { id: taskId, status, outputs } })
    const resultUrl = 'https://cdn.wavespeed.example.test/outputs/synthetic-task-0001.png'
    const completed = task('completed', [resultUrl])
    const image = bytes(pixel, 200, { 'content-type': 'image/png' })
    const done = [accepted, completed, image]
    const character = { character: { image: 'synthetic/character.png' } }
    writeSet('wavespeed', { sdProvider: 'wavespeed', ...wave({}) }, [
        ['wavespeed-inlay', inlay(), done],
        ['wavespeed-emotion', emotion(), done],
        ['wavespeed-emotion-returns-mode', emotion('p', 'n', 'kept-value'), done],
        ['wavespeed-polls-while-processing', inlay(), [accepted, task('created'), slow(task('processing'), 1000), completed, image]],
        ['wavespeed-key-empty', inlay(), [], { db: wave({ key: '' }) }],
        ['wavespeed-key-number', inlay(), done, { db: wave({ key: 12345 }) }],
        ['wavespeed-reference-image', inlay(), done, { db: wave({ reference_mode: 'image', reference_base64image: 'QUJD' }) }],
        ['wavespeed-reference-image-empty', inlay(), done, { db: wave({ reference_mode: 'image' }) }],
        ['wavespeed-reference-character', inlay(), done, { db: wave({ reference_mode: 'character' }), ...character, asset: { base64: 'iVBORw0KGgo=' } }],
        ['wavespeed-reference-character-missing', inlay(), done, { db: wave({ reference_mode: 'character' }), ...character, asset: { missing: true } }],
        ['wavespeed-reference-character-empty', emotion(), done, { db: wave({ reference_mode: 'character' }), ...character, asset: { base64: '' } }],
        ['wavespeed-reference-character-throws', inlay(), [], { db: wave({ reference_mode: 'character' }), ...character, asset: { throws: 'synthetic read failure' } }],
        ['wavespeed-reference-character-undefined', inlay(), [], { db: wave({ reference_mode: 'character' }), character: {} }],
        ['wavespeed-loras', inlay(), done, {
            db: wave({ loras: [{ path: 'a.safetensors', scale: 0.7 }, { path: '  ', scale: 1 }, { path: 'b', scale: '2' }, null, { path: '' }, 'x', { path: ' c ' }] }),
        }],
        ['wavespeed-loras-not-array', inlay(), done, { db: wave({ loras: { path: 'a' } }) }],
        ['wavespeed-lora-path-number', inlay(), [], { db: wave({ loras: [{ path: 5 }] }), engine: '' }],
        ['wavespeed-model-encoding', inlay(), done, { db: wave({ model: 'vendor/some model?x=1' }) }],
        ['wavespeed-plain-fetch', inlay(), done, { db: { usePlainFetch: true } }],
        ['wavespeed-submit-http-error', inlay(), [json({ code: 400, message: 'invalid model' }, 400)]],
        ['wavespeed-submit-not-json', inlay(), [text('Bad Gateway', 502)], { engine: 'Submit task failed 400: ' }],
        ['wavespeed-submit-transport-error', inlay(), [fetchFailed]],
        ['wavespeed-submit-without-id', inlay(), [json({ code: 200, data: null })]],
        ['wavespeed-submit-id-encoding', inlay(), [json({ data: { id: 'a b/ü' } }), completed, image]],
        ['wavespeed-poll-failed', inlay(), [accepted, task('failed')]],
        ['wavespeed-poll-http-error', emotion(), [accepted, json({ code: 404, message: 'not found' }, 404)]],
        ['wavespeed-poll-transport-error', inlay(), [accepted, fetchFailed]],
        ['wavespeed-poll-without-data', inlay(), [accepted, json({ code: 200 })]],
        ['wavespeed-poll-timeout', inlay(), [accepted, slow(task('processing'), 600000)]],
        ['wavespeed-poll-at-the-limit', inlay(), [accepted, slow(task('processing'), 597000), completed, image]],
        ['wavespeed-completed-without-outputs', inlay(), [accepted, task('completed')]],
        ['wavespeed-result-url-array', inlay(), [accepted, task('completed', [[resultUrl]]), image]],
        ['wavespeed-result-url-invalid', inlay(), [accepted, task('completed', ['not a url'])], { engine: '"' }],
        ['wavespeed-result-url-to-string-key', inlay(), [accepted, task('completed', [{ toString: 'x' }])], { engine: '"' }],
        ['wavespeed-result-content-type-missing', inlay(), [accepted, completed, bytes(pixel)]],
        ['wavespeed-result-content-type-parameters', emotion(), [accepted, completed, bytes(pixel, 200, { 'content-type': 'image/webp; charset=utf-8' })]],
        ['wavespeed-result-http-error', inlay(), [accepted, completed, bytes('YWJj', 404)]],
        ['wavespeed-result-http-error-empty', inlay(), [accepted, completed, bytes('', 500)]],
        ['wavespeed-result-transport-error', inlay(), [accepted, completed, fetchFailed]],
        ['wavespeed-model-dot-segments', inlay(), done, { db: wave({ key: 'k', model: 'a/../b', reference_mode: 'character' }), ...character, asset: { base64: 'iVBORw0KGgo=' } }],
    ])
}

function writeKei() {
    const image = json({ success: true, data: 'data:image/png;base64,iVBORw0KGgo=' })
    const fallback = JSON.stringify({ token: 'synthetic-fallback-token', id: 'synthetic-fallback-user' })
    writeSet('kei', { sdProvider: 'kei', keiServerURL: '', account: { token: 'synthetic-account-token', id: 'synthetic-user' } }, [
        ['kei-inlay', inlay(), [image]],
        ['kei-emotion', emotion(), [image]],
        ['kei-emotion-returns-mode', emotion('p', 'n', 'kept-value'), [image]],
        ['kei-server-url', inlay(), [image], { db: { keiServerURL: 'https://kei.example.test/api' } }],
        ['kei-nightly-hub', inlay(), [image], { hub: 'nightly' }],
        ['kei-fallback-token', inlay(), [image], { unset: ['account'], fallbackToken: fallback }],
        ['kei-fallback-absent', inlay(), [image], { unset: ['account'] }],
        ['kei-fallback-not-json', inlay(), [], { unset: ['account'], fallbackToken: 'not json', engine: '' }],
        ['kei-account-without-token', emotion(), [image], { db: { account: { id: 'x' } }, fallbackToken: fallback }],
        ['kei-account-null', inlay(), [image], { db: { account: null }, fallbackToken: fallback }],
        ['kei-fallback-without-token', inlay(), [image], { unset: ['account'], fallbackToken: '{"id":"y"}' }],
        ['kei-fallback-null', inlay(), [image], { unset: ['account'], fallbackToken: 'null' }],
        ['kei-fallback-null-over-account', inlay(), [image], { db: { account: { id: 'x' } }, fallbackToken: 'null' }],
        ['kei-fallback-zero', inlay(), [image], { unset: ['account'], fallbackToken: '0' }],
        ['kei-fallback-over-an-empty-account', inlay(), [image], { db: { account: '' }, fallbackToken: fallback }],
        ['kei-stored-token-kept', inlay(), [image], { fallbackToken: fallback }],
        ['kei-token-number', inlay(), [image], { db: { account: { token: 42 } } }],
        ['kei-token-above-latin1', inlay(), [], { db: { account: { token: '키' } }, engine: '' }],
        ['kei-plain-fetch', inlay(), [image], { db: { usePlainFetch: true } }],
        ['kei-error-message', inlay(), [json({ success: false, message: 'quota exceeded' }, 429)]],
        ['kei-error-message-bytes', emotion(), [json({ success: false, message: [104, 105] }, 400)]],
        ['kei-success-false-without-message', inlay(), [json({ success: false })]],
        ['kei-not-ok-text', inlay(), [text('Service Unavailable', 503)], { engine: '' }],
        ['kei-transport-error', inlay(), [fetchFailed]],
        ['kei-ok-null', inlay(), [json(null)]],
        ['kei-error-null', inlay(), [json(null, 500)]],
        ['kei-inlay-data-false', inlay(), [json({ success: true, data: false })]],
    ])
}

writeComfy()
writeComfyui()
writeWavespeed()
writeKei()
