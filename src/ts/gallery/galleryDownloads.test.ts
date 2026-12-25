import {describe, expect, it, vi} from 'vitest'

const nativePlatform = vi.hoisted(() => ({android: false}))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() =>
    nativePlatform.android ? {runtime: 'tauri', os: 'android'} : {runtime: 'web', os: 'windows'}))

import {get} from 'svelte/store'
import {downloadGallery, galleryArchiveDate, galleryDownloadName, type GalleryDownloadDependencies} from './galleryDownloads'
import {isLibraryFileOperationReserved, registerLibraryFileOperationGate} from '../storage/libraryFileOperation'
import {nativeFileOperation} from '../storage/nativeFileJobManager'
import type {NativeFileJobResult, NativeGalleryExportInput} from '../storage/nativeFileJobs'
import type {ScopedRevisionReader} from '../storage/storeSelectors'
import {nativeRevisionPin} from '../../../tests/support/nativeRevisionPin'

const result: NativeFileJobResult = {revision: 4, sourceBytes: 3, sourceSha256: 'a'.repeat(64),
    sourceFingerprintKind: 'whole-file-sha256', characterCount: 0, presetCount: 0, warningCodes: []}
function dependencies(runExport: GalleryDownloadDependencies['runExport']): GalleryDownloadDependencies {
    return {isDesktop: () => true, isAndroid: () => false, isIOS: () => false,
        runtime: () => ({revision: 4, flushPendingData: async () => {}}),
        acquireCurrentRevision: async () => {throw new Error('Only the names of assets come from a pinned read')},
        chooseDestination: async () => '/synthetic/chosen.zip', runExport,
        downloadWeb: async () => {throw new Error('Native downloads must not read WebView bytes')}}
}
describe('gallery downloads', () => {
    it('uses the media suffix once and sanitizes names', () => {
        expect(galleryDownloadName('photo.PNG', 'id', 'webp')).toBe('photo.webp')
        expect(galleryDownloadName('gemini-audio', 'id', 'wav')).toBe('gemini-audio.wav')
        expect(galleryDownloadName('theme.CSS', 'id', 'css')).toBe('theme.css')
        expect(galleryDownloadName('', 'id', 'mp4')).toBe('id.mp4')
        expect(galleryDownloadName('../bad:name. ', 'id', 'png')).toBe('.._bad_name.png')
        expect(galleryDownloadName('x'.repeat(130), 'id', 'png')).toBe(`${'x'.repeat(120)}.png`)
        for (const [name, extension, expected] of [
            ['한'.repeat(120), 'png', `${'한'.repeat(83)}.png`],
            ['😀'.repeat(120), 'png', `${'😀'.repeat(62)}.png`],
            ['한'.repeat(120), '한'.repeat(120), `${'한'.repeat(44)}.${'한'.repeat(40)}`],
            ['CON', 'png', '_CON.png'],
            ['aux.other', 'png', '_aux.other.png'],
            ['LPT¹', 'png', '_LPT¹.png'],
            ['COM10', 'png', 'COM10.png'],
        ]) {
            const actual = galleryDownloadName(name, 'id', extension)
            expect(actual).toBe(expected)
            expect(new TextEncoder().encode(actual).length).toBeLessThanOrEqual(255)
        }
        expect(galleryArchiveDate(new Date(2026, 9, 20, 0, 30))).toBe('2026-10-20')
        expect(galleryArchiveDate(new Date(2026, 0, 5, 23, 59))).toBe('2026-01-05')
    })
    const assetNames = async (reader: ScopedRevisionReader) => [{key: 'assets/shared.png', name: `at-${reader.revision}`, section: 'icons'}]
    it('hands the pin that the names of the assets came from to the job after the picker flush', async () => {
        // The store has moved on to 9 since the flush.
        const pin = nativeRevisionPin(9, {})
        const events: string[] = []
        const requests: NativeGalleryExportInput[] = []
        const deps = dependencies(async request => {
            expect(pin.release).not.toHaveBeenCalled()
            requests.push(request)
            return {...result, warningCodes: ['gallery-skipped:2']}
        })
        deps.runtime = () => ({revision: 4, flushPendingData: async () => {events.push('flush')}})
        deps.acquireCurrentRevision = async () => {events.push('pin'); return pin}
        deps.chooseDestination = async name => {
            events.push(name)
            return '/synthetic/chosen.zip'
        }
        const answer = await downloadGallery({kind: 'asset', archive: true, suggestedName: 'owner/icons.zip', captureEntries: assetNames}, {}, deps)
        expect(answer).toEqual({cancelled: false, skipped: 2})
        expect(events).toEqual(['owner_icons.zip', 'flush', 'pin'])
        expect(requests).toEqual([{destination: {type: 'desktopPath', path: '/synthetic/chosen.zip'}, lease: 'snapshot-9', archive: true,
            selection: {kind: 'asset', entries: [{key: 'assets/shared.png', name: 'at-9', section: 'icons'}]}}])
        expect(pin.release).toHaveBeenCalledOnce()
    })
    it('keeps the extension when an iOS gallery name exceeds the Files picker byte limit', async () => {
        const deps = dependencies(async request => {
            expect(request.destination).toEqual({type: 'iosFiles', suggestedName: `A_B${'한'.repeat(77)}.zip`})
            return result
        })
        deps.isDesktop = () => false
        deps.isIOS = () => true
        await expect(downloadGallery({kind: 'inlay', keys: [], archive: true, suggestedName: `A/B${'한'.repeat(80)}.zip`}, {}, deps))
            .resolves.toEqual({cancelled: false, skipped: 0})
    })
    it('picks the Android destination once and releases it when the export fails', async () => {
        const events: unknown[] = []
        const reservation = {requestId: 'synthetic-request', bind: async () => {}, release: async () => {events.push('release')}}
        const requests: NativeGalleryExportInput[] = []
        const deps = dependencies(async request => {
            requests.push(request)
            throw {code: 'unreadable-item'}
        })
        deps.isDesktop = () => false
        deps.isAndroid = () => true
        deps.reserveAndroidDestination = async (name, kind) => { events.push(['pick', name, kind]); return reservation }
        await expect(downloadGallery({kind: 'inlay', keys: ['first'], archive: true, suggestedName: 'attachments.zip'}, {}, deps))
            .rejects.toEqual({code: 'unreadable-item'})
        expect(requests.map(request => request.destination))
            .toEqual([{type: 'androidSaf', suggestedName: 'attachments.zip', reservation}])
        expect(events).toEqual([['pick', 'attachments.zip', 'download'], 'release'])
    })
    it('starts no job for assets that are gone from the pinned revision', async () => {
        const pin = nativeRevisionPin(9, {})
        const deps = dependencies(async () => {throw new Error('unexpected export')})
        deps.acquireCurrentRevision = async () => pin
        const gone = new Error('Asset registrations changed')
        await expect(downloadGallery({kind: 'asset', archive: true, suggestedName: 'owner.zip',
            captureEntries: async () => {throw gone}}, {}, deps)).rejects.toBe(gone)
        expect(pin.release).toHaveBeenCalledOnce()
    })
    it('lets the job pin the selected inlays without loading metadata or bodies', async () => {
        const sent: NativeGalleryExportInput[] = []
        await downloadGallery({kind: 'inlay', keys: ['first', 'second'], archive: true, suggestedName: 'attachments.zip'}, {},
            dependencies(async input => {sent.push(input); return result}))
        expect(sent).toEqual([{destination: {type: 'desktopPath', path: '/synthetic/chosen.zip'}, archive: true,
            selection: {kind: 'inlay', keys: ['first', 'second']}}])
    })
    it('does not export when the system picker is cancelled', async () => {
        const deps = dependencies(async () => {throw new Error('unexpected export')})
        deps.chooseDestination = async () => null
        expect(await downloadGallery({kind: 'inlay', keys: ['first'], archive: false, suggestedName: 'photo.png'}, {}, deps))
            .toEqual({cancelled: true, skipped: 0})
    })
    it('holds the Android background task from the picker return through the export', async () => {
        const events: string[] = []
        nativePlatform.android = true
        window.RisuBackgroundTasks = {
            begin: async (_id, kind) => { events.push(`hold ${kind}`); return 'active' },
            progress: async () => undefined,
            end: async () => { events.push('end hold') },
        }
        try {
            const deps = dependencies(async () => { events.push('export'); return result })
            deps.isDesktop = () => false
            deps.isAndroid = () => true
            deps.reserveAndroidDestination = async () => {
                events.push('pick')
                return {requestId: 'synthetic-request', bind: async () => {}, release: async () => { events.push('release') }}
            }
            await downloadGallery({kind: 'inlay', keys: ['first'], archive: true, suggestedName: 'attachments.zip'}, {}, deps)
        } finally {
            nativePlatform.android = false
            delete window.RisuBackgroundTasks
        }
        expect(events).toEqual(['pick', 'hold export', 'export', 'release', 'end hold'])
    })
    it('waits for sync and backups to settle before the picker, and its cancel ends the wait', async () => {
        const picks: string[] = []
        let settle!: () => void
        const unregister = registerLibraryFileOperationGate(() => new Promise<void>(resolve => { settle = resolve }))
        try {
            const deps = dependencies(async () => result)
            deps.chooseDestination = async name => { picks.push(name); return '/synthetic/chosen.zip' }
            const input = {kind: 'inlay' as const, keys: ['first'], archive: true, suggestedName: 'attachments.zip'}
            const exporting = downloadGallery(input, {}, deps)
            await vi.waitFor(() => expect(get(nativeFileOperation)?.waitingForSync).toBe(true))
            expect(picks).toEqual([])
            settle()
            expect(await exporting).toEqual({cancelled: false, skipped: 0})
            expect(picks).toEqual(['attachments.zip'])

            const controller = new AbortController()
            const waiting = downloadGallery(input, {signal: controller.signal}, deps)
            await vi.waitFor(() => expect(get(nativeFileOperation)?.waitingForSync).toBe(true))
            controller.abort()
            expect(await waiting).toEqual({cancelled: true, skipped: 0})
            expect(picks).toEqual(['attachments.zip'])
            expect(isLibraryFileOperationReserved()).toBe(false)
        } finally { unregister() }
    })
})
