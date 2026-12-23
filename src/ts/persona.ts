import { invoke } from '@tauri-apps/api/core'
import { withLibraryFileSelection } from './storage/libraryFileOperation'
import { isTauri, isTauriMobile } from './platform'
import { MAX_NATIVE_MEDIA_TRANSFER_BYTES, consumeBoundedNativeMediaOutput, invokeWithBoundedNativeMediaInput } from './storage/nativeMediaIpc'
import { getImageType } from './media/imageType'
import { MAX_NATIVE_REQUEST_BYTES } from './storage/nativePersistenceValue'
import { imageAliases } from './media/imageFormats'
import { saveImage, flushEffectivePersonaEdits, deriveEffectivePersonaMirrors } from "./storage/database.svelte"
import { fileAccept, selectFileByDom, selectSingleFile, sleep } from "./util"
import { alertError, alertNormal, alertWait, alertClear } from "./alert"
import { AppendableBuffer, downloadFile, readImage } from "./globalApi.svelte"
import { language } from "src/lang"
import { reencodeImage } from "./process/files/inlays"
import { PngChunk } from "./pngChunk"
import { v4 } from "uuid"
import { DBState } from "./stores.svelte"

export async function selectUserImg() {
    const persona = DBState.db.personas[DBState.db.selectedPersona]
    if (!persona) return
    const selected = await selectSingleFile(imageAliases, { image: true })
    if (!selected) {
        return
    }
    const img = selected.data
    const imgp = await saveImage(img)
    const target = DBState.db.personas.find((entry) =>
        persona.id ? entry.id === persona.id : entry === persona,
    )
    if (!target) return
    target.icon = imgp
    if (target === DBState.db.personas[DBState.db.selectedPersona]) {
        DBState.db.userIcon = imgp
        saveUserPersona()
    }
}

export function saveUserPersona() {
    flushEffectivePersonaEdits(DBState.db)
}

export function changeUserPersona(id: number, save: 'save' | 'noSave' = 'save') {
    if (save === 'save') {
        saveUserPersona()
    }
    if (!DBState.db.personas[id]) throw new Error('Persona was not found')
    DBState.db.selectedPersona = id
    deriveEffectivePersonaMirrors(DBState.db)
}

interface PersonaCard {
    name: string
    personaPrompt: string
    note?: string
}

async function nativePersonaPng(data: Uint8Array, card: PersonaCard | null, defaultIcon = false) {
    const prefix = card ? new TextEncoder().encode(JSON.stringify(card)) : undefined
    if (prefix && prefix.length > MAX_NATIVE_REQUEST_BYTES) {
        throw new RangeError('Persona exceeds the maximum transfer size')
    }
    const response = await invokeWithBoundedNativeMediaInput(invoke, {
        data, prefix, owned: true,
        directCommand: 'native_media_persona_png',
        streamedFinishCommand: 'native_media_persona_png_finish',
        args: { cardBytes: prefix?.length ?? null, defaultIcon },
    })
    const output = await consumeBoundedNativeMediaOutput(invoke, response, value => {
        if (value !== null) throw new TypeError('Invalid native persona response')
    }, undefined, card ? MAX_NATIVE_MEDIA_TRANSFER_BYTES : MAX_NATIVE_REQUEST_BYTES)
    if (card && getImageType(output.data) !== 'PNG') throw new TypeError('Invalid native persona PNG')
    return output.data
}

async function readNativePersona(image: Uint8Array): Promise<PersonaCard | null> {
    const bytes = await nativePersonaPng(image, null)
    const entry = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(bytes)) as PersonaCard | null
    if (entry !== null && (typeof entry?.name !== 'string' || typeof entry.personaPrompt !== 'string'
        || (entry.note !== undefined && typeof entry.note !== 'string'))) {
        throw new TypeError('Invalid native persona data')
    }
    return entry
}

function defaultPersonaIcon() {
    const canvas = document.createElement('canvas')
    canvas.width = 256
    canvas.height = 256
    const ctx = canvas.getContext('2d')
    ctx.fillStyle = 'rgb(100, 116, 139)'
    ctx.fillRect(0, 0, 256, 256)
    return new Uint8Array(Buffer.from(canvas.toDataURL('image/png').split(',')[1], 'base64'))
}

export async function exportUserPersona() {
    const { username: name, personaPrompt, userNote: note, userIcon } = DBState.db
    if (!name || !personaPrompt) {
        alertError("username or persona prompt is empty")
        return
    }
    try {
        const card = { name, personaPrompt, note }
        const icon = userIcon ? await readImage(userIcon) : null
        if (userIcon && !icon?.byteLength) throw new Error('Persona image is unavailable')
        alertWait('Loading... (Writing Exif)')
        await sleep(10)

        const img = isTauri
            ? await nativePersonaPng(icon ? await reencodeImage(icon) : new Uint8Array(), card, !userIcon)
            : await PngChunk.write(await reencodeImage(icon ?? defaultPersonaIcon()), {
                persona: Buffer.from(JSON.stringify(card)).toString('base64')
            }) as Uint8Array

        alertWait('Loading... (Writing)')
        await sleep(10)
        const saved = await downloadFile(`${name.replace(/[<>:"/\\|?*\.\,]/g, "")}_export.png`, img)
        if (saved) alertNormal(language.successExport)
        else alertClear()
    } catch (error) {
        alertError(error)
    }
}

async function readWebPersona(image: Uint8Array): Promise<PersonaCard | null> {
    for await (const chunk of PngChunk.readGenerator(image)) {
        if (chunk && !(chunk instanceof AppendableBuffer) && chunk.key === 'persona') {
            return chunk.value ? JSON.parse(Buffer.from(chunk.value, 'base64').toString('utf-8')) : null
        }
    }
    return null
}

async function selectNativePersonaFile() {
    const checkSize = (bytes: number) => {
        if (bytes > MAX_NATIVE_MEDIA_TRANSFER_BYTES) {
            throw new RangeError('Native media input exceeds the maximum transfer size')
        }
    }
    return withLibraryFileSelection(async () => {
        if (isTauriMobile) {
            const { withNativeSelectedPath } = await import('./storage/nativeFileSelection')
            return withNativeSelectedPath({ accept: fileAccept(['png']) }, async (file, read) => {
                checkSize(file.bytes)
                return { data: await read() }
            })
        }
        const [file] = await selectFileByDom(['png'])
        if (!file) return null
        checkSize(file.size)
        return { data: new Uint8Array(await file.arrayBuffer()) }
    })
}

export async function importUserPersona() {
    try {
        const file = isTauri ? await selectNativePersonaFile() : await selectSingleFile(['png'])
        if (!file) return
        const data = isTauri
            ? await readNativePersona(file.data)
            : await readWebPersona(file.data)
        if (!data?.name || !data.personaPrompt) {
            alertError(language.errors.noData)
            return
        }
        const icon = await saveImage(isTauri ? file.data : await reencodeImage(file.data))
        DBState.db.personas.push({
            name: data.name,
            icon,
            personaPrompt: data.personaPrompt,
            note: data.note,
            id: v4()
        })
        alertNormal(language.successImport)
    } catch (error) {
        alertError(error)
    }
}
