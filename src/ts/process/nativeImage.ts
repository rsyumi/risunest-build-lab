import { invoke } from '@tauri-apps/api/core'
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
    db: Database, prompt: string, currentChar: character, negative: string, returnSdData: string,
    orientation: ImageOrientation | undefined, fallbackToken: string | null,
): Promise<string | false | undefined> {
    let response: ServiceResponse<Generated>
    try {
        const request = {
            settings: JSON.stringify(Object.fromEntries(databaseKeys.map(key => [key, db[key]]))),
            prompt: wire(prompt), negative: wire(negative), returnSdData: wire(returnSdData), orientation,
            characterImage: currentChar.image == null ? null : wire(currentChar.image),
            hubUrl: wire(hubURL), fallbackToken: fallbackToken === null ? null : wire(fallbackToken),
        }
        response = await invoke<ServiceResponse<Generated>>('native_image_start', { request })
    } catch {
        // Commands report in-flight failures in band. Only an unstarted call can reject here.
        return undefined
    }
    if ('declined' in response) return undefined
    while ('need' in response) {
        const { session, need } = response
        try {
            response = await resumeWithAnswer<Generated>(commands, session, need)
        } catch {
            void invoke('native_image_cancel', { session }).catch(() => {})
            return failed()
        }
    }
    if (!('done' in response)) return failed()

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
