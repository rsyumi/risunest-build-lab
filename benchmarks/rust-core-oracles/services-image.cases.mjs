// Writes the case files the image generation oracle (services-image.oracle.test.ts) reads: `generateAIImage` for the
// providers webui, dalle, stability, fal, Imagen and openai-compat, plus the provider selection, under
// tests/fixtures/rust-core/services/image. The cases are deterministic and use synthetic values only.
//
// A case assigns `db` over `baseDb`, deletes the keys listed in `unset`, and calls `generateAIImage` once with `call`.
// `replies` answers its requests in order, whichever transport sends one; a request the platform refuses throws
// instead and takes no reply. A reply is JSON (`json`), text (`text`), bytes (`base64`) or a thrown `TypeError`
// (`throws`). `engine` names the part of the alert or the rejection that the TypeScript code writes; what follows it is
// text of the JavaScript engine (a `SyntaxError` or `TypeError` message), which the Rust replay compares by error name
// only. `engine: ''` marks a message that is engine text as a whole.
//
// `now` is what `Date.now()` returns. `boundaryTape` stands for the randomness the WebView draws for a multipart
// boundary: sixteen values, each picking one character of `----WebKitFormBoundary` and its sixteen-character suffix.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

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

writeWebui()
writeDalle()
writeStability()
writeFal()
writeImagen()
writeOpenaiCompat()
writeSelection()
