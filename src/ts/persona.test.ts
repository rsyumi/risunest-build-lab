import { language } from 'src/lang'
import { alertWait, alertClear, alertNormal, alertError } from './alert'
import { readImage, downloadFile } from './globalApi.svelte'
import { PngChunk } from './pngChunk'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { deriveEffectivePersonaMirrors } from './storage/effectiveIdentityState'
import { DBState } from './stores.svelte'
import { NATIVE_BINARY_PART_BYTES } from './storage/nativeAssetByteTransport'
import { MAX_NATIVE_MEDIA_TRANSFER_BYTES } from './storage/nativeMediaIpc'
import { withNativeSelectedPath } from './storage/nativeFileSelection'
import { selectFileByDom, selectSingleFile } from './util'
import { saveImage } from './storage/database.svelte'
import { changeUserPersona, selectUserImg, exportUserPersona, importUserPersona } from './persona'

vi.mock('./stores.svelte', () => ({ DBState: { db: {} } }))
vi.mock('./storage/nativeFileSelection', () => ({ withNativeSelectedPath: vi.fn() }))
vi.mock('./util', () => ({ fileAccept: () => '.png', selectFileByDom: vi.fn(), selectSingleFile: vi.fn(), sleep: vi.fn() }))
vi.mock('./storage/database.svelte', async () => {
    const identity = await import('./storage/effectiveIdentityState')
    return { saveImage: vi.fn(), flushEffectivePersonaEdits: identity.flushEffectivePersonaEdits, deriveEffectivePersonaMirrors: identity.deriveEffectivePersonaMirrors }
})
const boundary = vi.hoisted(() => ({ native: true, mobile: false, invoke: vi.fn() }))
vi.mock('./platform', async () => (await import('./platform.testSupport')).platformModule(() => ({
    runtime: boundary.native ? 'tauri' : 'web', os: boundary.mobile ? 'android' : 'windows'
})))
vi.mock('@tauri-apps/api/core', () => ({ invoke: boundary.invoke }))
vi.mock('./alert', () => ({ alertWait: vi.fn(), alertClear: vi.fn(), alertNormal: vi.fn(), alertError: vi.fn() }))
vi.mock('./globalApi.svelte', async () => ({
    ...await import('./appendableBuffer'), readImage: vi.fn(), downloadFile: vi.fn()
}))
vi.mock('./storage/platformBlobStore', () => ({}))
vi.mock('./storage/persistentDataRuntime.svelte', () => ({}))
vi.mock('./plugins/plugins.svelte', () => ({}))
vi.mock('./plugins/apiV3/v3.svelte', () => ({}))

beforeEach(() => {
    vi.clearAllMocks()
    boundary.invoke.mockReset()
    boundary.native = true
    boundary.mobile = false
    vi.mocked(downloadFile).mockResolvedValue(true)
    vi.mocked(saveImage).mockResolvedValue('assets/new-icon.png')
    vi.mocked(selectSingleFile).mockResolvedValue({ name: 'synthetic.png', data: new Uint8Array([1]) })
    DBState.db = {
        personas: [
            { id: 'persona-a', name: 'A', icon: 'a.png', personaPrompt: 'A prompt', note: '' },
            { id: 'persona-b', name: 'B', icon: 'b.png', personaPrompt: 'B prompt', note: '' },
        ], selectedPersona: 0, username: 'A', userIcon: 'a.png', personaPrompt: 'A prompt', userNote: '',
        characters: [{ chatPage: 0, chats: [{ bindedPersona: 'persona-a' }] }],
    } as any
    deriveEffectivePersonaMirrors(DBState.db)
})

describe('persona image edits', () => {
    it('keeps the persona ID used by existing chat bindings', async () => {
        await selectUserImg()
        expect(DBState.db.personas[0].id).toBe('persona-a')
        expect(DBState.db.personas[0].icon).toBe('assets/new-icon.png')
        expect(DBState.db.userIcon).toBe('assets/new-icon.png')
        expect(DBState.db.characters[0].chats[0].bindedPersona).toBe(DBState.db.personas[0].id)
    })

    it('applies a delayed image to its original persona without changing the newly selected one', async () => {
        let resolve!: (value: string) => void
        vi.mocked(saveImage).mockImplementationOnce(() => new Promise(done => { resolve = done }))
        const editing = selectUserImg()
        await vi.waitFor(() => expect(resolve).toBeDefined())
        changeUserPersona(1)
        resolve('assets/new-icon.png')
        await editing
        expect(DBState.db.personas[0].icon).toBe('assets/new-icon.png')
        expect(DBState.db.personas[1].icon).toBe('b.png')
        expect(DBState.db.userIcon).toBe('b.png')
        expect(DBState.db.personas.map(persona => persona.id)).toEqual(['persona-a', 'persona-b'])
    })
})

describe('persona PNG', () => {
    const icon = Uint8Array.from(Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=', 'base64'))
    const card = { name: 'A:/별', personaPrompt: 'Hello 🌟', note: '메모' }

    it('exports the original selection to the legacy PNG format during a persona switch', async () => {
        Object.assign(DBState.db, { username: card.name, personaPrompt: card.personaPrompt, userNote: card.note })
        vi.mocked(readImage).mockResolvedValueOnce(icon)
        boundary.invoke.mockImplementationOnce(async (_, { data, cardBytes }) => {
            const png = await PngChunk.write(Uint8Array.from(data.slice(cardBytes)), {
                persona: Buffer.from(data.slice(0, cardBytes)).toString('base64')
            }) as Buffer
            return { data: Array.from(png), metadata: null, outputSize: png.length }
        })
        const writing = exportUserPersona()
        changeUserPersona(1, 'noSave')
        await writing
        const expected = await PngChunk.write(icon, { persona: Buffer.from(JSON.stringify(card)).toString('base64') })
        expect(readImage).toHaveBeenCalledWith('a.png')
        expect(downloadFile).toHaveBeenCalledWith('A별_export.png', Uint8Array.from(expected as Buffer))
        expect(alertNormal).toHaveBeenCalledWith(language.successExport)

        boundary.native = false
        vi.mocked(selectSingleFile).mockResolvedValueOnce({ name: 'persona.png', data: expected as Buffer })
        await importUserPersona()
        expect(DBState.db.personas[2]).toMatchObject(card)
    })

    it('streams a long persona before the icon using a single upload', async () => {
        const prompt = '텍스트'.repeat(32 * 1024)
        DBState.db.personaPrompt = prompt
        const json = Buffer.from(JSON.stringify({ name: 'A', personaPrompt: prompt, note: '' }))
        const parts: Uint8Array[] = []
        vi.mocked(readImage).mockResolvedValueOnce(icon)
        boundary.invoke.mockImplementation(async (command, args) => {
            if (command === 'native_asset_bytes_probe') return true
            if (command === 'native_media_inlay_input_open') return { capacity: NATIVE_BINARY_PART_BYTES }
            if (command === 'native_media_inlay_input_chunk_raw') {
                parts.push(args)
                return parts.reduce((count, part) => count + part.byteLength, 0)
            }
            if (command === 'native_media_persona_png_finish') {
                return { data: Array.from(icon), outputSize: icon.length, metadata: null }
            }
        })
        await exportUserPersona()
        expect(boundary.invoke).toHaveBeenCalledWith('native_media_inlay_input_open',
            expect.objectContaining({ totalBytes: json.length + icon.length }))
        expect(boundary.invoke).toHaveBeenCalledWith('native_media_persona_png_finish',
            expect.objectContaining({ cardBytes: json.length, defaultIcon: false }))
        expect(Buffer.concat(parts).equals(Buffer.concat([json, icon]))).toBe(true)
        expect(downloadFile).toHaveBeenCalledWith('A_export.png', icon)
    })

    it('requests a native default icon and closes progress when saving is cancelled', async () => {
        DBState.db.userIcon = ''
        const json = Buffer.from(JSON.stringify({ name: 'A', personaPrompt: 'A prompt', note: '' }))
        boundary.invoke.mockResolvedValueOnce({ data: Array.from(icon), outputSize: icon.length, metadata: null })
        vi.mocked(downloadFile).mockResolvedValueOnce(false)
        await exportUserPersona()
        expect(boundary.invoke).toHaveBeenCalledWith('native_media_persona_png', expect.objectContaining({
            defaultIcon: true, data: Array.from(json), cardBytes: json.length
        }))
        expect(alertClear).toHaveBeenCalled()
        expect(alertNormal).not.toHaveBeenCalled()
    })

    it.each([true, false])('rejects an unavailable configured icon before export (native %s)', async native => {
        boundary.native = native
        vi.mocked(readImage).mockResolvedValueOnce(null)
        await exportUserPersona()
        expect(alertError).toHaveBeenCalledWith(expect.any(Error))
        expect(alertWait).not.toHaveBeenCalled()
        expect(boundary.invoke).not.toHaveBeenCalled()
        expect(downloadFile).not.toHaveBeenCalled()
        expect(alertNormal).not.toHaveBeenCalled()
    })

    it.each([true, false])('rejects an oversized PNG before reading the selection (mobile %s)', async mobile => {
        boundary.mobile = mobile
        const bytes = MAX_NATIVE_MEDIA_TRANSFER_BYTES + 1
        const read = vi.fn(async () => { throw new Error('Oversized read') })
        if (mobile) {
            vi.mocked(withNativeSelectedPath).mockImplementationOnce(async (_, consume) => consume(
                { path: 'picked', name: 'persona.png', bytes, mimeType: 'image/png' }, read,
            ))
        } else {
            vi.mocked(selectFileByDom).mockResolvedValueOnce([{ size: bytes, arrayBuffer: read } as unknown as File])
        }
        await importUserPersona()
        expect(alertError).toHaveBeenCalledWith(expect.any(RangeError))
        expect(read).not.toHaveBeenCalled()
        expect(boundary.invoke).not.toHaveBeenCalled()
        expect(saveImage).not.toHaveBeenCalled()
        expect(DBState.db.personas).toHaveLength(2)
    })

    it('stores the original PNG and a fresh ID without changing the selected persona', async () => {
        boundary.mobile = true
        const imported = { name: card.name, personaPrompt: card.personaPrompt }
        const json = Buffer.from(JSON.stringify(imported))
        const data = Uint8Array.from(await PngChunk.write(icon, { persona: json.toString('base64') }) as Buffer)
        vi.mocked(withNativeSelectedPath).mockImplementationOnce(async (_, consume) => consume(
            { path: 'picked', name: 'persona.png', bytes: data.length, mimeType: 'image/png' }, async () => data,
        ))
        boundary.invoke.mockResolvedValueOnce({ data: Array.from(json), outputSize: json.length, metadata: null })
        await importUserPersona()
        expect(boundary.invoke).toHaveBeenCalledWith('native_media_persona_png', expect.objectContaining({
            cardBytes: null, defaultIcon: false, data: Array.from(data)
        }))
        expect(vi.mocked(saveImage).mock.calls[0]?.[0]).toBe(data)
        expect(DBState.db.personas[2]).toMatchObject({ ...imported, note: undefined, icon: 'assets/new-icon.png', id: expect.any(String) })
        expect(new Set(DBState.db.personas.map(entry => entry.id)).size).toBe(3)
        expect(DBState.db.selectedPersona).toBe(0)
        expect(alertNormal).toHaveBeenCalledWith(language.successImport)
    })

    it('leaves the library untouched after cancellation, missing metadata or a native failure', async () => {
        vi.mocked(selectFileByDom).mockResolvedValueOnce([]).mockResolvedValue([new File(['x'], 'persona.png')])
        await importUserPersona()
        expect(boundary.invoke).not.toHaveBeenCalled()
        expect(alertError).not.toHaveBeenCalled()
        boundary.invoke.mockResolvedValueOnce({ data: Array.from(Buffer.from('null')), outputSize: 4, metadata: null })
        await importUserPersona()
        expect(alertError).toHaveBeenCalledWith(language.errors.noData)
        const error = new Error('Synthetic failure')
        boundary.invoke.mockRejectedValueOnce(error)
        await importUserPersona()
        expect(alertError).toHaveBeenLastCalledWith(error)
        expect(saveImage).not.toHaveBeenCalled()
        expect(DBState.db.personas).toHaveLength(2)
        expect(alertNormal).not.toHaveBeenCalled()
    })
})
