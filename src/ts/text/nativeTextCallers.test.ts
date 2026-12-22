import { get } from 'svelte/store'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import {
    bootChatInteractionApp, interactionCharacterId as characterId, interactionConversationId as conversationId,
} from '../../lib/ChatScreens/chatInteractionApp.testSupport'
import type { customscript } from '../storage/database.svelte'

type Request = Record<string, any>

// `answer` replaces what the app core answers from the stored records.
const app = vi.hoisted(() => ({
    native: false,
    answer: null as ((command: string, request: Record<string, any>, answered: () => Promise<any>) => unknown) | null,
    serve: async (_command: string, _request: Record<string, any>): Promise<any> => {},
}))
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() => ({ runtime: app.native ? 'tauri' : 'web', os: 'windows' })))
vi.mock('@tauri-apps/api/core', async (original) => ({
    ...await original<typeof import('@tauri-apps/api/core')>(),
    invoke: async (command: string, args: { request: Request }) => {
        if (command !== 'text_cbs' && command !== 'text_scripts') return
        const answered = () => app.serve(command, args.request)
        return app.answer ? app.answer(command, args.request, answered) : answered()
    },
}))

const modes = ['windowed', 'complete'] as const
const inject: customscript[] = [
    { type: 'editprocess', comment: '', in: 'WRITE:', out: 'STORED:{{getvar::counter}}:', flag: 'g', ableFlag: true },
    { type: 'editprocess', comment: '', in: 'STORED:', out: '@@inject', flag: 'g', ableFlag: true },
]
let current: Awaited<ReturnType<typeof bootChatInteractionApp>> | undefined
let lease: { release(): void } | null = null

async function boot(mode: typeof modes[number], customscript: customscript[] = []) {
    const booted = current = await bootChatInteractionApp({ messageCount: 40, customscript })
    if (mode === 'complete') lease = await booted.runtime.acquireCompleteConversation('native-text')
    expect(booted.runtime.getSelectedConversationMode()).toBe(mode)
    const { answerTextCommand } = await import('./textCore.testSupport')
    app.serve = (command, request) => answerTextCommand(command, request, booted.database.getDatabase(), booted.runtime.store)
    app.native = true
    return {
        ...booted,
        emotions: () => get(booted.stores.CharEmotion)[characterId]?.map(([name, image]) => [name, image]),
        async stored(index: number) {
            await booted.runtime.flushPendingData('native-text')
            const { value } = (await booted.raw.readConversation(characterId, conversationId))!
            return { message: value.message[index], scriptstate: value.scriptstate }
        },
    }
}

beforeEach(() => {
    app.native = false
    app.answer = null
})
afterEach(() => {
    app.native = false
    lease?.release()
    lease = null
    current?.restore()
    current = undefined
    vi.restoreAllMocks()
})

it.each(modes)('writes the variables of a plugin parse in order before its scripts read them (%s)', async (mode) => {
    const h = await boot(mode, inject)
    const { parseRisuChat } = await import('../plugins/parseRisuChat')
    const increment = '{{setvar::counter::{{calc::{{getvar::counter}}+1}}}}{{getvar::counter}}'
    expect(await Promise.all([
        parseRisuChat('{{setvar::counter::0}}' + increment, { runVar: true }),
        parseRisuChat(increment, { runVar: true }),
        parseRisuChat('{{getvar::counter}}'),
    ])).toEqual(['1', '2', '2'])

    app.answer = async (command, _request, answered) => ({ ...await answered(), ...command === 'text_scripts' && { emotions: [['happy', 'happy.png']] } })
    expect(await parseRisuChat(increment + ' WRITE:note', { runVar: true, processRegex: true, messageIndex: 3 })).toBe('3 3:note')
    expect(h.emotions()).toEqual([['happy', 'happy.png']])
    const { message, scriptstate } = await h.stored(3)
    expect(message).toMatchObject({ chatId: 'interaction-3', role: 'char', data: '3 STORED:3:note' })
    expect(scriptstate).toEqual({ $counter: '3' })
    expect((await h.stored(4)).message.data).toBe('Synthetic interaction row 4')
}, 180_000)

it('rejects a plugin parse whose conversation left the store without writing', async () => {
    const h = await boot('windowed')
    const { parseRisuChat } = await import('../plugins/parseRisuChat')
    app.answer = () => { throw { code: 'missing', name: null } }
    await expect(parseRisuChat('{{setvar::counter::1}}', { runVar: true })).rejects.toMatchObject({ name: 'PluginParserTargetChangedError' })
    app.answer = null
    expect(await parseRisuChat('{{getvar::counter}}')).toBe('null')
    expect((await h.stored(0)).scriptstate ?? {}).toEqual({})
}, 180_000)

it.each(modes)('keeps the edit and the emotion of the scripts a summary message runs through (%s)', async (mode) => {
    const h = await boot(mode, inject)
    const { processRegexScript } = await import('../../lib/Others/HypaV3Modal/utils')
    app.answer = async (command, _request, answered) => ({ ...await answered(), ...command === 'text_scripts' && { emotions: [['calm', 'calm.png']] } })
    const row = { role: 'user' as const, data: '{{role}} WRITE:summary', chatId: 'interaction-6' }
    expect(await processRegexScript(row, 6)).toEqual({ ...row, data: 'user null:summary' })
    expect(h.emotions()).toEqual([['calm', 'calm.png']])
    expect((await h.stored(6)).message).toMatchObject({ chatId: 'interaction-6', data: 'user STORED:null:summary' })
    // A message outside the conversation has no row to edit.
    expect(await processRegexScript({ role: 'char', data: 'plain' })).toEqual({ role: 'char', data: 'plain' })
}, 180_000)
