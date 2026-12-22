import { Channel, invoke } from '@tauri-apps/api/core'
import { alertError } from '../alert'
import { hubURL } from '../characterCards'
import { read, resumeWithAnswer, wire, type ServiceResponse, type WireText } from '../nativeServices'
import { isTauri } from '../platform'
import type { character, Database } from '../storage/database.svelte'
import { getNativeOllamaGeneration } from '../storage/deviceSettings'
import { CharEmotion } from '../stores.svelte'
import type { ImageOrientation } from './stableDiff'

// Checked against the image machine's DATABASE_KEYS in the command tests.
const databaseKeys = [
    'sdProvider', 'usePlainFetch', 'webUiUrl', 'sdSteps', 'sdCFG', 'sdConfig', 'openAIKey', 'dallEQuality', 'stabilityModel',
    'stabilityKey', 'stabllityStyle', 'falModel', 'falToken', 'falLora', 'falLoraScale', 'ImagenModel', 'ImagenImageSize',
    'ImagenAspectRatio', 'ImagenPersonGeneration', 'google', 'openaiCompatImage',
    'NAIImgUrl', 'NAIApiKey', 'NAIImgModel', 'NAII2I', 'NAIImgConfig',
    'comfyUiUrl', 'comfyConfig', 'wavespeedImage', 'keiServerURL', 'account',
] as const

interface Generated {
    outcome: { returned: false | WireText } | { threw: WireText }
    alerts: ({ message: WireText } | { error: WireText })[]
    emotion: { image: WireText, time: number } | null
}

const commands = { resume: 'native_image_resume', resumeRaw: 'native_image_resume_raw' }

export function nativeImageRoute(): boolean {
    return isTauri && getNativeOllamaGeneration()
}

function imageSettings(db: Database) {
    return JSON.stringify(Object.fromEntries(databaseKeys.map(key => [key, db[key]])))
}

/** An edit to a provider endpoint can still be waiting for its persistent write. */
export function captureNativeImageSettings(db: Database) {
    const snapshot = imageSettings(db)
    return (current: Database) => imageSettings(current) === snapshot
}

function thrown(text: string): Error | string {
    const match = /^([A-Za-z]*Error)(?:: ([\s\S]*))?$/.exec(text)
    if (!match) return text
    const [, name, message = ''] = match
    const Constructor = [Error, TypeError, RangeError, SyntaxError, ReferenceError, EvalError, URIError].find(type => type.name === name)
    if (Constructor) return new Constructor(message)
    const error = new Error(message)
    error.name = name
    return error
}

function failed(): false {
    alertError('Image generation failed')
    return false
}

/** Undefined lets the caller generate in TypeScript only before any provider request. */
export async function nativeGenerateImage(
    db: Database, prompt: string, currentChar: Pick<character, 'chaId' | 'image'>, negative: string, returnSdData: string,
    orientation: ImageOrientation | undefined, fallbackToken: string | null, signal?: AbortSignal,
    ownsReply?: () => Promise<boolean>,
): Promise<string | false | undefined> {
    signal?.throwIfAborted()
    let active: number | undefined
    let cancelled = false
    let cancelRequested = false
    const cancel = () => {
        cancelRequested = true
        if (active === undefined || cancelled) return
        cancelled = true
        void invoke('native_image_cancel', { session: active }).catch(() => {})
    }
    const started = (id: number) => {
        active = id
        if (cancelRequested || signal?.aborted) cancel()
    }
    signal?.addEventListener('abort', cancel, { once: true })
    let response: ServiceResponse<Generated>
    try {
        try {
            const request = {
                settings: imageSettings(db),
                prompt: wire(prompt), negative: wire(negative), returnSdData: wire(returnSdData), orientation,
                characterImage: currentChar.image == null ? null : wire(currentChar.image),
                hubUrl: wire(hubURL), fallbackToken: fallbackToken === null ? null : wire(fallbackToken),
            }
            response = await invoke<ServiceResponse<Generated>>('native_image_start', { request, onStarted: new Channel<number>(started) })
        } catch {
            signal?.throwIfAborted()
            // Inlays and one-shot views can lose both the session ID and the reply after native dispatch.
            if (active === undefined && !ownsReply && (!signal || returnSdData !== 'inlay')) return undefined
            cancel()
            if (ownsReply && !await ownsReply()) return false
            return failed()
        }
        while ('need' in response) {
            const { session, need } = response
            started(session)
            signal?.throwIfAborted()
            try {
                if (ownsReply && !await ownsReply()) {
                    cancel()
                    return false
                }
                response = await resumeWithAnswer<Generated>(commands, session, need, signal)
            } catch {
                cancel()
                signal?.throwIfAborted()
                if (ownsReply && !await ownsReply()) return false
                return failed()
            }
        }
        signal?.throwIfAborted()
        if (ownsReply && !await ownsReply()) return false
        if ('declined' in response) return ownsReply ? failed() : undefined
        if (!('done' in response)) return failed()
    } finally {
        signal?.removeEventListener('abort', cancel)
    }

    const { alerts, emotion, outcome } = response.done
    for (const alert of alerts) {
        alertError('message' in alert ? read(alert.message) : thrown(read(alert.error)))
    }
    if (emotion) {
        const image = read(emotion.image)
        CharEmotion.update(entries => {
            entries[currentChar.chaId] = [[image, image, emotion.time]]
            return entries
        })
    }
    if ('threw' in outcome) throw thrown(read(outcome.threw))
    return outcome.returned === false ? false : read(outcome.returned)
}
