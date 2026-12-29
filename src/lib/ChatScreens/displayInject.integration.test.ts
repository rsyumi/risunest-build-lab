// @vitest-environment happy-dom
import { afterEach, beforeEach, expect, it, vi } from 'vitest'

const core = vi.hoisted(() => ({ native: true, invoke: async (_command: string, _args: any): Promise<any> => { throw new Error('No core') } }))
vi.mock('src/ts/parser/nativeDisplayRouting', () => ({ routesDisplayNatively: () => core.native }))
vi.mock('@tauri-apps/api/core', () => ({
    convertFileSrc: (path: string) => `asset://${path}`, invoke: (command: string, args: any) => core.invoke(command, args),
}))

import type { Message } from 'src/ts/storage/database.svelte'
import type { NativeGenerationPort } from 'src/ts/storage/nativeGenerationPort'
import { bootChatInteractionApp, interactionCharacterId as characterId, interactionConversationId as conversationId } from './chatInteractionApp.testSupport'

let app: Awaited<ReturnType<typeof bootChatInteractionApp>> | undefined
let mounted: Record<string, any> | undefined
let target: HTMLDivElement

beforeEach(() => {
    target = document.createElement('div')
    target.style.height = '800px'
    document.body.append(target)
    vi.stubGlobal('ResizeObserver', class { observe() {} unobserve() {} disconnect() {} })
})
async function leave() {
    if (mounted && app) await app.svelte.unmount(mounted)
    mounted = undefined
}
afterEach(async () => {
    await leave()
    app?.restore()
    app = undefined
    vi.restoreAllMocks()
    vi.unstubAllGlobals()
    document.body.replaceChildren()
})

const wait = (ms: number) => new Promise(resolve => setTimeout(resolve, ms))
const rule = (input: string, out: string) => ({ comment: '', in: input, out, type: 'editdisplay', ableFlag: false })
const rules = [
    // Leaves the stored text as it is.
    rule(' TAG$', '@@inject'),
    // Changes it once.
    rule(' RAW$', ' DONE'), rule(' DONE$', '@@inject'),
    // Changes it on every pass.
    rule(' (\\++)$', ' $1+'), rule(' \\++$', '@@inject'),
]

/** The app core's display commands: each `@@inject` rule that matches leaves its input for the row, as in the core. */
function createDisplayCore() {
    const sessions: any[] = []
    return { sessions, async invoke(command: string, { request, session, reply }: any = {}): Promise<any> {
        if (command === 'render_display_epoch') return 1
        if (command === 'render_display_cancel') return null
        if (command === 'render_display_start') return { session: sessions.push(request), step: { kind: 'scripts', text: request.text } }
        if (command !== 'render_display_resume') throw new Error(`Unexpected command ${command}`)
        if (reply.kind === 'scripts') {
            return { session: null, step: { kind: 'done', html: `<p>${reply.text}</p>`, registrations: [], trim: true, styleHistory: false } }
        }
        const { text: stored, context } = sessions[session - 1]
        let text = stored
        const edits: { index: number, data: string }[] = []
        for (const { in: input, out } of rules) {
            if (out !== '@@inject') { text = text.replace(new RegExp(input), out); continue }
            if (!new RegExp(input).test(text)) continue
            edits.push({ index: context.index, data: text })
            text = text.replace(new RegExp(input), '')
        }
        return { session, step: { kind: 'scriptStep', value: { kind: 'done', text, edits, emotions: [], reads: [], untracked: false, history: { rows: [] } } } }
    } }
}

async function openScreen(native: boolean, last: string[]) {
    core.native = native
    const messages = Array.from({ length: 10 }, (_, index): Message =>
        ({ role: index % 2 ? 'char' : 'user', data: last[index - 10 + last.length] ?? `row ${index}`, chatId: `id-${index}` }))
    const current = app = await bootChatInteractionApp({ realChat: true, messages, customscript: rules as never, root: { risunestChatEditPopup: false } as never })
    const { runtime, raw } = current
    await (await import('src/ts/globalApi.svelte')).saveDb()
    const display = createDisplayCore()
    core.invoke = display.invoke
    let commits = 0
    const commit = runtime.store.commit.bind(runtime.store)
    runtime.store.commit = async request => { commits++; return commit(request) }
    const mount = async () => {
        const { default: Harness } = await import('./ChatInteractionSurfaces.test.svelte')
        mounted = current.svelte.mount(Harness, { target, props: { surface: 'bookmark' } })
    }
    const texts = async () => (await raw.readConversation(characterId, conversationId))!.value.message.map((row: Message) => row.data)
    /** Waits until nothing displays or saves any more. */
    const rest = async () => {
        const start = Date.now()
        let state = '', since = start
        while (Date.now() - since < 700) {
            if (Date.now() - start > 15_000) throw new Error('The chat never came to rest')
            await wait(50)
            const next = JSON.stringify([display.sessions.length, commits, target.querySelector('.default-chat-screen')?.textContent, await texts()])
            if (next !== state) [state, since] = [next, Date.now()]
        }
    }
    return { ...current, mount, texts, rest }
}

const rowElement = (id: string) => [...target.querySelectorAll<HTMLElement>('.default-chat-screen [data-chat-render-key]')]
    .find(node => node.querySelector(`[data-chat-id="${id}"]`))
const shown = (...ids: number[]) => ids.map(id => rowElement(`id-${id}`)?.querySelector('.chattext')?.textContent?.trim())
async function editRow(id: string, data: string) {
    const find = <T extends HTMLElement>(selector: string) => vi.waitFor(() => {
        const element = rowElement(id)?.querySelector<T>(selector)
        if (!element) throw new Error(`Row ${id} has no ${selector}`)
        return element
    })
    ;(await find('.button-icon-edit')).click()
    const area = await find<HTMLTextAreaElement>('.message-edit-area')
    area.value = data
    area.dispatchEvent(new Event('input', { bubbles: true }))
    await app!.svelte.tick()
    ;(await find('.button-icon-edit')).click()
}

const modes = [['native', true], ['TypeScript', false]] as const
it.each(modes)('comes to rest over the @@inject rules of a %s display and saves other edits', async (_mode, native) => {
    const screen = await openScreen(native, ['same TAG', 'once RAW', 'more +'])
    await screen.mount()
    await screen.rest()
    expect(shown(6, 7, 8, 9)).toEqual(['row 6', 'same', 'once', 'more'])
    await editRow('id-2', 'typed')
    await screen.rest()
    expect(await screen.texts()).toEqual([
        'row 0', 'row 1', 'typed', 'row 3', 'row 4', 'row 5', 'row 6', 'same TAG', 'once DONE', 'more +++++++++++',
    ])
    // An edit of the row itself starts the count again.
    await editRow('id-9', 'again +')
    await screen.rest()
    expect((await screen.texts()).at(-1)).toBe('again +++++++++++')
}, 120_000)

it.each(modes)('keeps the @@inject writes of a %s display for the end of a native send', async (_mode, native) => {
    const screen = await openScreen(native, ['once RAW'])
    const { runtime, raw } = screen
    const { reserveGeneration, noteNativeSend } = await import('src/ts/process/generationState')
    const { configurePersistentDataRuntime } = await import('src/ts/storage/persistentDataRuntime.svelte')
    const ticket = { epoch: '1', sequence: '1' }
    const cancel = vi.fn()
    configurePersistentDataRuntime({ nativeGeneration: {
        cancel, proof: async () => ({ ticket, revision: (await raw.readRoot()).revision, at: 'cancelled', affectedUnitKeys: [] }),
    } as Partial<NativeGenerationPort> as NativeGenerationPort })
    // The core prepares the send before its ticket guards the chat.
    const reservation = reserveGeneration()!
    noteNativeSend({ characterId, conversationId })
    await screen.mount()
    await screen.rest()
    expect(shown(9)).toEqual(['once'])
    expect((await screen.texts()).at(-1)).toBe('once RAW')
    runtime.installNativeGenerationGuard(ticket, { characterId, conversationId }, [])
    reservation.release()
    await screen.rest()
    expect((await screen.texts()).at(-1)).toBe('once RAW')
    expect(cancel).not.toHaveBeenCalled()
    await runtime.settleNativeGeneration({
        ticket, characterId, conversationId, phase: 'cancelled', pendingCommit: false, streaming: false, output: 'none', committedRevision: null,
    })
    await screen.rest()
    expect((await screen.texts()).at(-1)).toBe('once DONE')
}, 120_000)

it.each(modes)('hides what the @@inject rules of a %s display match when the text cannot be written', async (_mode, native) => {
    const screen = await openScreen(native, ['same TAG', 'once RAW'])
    vi.spyOn(screen.runtime, 'getNativeGenerationGuards').mockImplementation(() => { throw new Error('No guards') })
    vi.spyOn(console, 'error').mockImplementation(() => {})
    await screen.mount()
    await screen.rest()
    expect(shown(8, 9)).toEqual(['same', 'once'])
    expect((await screen.texts()).slice(-2)).toEqual(['same TAG', 'once RAW'])
    expect(document.body.textContent).not.toContain('Error while parsing chat message')
}, 120_000)
