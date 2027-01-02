import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ChatSearch } from './chatSearch.svelte'
import { chatOf, message, SyntheticHost } from './chatSearchHost.testSupport'

vi.spyOn(console, 'error').mockImplementation(() => {})

const settle = () => vi.advanceTimersByTimeAsync(1_000)
const listed = (search: ChatSearch) => search.found.map(({ index, count }) => [index, count])

describe('chat search', () => {
    let search: ChatSearch
    const open = async (host: SyntheticHost, query = 'moon', mode: 'search' | 'replace' = 'search') => {
        search = new ChatSearch(host)
        search.setMode(mode)
        search.setQuery(query)
        await settle()
        return search
    }

    /** Holds the read of message 0 back until the returned function is called. What is found before is listed. */
    const holdOldest = (host: SyntheticHost) => {
        let release!: () => void
        const held = new Promise<void>(resolve => { release = resolve })
        const { openReader } = new SyntheticHost(host.chat)
        host.openReader = () => {
            const reader = openReader()!
            return { ...reader, read: async (start, limit) => {
                if (start === 0) await held
                return reader.read(start, limit)
            } }
        }
        let now = 0
        vi.spyOn(performance, 'now').mockImplementation(() => now += 60)
        return release
    }

    /** Holds writes back until the returned function is called. */
    const holdWrite = (host: SyntheticHost) => {
        let release!: () => void
        const held = new Promise<void>(resolve => { release = resolve })
        host.beforeWrite = () => held
        return release
    }

    beforeEach(() => { vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] }) })
    afterEach(() => {
        search.dispose()
        vi.mocked(performance.now).mockRestore?.()
        vi.useRealTimers()
    })

    it('lists the newest message first, and the first message last', async () => {
        const host = new SyntheticHost(chatOf('a', ['moon', 'sun', 'Moon moon']))
        host.firstMessage = 'moon'
        await open(host)
        expect(listed(search)).toEqual([[2, 2], [0, 1], [-1, 1]])
        search.setOption('matchCase', true)
        await settle()
        expect(listed(search)).toEqual([[2, 1], [0, 1], [-1, 1]])
        search.setMode('replace')
        expect(listed(search)).toEqual([[2, 1], [0, 1]])
    })

    it('goes around the ends of the list and opens the line of the match', async () => {
        await open(new SyntheticHost(chatOf('a', ['moon', Array(30).fill('moon').join('\n')])))
        const arrived = vi.fn()
        search.step(-1, arrived)
        expect(arrived).toHaveBeenLastCalledWith({ index: 0, nth: 0 })
        expect([search.current, search.ordinal]).toEqual([{ index: 0, nth: 0 }, 30])
        search.step(1)
        expect(search.current).toEqual({ index: 1, nth: 0 })
        expect(search.limitOf(1)).toBe(3)
        search.select({ index: 1, nth: 23 })
        expect(search.limitOf(1)).toBe(43)
        search.select({ index: 1, nth: 5 })
        expect(search.limitOf(1)).toBe(43)
        search.setQuery('none')
        await settle()
        search.step(1, arrived)
        expect(arrived).toHaveBeenCalledOnce()
    })

    it('goes to a match of what was typed last, as soon as it is found', async () => {
        await open(new SyntheticHost(chatOf('a', ['moon', 'sun'])), 'sun')
        const arrived = vi.fn()
        search.setQuery('moon')
        search.step(1, arrived)
        await vi.advanceTimersByTimeAsync(10)
        expect(arrived.mock.calls).toEqual([[{ index: 0, nth: 0 }]])
        expect([search.ordinal, search.total]).toEqual([0, 1])
    })

    it.each<[string, (search: ChatSearch) => void, number | null]>([
        ['', () => {}, 0],
        [', unless the user picked another', search => search.select({ index: 5, nth: 0 }), null],
        [', unless the user searched for something else', search => search.setQuery('moo'), null],
    ])('goes to the last match once all are found%s', async (_, meanwhile, index) => {
        const host = new SyntheticHost(chatOf('a', Array(65).fill('moon')))
        const readRest = holdOldest(host)
        await open(host)
        expect([search.searching, search.total]).toEqual([true, 64])
        const arrived = vi.fn()
        search.step(-1, arrived)
        expect(arrived).not.toHaveBeenCalled()
        meanwhile(search)
        readRest()
        await settle()
        expect([search.total, arrived.mock.calls]).toEqual([65, index === null ? [] : [[{ index, nth: 0 }]]])
    })

    it('gives the choice for all to the matches that are found later', async () => {
        const host = new SyntheticHost(chatOf('a', Array(65).fill('moon')))
        const readRest = holdOldest(host)
        await open(host, 'moon', 'replace')
        search.setReplacement('star')
        search.toggleAll()
        search.toggleMatch(64, 0)
        expect([search.searching, search.total, search.chosen]).toEqual([true, 64, 1])
        readRest()
        await settle()
        expect([search.searching, search.total, search.chosen]).toEqual([false, 65, 1])
        await search.replace()
        expect(host.texts().filter(text => text === 'star')).toHaveLength(1)
    })

    it('takes no choice from the list of a former search', async () => {
        const host = new SyntheticHost(chatOf('a', ['sun sun moon', 'sun moon moon']))
        await open(host, 'sun', 'replace')
        search.setReplacement('star')
        search.setQuery('moon')
        const former = search.found
        search.toggleMatch(0, 1)
        search.toggleMessage(former[0])
        search.toggleAll()
        search.select({ index: 0, nth: 1 })
        await settle()
        expect([search.total, search.chosen, search.current]).toEqual([3, 3, null])
        await search.replace()
        expect([host.texts(), search.total]).toEqual([['sun sun star', 'sun star star'], 3])
    })

    it('goes back to the list where the new text is the same as the old', async () => {
        const host = new SyntheticHost(chatOf('a', ['moon']))
        await open(host, 'moon', 'replace')
        search.setReplacement('moon')
        await search.replace()
        expect([search.replaced, search.total]).toEqual([true, 0])
        await search.undo()
        await settle()
        expect([search.replaced, search.failed, search.total]).toEqual([false, null, 1])
    })

    it('searches what a replace wrote, also in a chat that does not tell of the change', async () => {
        const host = new SyntheticHost(chatOf('a', ['moon', 'sun']))
        const { openReader } = host
        host.openReader = () => ({ ...openReader()!, version: 'same' })
        await open(host, 'moon', 'replace')
        search.setReplacement('star')
        await search.replace()
        search.setQuery('star')
        await settle()
        expect(listed(search)).toEqual([[0, 1]])
    })

    it('replaces the chosen matches only, and takes it back', async () => {
        const host = new SyntheticHost(chatOf('a', ['a moon', 'moon moon moon', 'moon']))
        host.firstMessage = 'moon'
        await open(host, 'moon', 'replace')
        search.setReplacement('star')
        search.toggleMatch(1, 1)
        search.toggleMessage(search.message(2)!)
        expect([search.total, search.chosen]).toEqual([5, 3])
        await search.replace()
        expect(host.texts()).toEqual(['a star', 'star moon star', 'moon'])
        expect([search.replaced, search.total, listed(search)]).toEqual([true, 3, [[1, 2], [0, 1]]])
        expect(search.ranges.of(search.message(1)!).map(({ start, end }) => 'star moon star'.slice(start, end))).toEqual(['star', 'star'])
        await settle()
        expect(search.replaced).toBe(true)

        await search.undo()
        await settle()
        expect(host.texts()).toEqual(['a moon', 'moon moon moon', 'moon'])
        expect([search.replaced, search.total, search.chosen]).toEqual([false, 5, 3])
    })

    it('leaves a message alone that changed since it was searched, or since it was replaced', async () => {
        const host = new SyntheticHost(chatOf('a', ['moon', 'moon']))
        await open(host, 'moon', 'replace')
        search.setReplacement('star')
        host.beforeWrite = () => { host.chat.message[0].data = 'a new moon' }
        await search.replace()
        expect(host.texts()).toEqual(['a new moon', 'star'])
        expect(search.total).toBe(1)
        host.beforeWrite = () => { host.chat.message[1].data = 'edited' }
        await search.undo()
        expect(host.texts()).toEqual(['a new moon', 'edited'])
        expect(search.failed).toBe('write')
    })

    it('says so and searches again when nothing could be replaced', async () => {
        const host = new SyntheticHost(chatOf('a', ['moon']))
        await open(host, 'moon', 'replace')
        host.beforeWrite = () => { host.chat.message[0].data = 'moon moon' }
        await search.replace()
        await settle()
        expect([search.failed, search.replaced, search.total]).toEqual(['write', false, 2])
        host.beforeWrite = () => { throw new Error('no space') }
        await search.replace()
        await settle()
        expect([search.failed, search.replaced, host.texts()]).toEqual(['write', false, ['moon moon']])
    })

    it.each<[string, (search: ChatSearch) => void, number[][]]>([
        ['query', search => search.setQuery('star'), [[1, 1], [0, 1]]],
        ['mode', search => search.setMode('search'), []],
    ])('shows no result of a write that ends after the %s changed', async (_, change, found) => {
        const host = new SyntheticHost(chatOf('a', ['moon', 'sun star']))
        await open(host, 'moon', 'replace')
        search.setReplacement('star')
        let release = holdWrite(host)
        const replaced = search.replace()
        change(search)
        await settle()
        release()
        await replaced
        await settle()
        expect([search.replaced, search.writing, search.searching, listed(search)]).toEqual([false, false, false, found])

        host.beforeWrite = () => {}
        search.setMode('replace')
        search.setQuery('s')
        await settle()
        search.toggleMessage(search.message(1)!)
        search.setReplacement('S')
        await search.replace()
        release = holdWrite(host)
        const undone = search.undo()
        change(search)
        await settle()
        release()
        await undone
        await settle()
        expect(host.texts()).toEqual(['star', 'sun star'])
        expect([search.replaced, search.chosen]).toEqual([false, search.total])
    })

    it('searches the chat that was switched to during a write', async () => {
        const host = new SyntheticHost(chatOf('a', ['moon']))
        await open(host, 'moon', 'replace')
        const release = holdWrite(host)
        const replaced = search.replace()
        host.chat = chatOf('b', ['moon moon'])
        host.opening = true
        search.chatSwitched()
        host.opening = false
        host.changed()
        await settle()
        release()
        await replaced
        await settle()
        expect([search.replaced, search.searching, search.total]).toEqual([false, false, 2])
    })

    it('does not replace while a reply is written or the list is not complete', async () => {
        const host = new SyntheticHost(chatOf('a', ['moon']))
        await open(host, 'moon', 'replace')
        host.generating = true
        await search.replace()
        host.generating = false
        search.setQuery('moo')
        await search.replace()
        expect(host.texts()).toEqual(['moon'])
    })

    it('follows changes of the chat with the choices made, but not while a reply is written', async () => {
        const host = new SyntheticHost(chatOf('a', ['moon', 'moon moon']))
        await open(host, 'moon', 'replace')
        search.toggleMatch(1, 1)
        search.select({ index: 1, nth: 0 })
        host.chat.message.unshift(message('sun', 'new'))
        host.changed()
        await settle()
        expect([listed(search), search.chosen, search.current]).toEqual([[[2, 2], [1, 1]], 2, { index: 2, nth: 0 }])

        host.generating = true
        host.chat.message.push(message('moon', 'reply'))
        host.changed()
        await settle()
        expect(search.total).toBe(3)
        host.generating = false
        search.generationEnded()
        await settle()
        expect(search.total).toBe(4)
    })

    it('searches the chat that was switched to, once it can be read', async () => {
        const host = new SyntheticHost(chatOf('a', ['moon']))
        await open(host, 'moon', 'replace')
        await search.replace()
        host.chat = chatOf('b', ['moon moon'])
        host.opening = true
        search.chatSwitched()
        expect(search.total).toBe(0)
        await settle()
        expect([search.replaced, search.searching, search.total]).toEqual([false, true, 0])
        host.opening = false
        host.changed()
        await settle()
        expect([search.searching, search.total]).toEqual([false, 2])
        host.chat = chatOf('c', ['moon'])
        search.chatSwitched()
        expect(search.total).toBe(0)
    })

    it('shows no list for a pattern that is empty or not valid', async () => {
        await open(new SyntheticHost(chatOf('a', ['moon'])))
        search.setOption('regex', true)
        search.setQuery('(')
        expect([search.matcher.kind, search.searching]).toEqual(['invalid', false])
        await settle()
        expect(search.total).toBe(0)
    })

    it('reports a chat that cannot be read', async () => {
        const host = new SyntheticHost(chatOf('a', ['moon']))
        const openReader = host.openReader
        host.openReader = () => ({ ...openReader()!, read: async () => { throw new Error('disk') } })
        await open(host)
        expect([search.failed, search.searching, search.total]).toEqual(['read', false, 0])
    })
})
