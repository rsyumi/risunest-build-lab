import { beforeEach, expect, test, vi } from 'vitest'

const commit = vi.hoisted(() => vi.fn<() => Promise<number | null>>())
const alertError = vi.hoisted(() => vi.fn())
vi.mock('src/ts/storage/persistentDataRuntime.svelte', () => ({ commitPreparedUnitIntent: commit }))
vi.mock('src/ts/alert', () => ({ alertError }))

import { doingChat } from 'src/ts/process/generationState'
import { foldAfterReply, hasPendingFolds, isFolded } from './chatFolderFolds.svelte'

const folder = { id: 'folder', name: 'Folder', folded: false }

beforeEach(() => {
    doingChat.set(true)
    commit.mockReset()
    alertError.mockReset()
})

test('keeps a folder as it was left when another reply begins before it is stored', async () => {
    foldAfterReply('character', 'folder', true)
    commit.mockImplementationOnce(async () => {
        doingChat.set(true)
        throw new Error('closed to edits')
    }).mockResolvedValue(2)
    doingChat.set(false)
    await vi.waitFor(() => expect(commit).toHaveBeenCalledOnce())
    await new Promise((resolve) => setTimeout(resolve))
    expect(isFolded('character', folder)).toBe(true)
    expect(alertError).not.toHaveBeenCalled()
    doingChat.set(false)
    await vi.waitFor(() => expect(hasPendingFolds('character')).toBe(false))
    expect(commit).toHaveBeenCalledTimes(2)
})

test('stores a folder pressed again while the first press is stored', async () => {
    let finish!: (revision: number) => void
    commit.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve })).mockResolvedValue(3)
    foldAfterReply('character', 'folder', true)
    doingChat.set(false)
    await vi.waitFor(() => expect(commit).toHaveBeenCalledOnce())
    foldAfterReply('character', 'folder', false)
    finish(2)
    await vi.waitFor(() => expect(commit).toHaveBeenCalledTimes(2))
    await vi.waitFor(() => expect(hasPendingFolds('character')).toBe(false))
})

test('reports a folder that cannot be stored and shows it as it is stored', async () => {
    commit.mockRejectedValue(new Error('disk is full'))
    foldAfterReply('character', 'folder', true)
    doingChat.set(false)
    await vi.waitFor(() => expect(alertError).toHaveBeenCalledOnce())
    await vi.waitFor(() => expect(isFolded('character', folder)).toBe(false))
})
