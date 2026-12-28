vi.mock('src/ts/parser/parser.svelte', async () => (await import('src/ts/parser/parser.testSupport')).parserStubModule())
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { flushSync, mount, unmount } from 'svelte'
import { language } from 'src/lang'
import { reportLeftFollowUps, leftFollowUps } from 'src/ts/process/leftFollowUps'
import { DBState, selectedCharID } from 'src/ts/stores.svelte'
import type { character } from 'src/ts/storage/database.svelte'
import LeftFollowUpsNotice from './LeftFollowUpsNotice.svelte'

let component: ReturnType<typeof mount>
beforeEach(() => {
    vi.useFakeTimers()
    DBState.db.characters = [{ chaId: 'character', chatPage: 0, chats: [{ id: 'left' }, { id: 'other' }] }] as character[]
    selectedCharID.set(0)
    component = mount(LeftFollowUpsNotice, { target: document.body })
    flushSync()
})
afterEach(async () => {
    await unmount(component)
    leftFollowUps.set(null)
    selectedCharID.set(-1)
    DBState.db.characters = []
    document.body.replaceChildren()
    vi.useRealTimers()
})
const notice = () => document.querySelector('[data-left-follow-ups]')
const paragraphs = () => [...notice()!.querySelectorAll('p')].map(entry => entry.textContent)
const report = () => {
    reportLeftFollowUps({ characterId: 'character', conversationId: 'left', name: 'Synthetic card · Synthetic chat' }, new Set(['multisend', 'image', 'continue']))
    flushSync()
}

it('names the work with the names of the settings, and the chat only while another one is open', () => {
    const text = language.risuNest.leftFollowUps.notice
        .replace('{0}', [language.risuNest.leftFollowUps.autoContinue, language.imageGeneration, '/multisend'].join(', '))
    report()
    expect(notice()?.getAttribute('role')).toBe('status')
    expect(paragraphs()).toEqual([text])
    DBState.db.characters[0].chatPage = 1
    flushSync()
    expect(paragraphs()).toEqual(['Synthetic card · Synthetic chat', text])
    DBState.db.characters[0].chatPage = 0
    selectedCharID.set(-1)
    flushSync()
    expect(paragraphs()).toHaveLength(2)
})

it('goes by itself and with its button', async () => {
    report()
    await vi.advanceTimersByTimeAsync(5_000)
    expect(notice()).not.toBeNull()
    await vi.advanceTimersByTimeAsync(10_000)
    flushSync()
    expect(notice()).toBeNull()
    report()
    notice()!.querySelector<HTMLButtonElement>(`button[aria-label="${language.close}"]`)!.click()
    flushSync()
    expect(notice()).toBeNull()
})

it('review-probe is still there when the person returns to a hidden app', async () => {
    const hidden = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden')
    document.dispatchEvent(new Event('visibilitychange'))
    report()
    await vi.advanceTimersByTimeAsync(60_000)
    hidden.mockReturnValue('visible')
    document.dispatchEvent(new Event('visibilitychange'))
    flushSync()
    hidden.mockRestore()
    expect(notice()).not.toBeNull()
})
