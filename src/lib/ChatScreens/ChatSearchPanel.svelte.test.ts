import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { flushSync, mount, unmount } from 'svelte'
import { writable } from 'svelte/store'
import type { ChatViewportHandle } from 'src/ts/chatViewport'
import { chatSearchUi, provideChatSearchViewport } from 'src/ts/chatSearch/chatSearchUi.svelte'
import { chatOf, message, SyntheticHost } from 'src/ts/chatSearch/chatSearchHost.testSupport'
import { changeLanguage, language } from 'src/lang'

const mocks = vi.hoisted(() => ({ host: null as unknown as import('src/ts/chatSearch/chatSearchHost').ChatSearchHost, width: null as string | null }))
vi.mock('src/ts/chatSearch/chatSearchHost', () => ({
    chatSearchHost: new Proxy({}, { get: (_, key) => Reflect.get(mocks.host, key) }),
}))
vi.mock('src/ts/stores.svelte', () => ({
    DBState: { db: { characters: [{ name: 'Mina' }] } },
    selectedCharID: writable(0),
    alertStore: writable({ type: 'none', msg: '' }),
}))
vi.mock('src/ts/durableReroll', () => ({ activeRerollConversations: writable(new Map()) }))
vi.mock('src/ts/process/generationState', () => ({ doingChat: writable(false) }))
vi.mock('src/ts/util', () => ({ getUserName: () => 'Me' }))
vi.mock('src/ts/storage/deviceMarkers', () => ({
    getDeviceMarkers: () => ({ getItem: () => mocks.width, setItem: (_: string, value: string) => { mocks.width = value } }),
}))

import ChatSearchPanel from './ChatSearchPanel.svelte'

describe('chat search panel', () => {
    let instance: ReturnType<typeof mount> | undefined
    let releaseViewport: () => void
    const jumpTo = vi.fn(async () => true), jumpToTop = vi.fn(async () => true)
    const root = () => document.querySelector<HTMLElement>('.risu-chat-search')!
    const button = (name: string) => [...root().querySelectorAll('button')].find(item => (item.getAttribute('aria-label') ?? item.textContent?.trim()) === name)!
    const input = (name: string) => root().querySelector<HTMLInputElement>(`input[aria-label="${name}"]`)!
    const settle = async () => { await vi.advanceTimersByTimeAsync(1_000); flushSync() }
    const press = async (element: HTMLElement) => { element.click(); await settle() }
    const type = async (name: string, value: string) => {
        input(name).value = value
        input(name).dispatchEvent(new Event('input', { bubbles: true }))
        await settle()
    }
    /** The messages in the list with the text of each line, matches in brackets. */
    const listed = () => [...root().querySelectorAll<HTMLElement>('[data-message]')].map(group => [
        group.dataset.message,
        ...[...group.querySelectorAll('.line-clamp-2')].map(line => [...line.childNodes].map(node =>
            node instanceof HTMLElement ? `[${node.tagName === 'INS' ? '+' : node.tagName === 'DEL' ? '-' : ''}${node.textContent}]` : node.textContent).join('')),
    ])
    const text = () => language.risuNest.promptSearch
    const chatText = () => language.risuNest.chatSearch

    async function open(host: SyntheticHost, screenWidth = 1200) {
        mocks.host = host
        const screen = document.body.appendChild(document.createElement('div'))
        Object.defineProperty(screen, 'clientWidth', { value: screenWidth })
        const chat = screen.appendChild(document.createElement('div'))
        instance = mount(ChatSearchPanel, { target: screen, props: { chat } })
        await settle()
        // What was searched for last is kept from one test to the next.
        await press(button(language.search))
        await type(language.search, '')
    }

    beforeEach(async () => {
        await changeLanguage('en')
        vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
        mocks.width = null
        chatSearchUi.open = true
        releaseViewport = provideChatSearchViewport({ jumpTo, jumpToTop } as unknown as ChatViewportHandle)
    })
    afterEach(async () => {
        if (instance) await unmount(instance)
        instance = undefined
        releaseViewport()
        vi.useRealTimers()
        vi.restoreAllMocks()
        vi.clearAllMocks()
        document.body.replaceChildren()
    })

    it('lists the matches by message and goes to the one picked', async () => {
        const host = new SyntheticHost({ ...chatOf('a', []), message: [message('moon', 'm0', 'user'), message('a moon\nno\nthe moon', 'm1')] })
        host.firstMessage = 'first moon'
        await open(host)
        await type(language.search, 'moon')
        expect(listed()).toEqual([['1', 'a [moon]', 'the [moon]'], ['0', '[moon]'], ['-1', 'first [moon]']])
        expect([...root().querySelectorAll('.sticky')].map(name => name.textContent?.replace(/\s+/g, ' ').trim())).toEqual([
            `Mina #1 ${text().blockCount.replace('{0}', '2')}`, 'Me #0', `Mina ${language.firstMessage}`,
        ])

        await press(root().querySelectorAll<HTMLElement>('.line-clamp-2')[1])
        expect(jumpTo).toHaveBeenLastCalledWith(1, expect.objectContaining({ highlight: true }))
        expect(root().querySelector('[aria-current="true"]')?.textContent).toBe('the moon')
        expect(root().textContent).toContain('2 / 4')
        await press(button(chatText().next))
        expect(jumpTo).toHaveBeenLastCalledWith(0, expect.anything())
        await press(button(chatText().next))
        expect(jumpToTop).toHaveBeenCalledOnce()
    })

    it('goes to a match of the new query on Enter, and leaves the former list alone', async () => {
        await open(new SyntheticHost(chatOf('a', ['moon', 'sun'])))
        await type(language.search, 'sun')
        const list = () => root().querySelector('[data-message]')!.parentElement!
        expect(list().inert).toBe(false)
        input(language.search).value = 'moon'
        input(language.search).dispatchEvent(new Event('input', { bubbles: true }))
        flushSync()
        expect([listed(), list().inert]).toEqual([[['1', '[sun]']], true])
        input(language.search).dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }))
        await settle()
        expect(jumpTo.mock.calls.map(([index]: unknown[]) => index)).toEqual([0])
        expect([listed(), list().inert]).toEqual([[['0', '[moon]']], false])
        expect(root().textContent).toContain('1 / 1')
    })

    it('lists the messages near the visible part only, without moving them', async () => {
        const ROW = 80, VIEW = 600
        const list = () => root().querySelector<HTMLElement>('[data-message]')!.parentElement!
        const space = () => parseFloat((list().firstElementChild as HTMLElement).style.height)
        const rows = () => [...list().querySelectorAll<HTMLElement>('[data-message]')]
        let scrollTop = 0
        vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (this: HTMLElement) {
            if (this.dataset.message === undefined) return new DOMRect(0, 0, 300, VIEW)
            return new DOMRect(0, space() + rows().indexOf(this) * ROW - scrollTop, 300, ROW)
        })
        vi.spyOn(Element.prototype, 'scrollTop', 'get').mockImplementation(() => scrollTop)
        vi.spyOn(Element.prototype, 'scrollTop', 'set').mockImplementation(value => { scrollTop = value })
        const scroll = async (to: number) => {
            scrollTop = to
            list().dispatchEvent(new Event('scroll'))
            await settle()
        }
        /** The place in the whole list of each message on screen, which `scrollTop` has to stay in step with. */
        const check = () => {
            const first = 499 - Number(rows()[0].dataset.message)
            expect(rows().map(row => 499 - Number(row.dataset.message))).toEqual(rows().map((_, place) => first + place))
            expect(rows().length).toBeLessThanOrEqual(80)
            expect(first * ROW).toBe(space())
            expect(space()).toBeLessThanOrEqual(scrollTop)
            expect(space() + rows().length * ROW).toBeGreaterThanOrEqual(Math.min(scrollTop + VIEW, 500 * ROW))
        }
        await open(new SyntheticHost(chatOf('a', Array(500).fill('moon'))))
        await type(language.search, 'moon')
        const end = 500 * ROW - VIEW
        for (let to = 0; to < end; to += 500) { await scroll(to); check() }
        await scroll(end)
        check()
        expect(rows().at(-1)!.dataset.message).toBe('0')
        for (let to = end; to > 20_000; to -= 500) { await scroll(to); check() }
        let listedOnTheWay = 0
        const observer = new MutationObserver(records => {
            listedOnTheWay += records.flatMap(({ addedNodes }) => [...addedNodes]).filter(node => node instanceof HTMLElement && node.dataset.message).length
        })
        observer.observe(list(), { childList: true })
        await scroll(300)
        observer.disconnect()
        expect(rows()[0].dataset.message).toBe('499')
        expect([space(), rows().length <= 80]).toEqual([0, true])
        expect(listedOnTheWay).toBeGreaterThan(0)
        expect(listedOnTheWay).toBeLessThanOrEqual(80)
    })

    it('shortens a message with many matches, and folds it again', async () => {
        await open(new SyntheticHost(chatOf('a', [Array(30).fill('moon').join('\n')])))
        await type(language.search, 'moon')
        const lines = () => listed()[0].length - 1
        expect(lines()).toBe(3)
        await press(button(text().showMore.replace('{0}', '27')))
        expect(lines()).toBe(23)
        await press(button(text().showMore.replace('{0}', '7')))
        expect(lines()).toBe(30)
        await press(button(language.risuNest.catalog.collapse))
        expect(lines()).toBe(3)
    })

    it('shows what each replacement gives, replaces what is checked, and takes it back', async () => {
        const host = new SyntheticHost(chatOf('a', ['one moon', 'moon moon']))
        await open(host)
        await type(language.search, 'moon')
        await press(button(text().replace))
        await type(text().replaceWith, 'star')
        expect(listed()).toEqual([['1', '[-moon][+star] moon', 'moon [-moon][+star]'], ['0', 'one [-moon][+star]']])

        const checks = root().querySelectorAll<HTMLInputElement>('[data-message="1"] input[type="checkbox"]')
        await press(checks[2])
        expect([...root().querySelectorAll<HTMLInputElement>('input[type="checkbox"]')].map(check => [check.checked, check.indeterminate]))
            .toEqual([[false, true], [false, true], [true, false], [false, false], [true, false]])
        await press(button(chatText().replaceCount.replace('{0}', '2')))
        expect(host.texts()).toEqual(['one star', 'star moon'])
        expect(root().querySelector('[role="status"]')?.textContent).toContain(text().replaced.replace('{0}', '2'))
        expect(listed()).toEqual([['1', '[+star] moon'], ['0', 'one [+star]']])

        await press(button(text().undo))
        expect(host.texts()).toEqual(['one moon', 'moon moon'])
        expect(root().querySelector('[role="status"]')).toBeNull()
    })

    it('cannot replace while a reply is being written', async () => {
        const host = new SyntheticHost(chatOf('a', ['moon']))
        host.generating = true
        await open(host)
        await type(language.search, 'moon')
        await press(button(text().replace))
        expect(button(chatText().replaceCount.replace('{0}', '1')).disabled).toBe(true)
    })

    it('covers a narrow chat with the list, and makes room for the match that was picked', async () => {
        await open(new SyntheticHost(chatOf('a', ['moon', 'moon'])), 390)
        await type(language.search, 'moon')
        expect(root().querySelector('[role="separator"]')).toBeNull()
        await press(root().querySelector<HTMLElement>('.line-clamp-2')!)
        expect(listed()).toEqual([])
        expect(root().textContent).toContain('1 / 2')
        await press(button(chatText().next))
        expect(jumpTo).toHaveBeenLastCalledWith(0, expect.anything())
        await press(button(chatText().results))
        expect(listed()).toHaveLength(2)
        expect(input(language.search).value).toBe('moon')

        await press(button(chatText().next))
        expect(listed()).toEqual([])
        // The user asks for the search again.
        chatSearchUi.focus++
        await settle()
        expect(listed()).toHaveLength(2)
        expect(document.activeElement).toBe(input(language.search))
    })

    it('tells a broken pattern from a search without a match', async () => {
        await open(new SyntheticHost(chatOf('a', ['moon'])))
        await type(language.search, '(')
        expect(root().textContent).toContain(text().noMatch)
        await press(button(language.regex))
        expect(root().textContent).toContain(text().invalidRegex)
        expect(root().textContent).not.toContain(text().noMatch)
        await press(button(language.regex))
    })

    it('opens with the width it was given last', async () => {
        await open(new SyntheticHost(chatOf('a', ['moon'])))
        const width = () => parseInt(root().style.width)
        const first = width()
        Object.defineProperty(root(), 'offsetWidth', { value: first })
        root().querySelector('[role="separator"]')!.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowLeft', bubbles: true }))
        flushSync()
        expect(width()).toBe(first + 16)
        await unmount(instance!)
        instance = undefined
        await open(new SyntheticHost(chatOf('a', ['moon'])))
        expect(width()).toBe(first + 16)
    })
})
