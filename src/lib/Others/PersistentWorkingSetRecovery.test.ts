// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'
import type { Writable } from 'svelte/store'
import type { CommittedApplyOutcome, PersistentReceiveConflict } from 'src/ts/storage/persistentDataRuntime'

const mocks = vi.hoisted(() => ({ retry: vi.fn(), retryExternal: vi.fn(), resolveConflict: vi.fn() }))
vi.mock('src/ts/storage/sync/external/applicationRecovery', async () => {
    const { writable } = await import('svelte/store')
    return {
        externalApplicationRecovery: writable(null),
        retryExternalApplication: mocks.retryExternal,
    }
})
vi.mock('src/ts/storage/persistentDataRuntime.svelte', async () => {
    const { writable } = await import('svelte/store')
    return {
        persistentWorkingSetRefreshRevision: writable<number | null>(null),
        persistentReceiveConflict: writable<PersistentReceiveConflict | null>(null),
        resolveStoredReceiveConflict: mocks.resolveConflict,
        retryCommittedWorkingSetRefresh: mocks.retry,
    }
})

import { externalApplicationRecovery } from 'src/ts/storage/sync/external/applicationRecovery'
import Recovery from './PersistentWorkingSetRecovery.svelte'
import { persistentReceiveConflict, persistentWorkingSetRefreshRevision } from 'src/ts/storage/persistentDataRuntime.svelte'
import { languageEnglish } from 'src/lang/en'
import { languageKorean } from 'src/lang/ko'

const external = externalApplicationRecovery as Writable<{ jobId: string; confirmationPending: boolean } | null>
const conflict = persistentReceiveConflict as Writable<PersistentReceiveConflict | null>
const held = { id: 'first', kind: 'history-conflict', canDiscard: true, canSaveSeparateCopy: false } satisfies PersistentReceiveConflict
const receive = languageEnglish.risuNest.receiveConflict
const revision = persistentWorkingSetRefreshRevision as Writable<number | null>
const copy = languageEnglish.risuNest.persistentData

describe('committed working-set recovery', () => {
    let mounted: ReturnType<typeof mount> | undefined
    let target: HTMLDivElement

    beforeEach(() => {
        conflict.set(null)
        mocks.resolveConflict.mockReset()
        mocks.retry.mockReset()
        mocks.retryExternal.mockReset()
        external.set(null)
        revision.set(null)
        target = document.createElement('div')
        document.body.append(target)
    })
    afterEach(async () => {
        if (mounted) await unmount(mounted)
        mounted = undefined
        document.body.replaceChildren()
    })
    async function setup(pending: number | null): Promise<void> {
        revision.set(pending)
        mounted = mount(Recovery, { target })
        await tick()
        await tick()
    }

    it('does not open or start recovery when no committed revision needs refresh', async () => {
        await setup(null)
        expect(target.querySelector('[role="dialog"]')).toBeNull()
        expect(mocks.retry).not.toHaveBeenCalled()
    })

    it('explains paused editing without claiming held edits were saved and focuses recovery', async () => {
        await setup(8)
        expect(copy.refreshTitle).toBe('Editing is paused')
        expect(copy.refreshHelp).toBe('Editing is paused. Reload the stored data to continue.')
        expect(languageKorean.risuNest.persistentData.refreshTitle).toBe('편집이 일시 중단되었습니다')
        expect(languageKorean.risuNest.persistentData.refreshHelp).toBe('편집이 일시 중단되었습니다. 계속하려면 저장된 데이터를 다시 불러오세요.')
        expect(target.textContent).toContain(copy.refreshTitle)
        expect(target.textContent).toContain(copy.refreshHelp)
        expect(document.activeElement).toBe(target.querySelector('[role="dialog"]'))
        expect(mocks.retry).not.toHaveBeenCalled()
    })

    it('starts one read-only retry and closes only after the runtime clears its guard', async () => {
        let finish!: (outcome: CommittedApplyOutcome) => void
        mocks.retry.mockImplementation(() => new Promise<CommittedApplyOutcome>((resolve) => { finish = resolve }))
        await setup(8)
        const button = target.querySelector('button')!
        button.click()
        await tick()
        expect(button.disabled).toBe(true)
        button.click()
        expect(mocks.retry).toHaveBeenCalledOnce()
        expect(target.querySelector('[role="dialog"]')).not.toBeNull()
        revision.set(null)
        finish({ kind: 'committed', revision: 8, projection: 'applied' })
        await vi.waitFor(() => expect(target.querySelector('[role="dialog"]')).toBeNull())
        expect(mocks.retry).toHaveBeenCalledOnce()
    })

    it.each(['returned', 'thrown'] as const)('keeps the guard and permits another read after a %s refresh failure', async (failure) => {
        if (failure === 'returned') {
            mocks.retry.mockResolvedValue({ kind: 'committed', revision: 8, projection: 'refresh-required' })
        } else {
            mocks.retry.mockRejectedValue(new Error('read unavailable'))
        }
        await setup(8)
        target.querySelector('button')!.click()
        await vi.waitFor(() => expect(target.querySelector('[role="alert"]')?.textContent).toBe(copy.refreshFailed))
        expect(target.querySelector('[role="dialog"]')).not.toBeNull()
        expect(target.querySelector('button')!.disabled).toBe(false)
        expect(mocks.retry).toHaveBeenCalledOnce()
    })

    it('leaves a replacement at the same revision actionable after a stale retry fails', async () => {
        let reject!: (error: Error) => void
        mocks.retry.mockImplementationOnce(() => new Promise((_, fail) => { reject = fail }))
        conflict.set(held)
        await setup(8)
        const retry = () => Array.from(target.querySelectorAll('button')).find(button => button.textContent?.trim() === languageEnglish.retry)!
        retry().click()
        await tick()
        expect(Array.from(target.querySelectorAll('button')).every(button => button.disabled)).toBe(true)
        conflict.set({ ...held, id: 'second', kind: 'archived-owner' })
        await tick()
        reject(new Error('old retry'))
        await vi.waitFor(() => expect(retry().disabled).toBe(false))
        expect(target.textContent).toContain(receive.archived)
        expect(target.querySelector('[role="alert"]')).toBeNull()
        mocks.retry.mockResolvedValueOnce({ kind: 'committed', revision: 8, projection: 'refresh-required' })
        retry().click()
        await vi.waitFor(() => expect(target.querySelector('[role="alert"]')?.textContent).toBe(receive.failed))
        expect(retry().disabled).toBe(false)
        conflict.set(null)
        await tick()
        expect(target.textContent).toContain(copy.refreshHelp)
        expect(target.querySelector('[role="alert"]')).toBeNull()
        expect(mocks.resolveConflict).not.toHaveBeenCalled()
    })

    it('gives external confirmation exclusive control and drops the prior discard confirmation', async () => {
        conflict.set(held)
        await setup(8)
        const discard = () => Array.from(target.querySelectorAll('button')).find(button => button.textContent?.trim() === receive.discard)!
        discard().click()
        await tick()
        expect(target.textContent).toContain(receive.discardConfirm)
        external.set({ jobId: 'synthetic', confirmationPending: true })
        await tick()
        expect(target.querySelectorAll('[role="dialog"]')).toHaveLength(1)
        expect(target.textContent).toContain(copy.confirmApplicationTitle)
        expect(target.textContent).not.toContain(receive.title)
        external.set(null)
        await tick()
        expect(target.textContent).toContain(receive.title)
        expect(target.textContent).not.toContain(receive.discardConfirm)
        revision.set(null)
        await tick()
        expect(target.querySelector('[role="dialog"]')).toBeNull()
        expect(mocks.resolveConflict).not.toHaveBeenCalled()
    })

    it('distinguishes an unconfirmed operation from a confirmed commit and retries its owner', async () => {
        external.set({ jobId: 'synthetic', confirmationPending: true })
        mocks.retryExternal.mockRejectedValueOnce(new Error('still unknown'))
        await setup(null)
        expect(target.textContent).toContain(copy.confirmApplicationTitle)
        expect(target.textContent).not.toContain(copy.refreshHelp)
        expect(target.querySelector('button')?.textContent?.trim()).toBe(copy.confirmApplication)
        target.querySelector('button')!.click()
        await vi.waitFor(() => expect(target.textContent).toContain(copy.confirmApplicationFailed))
        expect(mocks.retry).not.toHaveBeenCalled()
        expect(mocks.retryExternal).toHaveBeenCalledOnce()
    })

    it('does not carry the failure of an operation that settled as not applied into the next recovery', async () => {
        external.set({ jobId: 'synthetic', confirmationPending: true })
        mocks.retryExternal.mockImplementationOnce(async () => {
            external.set(null)
            throw new Error('stopped before applying')
        })
        await setup(null)
        target.querySelector('button')!.click()
        await vi.waitFor(() => expect(target.querySelector('[role="dialog"]')).toBeNull())
        await tick()
        external.set({ jobId: 'synthetic-next', confirmationPending: true })
        await tick()
        await tick()
        expect(target.querySelector('[role="dialog"]')).not.toBeNull()
        expect(target.querySelector('[role="alert"]')).toBeNull()
    })

    it('keeps plugin-only recovery available after the runtime guard has cleared', async () => {
        external.set({ jobId: 'synthetic', confirmationPending: false })
        mocks.retryExternal.mockImplementation(async () => { external.set(null) })
        await setup(null)
        expect(target.textContent).toContain(copy.refreshTitle)
        target.querySelector('button')!.click()
        await vi.waitFor(() => expect(target.querySelector('[role="dialog"]')).toBeNull())
        expect(mocks.retry).not.toHaveBeenCalled()
        expect(mocks.retryExternal).toHaveBeenCalledOnce()
    })
})
