import { afterEach, describe, expect, it, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'
import { appUpdateState, initialAppUpdateState } from 'src/ts/update/state.svelte'
import { registerWindowCloseDrain } from 'src/ts/storage/syncExitProduction'
import { languageEnglish } from 'src/lang/en'
import UpdatePopup from './UpdatePopup.svelte'

const native = vi.hoisted(() => ({ close: vi.fn() }))
const notes = vi.hoisted(() => ({ render: async (_markdown: string): Promise<string> => '' }))
vi.mock('@tauri-apps/api/window', () => ({ getCurrentWindow: () => native }))
vi.mock('src/ts/storage/database.svelte', () => ({ getDatabase: () => ({ language: 'en' }) }))
vi.mock('src/ts/globalApi.svelte', () => ({ openURL: vi.fn() }))
vi.mock('src/ts/text/textService', () => ({ renderReleaseNotes: (markdown: string) => notes.render(markdown) }))
vi.mock('src/ts/update/controller', () => ({
    applyAppUpdate: vi.fn(), cancelAppUpdateDownload: vi.fn(),
    dismissAppUpdate: vi.fn(), skipAppUpdate: vi.fn(),
}))

let component: ReturnType<typeof mount> | undefined
let target: HTMLDivElement | undefined
afterEach(async () => {
    if (component) await unmount(component)
    target?.remove()
    appUpdateState.set({ ...initialAppUpdateState })
    native.close.mockReset()
})

it('shows the current-version result without an error or install action', async () => {
    appUpdateState.set({ ...initialAppUpdateState, phase: 'current', popupVisible: true })
    target = document.createElement('div')
    document.body.append(target)
    component = mount(UpdatePopup, { target })
    await tick()
    expect(target.textContent).toContain(languageEnglish.risuNest.update.current)
    expect(target.textContent).not.toContain(languageEnglish.risuNest.update.checkFailed)
    expect(target.querySelector('[role=alert]')).toBeNull()
    expect([...target.querySelectorAll('button')].map(button => button.textContent?.trim())).toEqual([languageEnglish.risuNest.update.close])
})

it('keeps the notes it shows until newer ones are ready and shows them as written when they fail', async () => {
    const pending: Record<string, { resolve(html: string): void, reject(error: Error): void }> = {}
    notes.render = (markdown) => new Promise((resolve, reject) => { pending[markdown] = { resolve, reject } })
    const offer = (markdown: string) => appUpdateState.set({
        ...initialAppUpdateState, phase: 'available', popupVisible: true,
        update: { handleId: 'synthetic', version: '1.0.0', pubDate: '2026-01-01', notes: markdown, localizedNotes: {},
            releasePage: '', installStrategy: 'self-install', downloadUrl: '', downloadSize: 1, format: 'nsis' },
    })
    const settle = async () => {
        await new Promise((resolve) => setTimeout(resolve))
        await tick()
    }
    offer('# First')
    target = document.createElement('div')
    document.body.append(target)
    component = mount(UpdatePopup, { target })
    await settle()
    pending['# First'].resolve('<h1>First</h1>\n')
    await settle()
    expect(target.querySelector('h3')?.textContent).toBe('First')

    offer('# Second')
    await settle()
    expect(target.querySelector('h3')?.textContent).toBe('First')
    pending['# Second'].resolve('<h1>Second</h1>\n')
    await settle()
    expect(target.querySelector('h3')?.textContent).toBe('Second')

    offer('# Third')
    await settle()
    pending['# Third'].reject(new Error('synthetic failure'))
    await settle()
    expect(target.querySelector('h3')).toBeNull()
    expect(target.textContent).toContain('# Third')
    notes.render = async () => ''
})

describe('staged Linux update exit', () => {
    it('shows and copies device information with update errors', async () => {
        const writeText = vi.fn(async () => {})
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } })
        appUpdateState.set({ ...initialAppUpdateState, phase: 'error', popupVisible: true, error: 'synthetic update failure' })
        target = document.createElement('div')
        document.body.append(target)
        component = mount(UpdatePopup, { target })
        await tick()
        target.querySelector('summary')!.click()
        await tick()
        const report = target.querySelector('pre')!.textContent!
        expect(report).toContain('RisuNest Version:')
        expect(report).toContain('Device:')
        expect(report).toContain('synthetic update failure')
        target.querySelector<HTMLButtonElement>(`button[aria-label="${languageEnglish.copy}"]`)!.click()
        await vi.waitFor(() => expect(writeText).toHaveBeenCalledWith(report))
    })
    it('shows a failed copy of the device information', async () => {
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => { throw new Error('synthetic denial') }) } })
        Object.defineProperty(document, 'execCommand', { configurable: true, value: vi.fn(() => false) })
        try {
            appUpdateState.set({ ...initialAppUpdateState, phase: 'error', popupVisible: true, error: 'synthetic update failure' })
            target = document.createElement('div')
            document.body.append(target)
            component = mount(UpdatePopup, { target })
            await tick()
            target.querySelector('summary')!.click()
            await tick()
            const copy = target.querySelector<HTMLButtonElement>(`button[aria-label="${languageEnglish.copy}"]`)!
            expect(copy.title).toBe(languageEnglish.copy)
            copy.click()
            await vi.waitFor(() => expect(copy.title).toBe(languageEnglish.risuNest.networkLog.clipboardDenied))
        } finally {
            Reflect.deleteProperty(document, 'execCommand')
        }
    })
    it('uses the close coordinator and preserves a cancelled decision', async () => {
        let closeHandler!: (event: { preventDefault(): void }) => void | Promise<void>
        const destroy = vi.fn(async () => {})
        let finish!: (disposition: 'exit' | 'cancelled') => void
        const requestExit = vi.fn(() => new Promise<'exit' | 'cancelled'>(resolve => { finish = resolve }))
        await registerWindowCloseDrain({
            onCloseRequested: async handler => { closeHandler = handler; return () => {} }, destroy,
        }, { requestExit } as never)
        native.close.mockImplementation(async () => closeHandler({ preventDefault: vi.fn() }))
        appUpdateState.set({
            ...initialAppUpdateState, phase: 'staged', popupVisible: true,
            update: { handleId: 'synthetic', version: '1.0.0', pubDate: '2026-01-01', notes: '', localizedNotes: {},
                releasePage: '', installStrategy: 'stage-deb', downloadUrl: '', downloadSize: 1, format: 'deb' },
            stagedDeb: { path: '/synthetic/update.deb', installCommand: 'synthetic install' },
        })
        target = document.createElement('div')
        document.body.append(target)
        component = mount(UpdatePopup, { target })
        await tick()
        const exit = [...target.querySelectorAll('button')].find(button => button.textContent?.trim() === languageEnglish.risuNest.update.exitApp)!
        exit.click()
        await tick()
        expect(requestExit).toHaveBeenCalledOnce()
        expect(destroy).not.toHaveBeenCalled()
        finish('cancelled')
        await native.close.mock.results[0].value
        expect(destroy).not.toHaveBeenCalled()
        exit.click()
        finish('exit')
        await native.close.mock.results[1].value
        expect(destroy).toHaveBeenCalledOnce()
    })
})
