import { describe, expect, it, onTestFinished, vi } from 'vitest'

// Startup store effects normally run after a database has loaded.
vi.mock('src/ts/parser/parser.svelte', async () => (await import('src/ts/parser/parser.testSupport')).parserStubModule())

import { mount, tick, unmount } from 'svelte'
import { language } from 'src/lang'
import { selectedCharID } from 'src/ts/stores.svelte'
import { getDatabase, setDatabaseLite, type Database } from 'src/ts/storage/database.svelte'
import HypaV3RatioEstimate from './HypaV3RatioEstimate.svelte'

function button(label: string) {
    return [...document.querySelectorAll('button')].find((node) => node.textContent.trim() === label)!
}

describe('the largest HypaV3 memory ratio', () => {
    const { hypaV3Settings } = language
    const ratio = () => [...document.querySelectorAll('span')]
        .find((node) => node.textContent.trim() === hypaV3Settings.maxMemoryTokensRatioLabel)
        ?.parentElement!.querySelector<HTMLInputElement>('input[disabled]')!.value
    const settled = (value: string) => vi.waitFor(() => expect(ratio()).toBe(value), { timeout: 10_000 })

    function openMemorySettings(selected: number) {
        const owner = (chaId: string, messages: string[]) => ({
            type: 'character', chaId, name: chaId, desc: '', firstMessage: '', emotionImages: [], chatPage: 0,
            chats: [{ id: `${chaId}-chat`, fmIndex: -1, message: messages.map((data) => ({ role: 'user', data })) }],
        })
        setDatabaseLite({
            hypaV3: true,
            hypaV3PresetId: 0,
            hypaV3Presets: [4, 1].map((queryChatCount) => ({ name: `Keeps ${queryChatCount}`, settings: { queryChatCount } })),
            characters: [owner('short', []), owner('long', ['a', 'b', 'c', 'd'])],
            aiModel: 'reverse_proxy',
            customTokenizer: 'o200k_base',
            maxContext: 1000,
            maxResponse: 100,
            loreBookToken: 0,
            promptTemplate: [{ type: 'description' }],
            promptSettings: { trimStartNewChat: true },
        } as unknown as Database)
        selectedCharID.set(selected)
        const settings = mount(HypaV3RatioEstimate, { target: document.body })
        onTestFinished(async () => {
            await unmount(settings)
            selectedCharID.set(-1)
        })
        return getDatabase()
    }

    it('shows the ratio with what the rest of the context holds', async () => {
        const db = openMemorySettings(0)
        // 50 spare tokens, 3 for each empty message and a response for each of the 3 missing ones.
        await settled('0.64')
        button(hypaV3Settings.overheadBreakdownLabel).click()
        await tick()
        const shown = document.body.textContent
        expect(shown).toContain(`${hypaV3Settings.overheadItems.recentChats} 303 (30.3%)`)
        expect(shown).toContain(`${hypaV3Settings.overheadTotalLabel} 356 (35.6%)`)
        expect(shown).not.toContain(hypaV3Settings.overheadItems.lorebook)

        db.maxResponse = 200
        await tick()
        expect(ratio()).toBe('0.64')
        await settled('0.34')
    })

    it('shows no ratio of the character or preset that was open before', async () => {
        const db = openMemorySettings(0)
        await settled('0.64')
        selectedCharID.set(1)
        await tick()
        expect(ratio()).toBe('')
        await settled('0.93')

        db.hypaV3PresetId = 1
        await tick()
        expect(ratio()).toBe('')
        await settled('0.94')
    })

    it('asks for a character when none is open', async () => {
        openMemorySettings(-1)
        await tick()
        expect(document.body.textContent).toContain(hypaV3Settings.maxMemoryTokensRatioNoCharacter)
        expect(ratio()).toBeUndefined()
    })
})
