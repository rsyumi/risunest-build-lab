// @vitest-environment happy-dom
import { afterEach, describe, expect, it, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'

const native = vi.hoisted(() => ({ invoke: vi.fn() }))
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule(() => ({ runtime: 'tauri', os: 'windows' })))
vi.mock('@tauri-apps/api/core', async importOriginal => ({
    ...await importOriginal<typeof import('@tauri-apps/api/core')>(), invoke: native.invoke,
}))
import { language } from 'src/lang'
import { getDeviceSettings, reloadDeviceSettings, updateDeviceSettings } from 'src/ts/storage/deviceSettings'
import * as released from 'src/ts/storage/r2MainDeviceSettings'
import { createLocalDeviceMarkers } from 'src/ts/storage/deviceMarkers'
import { applyLuaMemoryLimit, readLuaMemory } from 'src/ts/nativeLuaMemory'
import RisuNestLuaMemory from './RisuNestLuaMemory.svelte'

const strings = language.risuNest.perf
const stats = { defaultMiB: 1024, limitMiB: 1024, usedBytes: 12.5 * 1024 ** 2, active: 0, idle: 3 }
let mounted: ReturnType<typeof mount> | undefined
async function open() {
    const target = document.body.appendChild(document.createElement('div'))
    mounted = mount(RisuNestLuaMemory, { target })
    await vi.waitFor(() => expect(target.textContent).toContain('MiB /'))
    const select = target.querySelector<HTMLSelectElement>('select')!
    const choose = async (value: string) => { select.value = value; select.dispatchEvent(new Event('change', { bubbles: true })); await tick() }
    return { target, select, choose }
}

describe('r2 Lua memory setting', () => {
    afterEach(async () => {
        if (mounted) await unmount(mounted)
        mounted = undefined
        document.body.replaceChildren()
        native.invoke.mockReset()
        localStorage.clear()
        reloadDeviceSettings()
        vi.useRealTimers()
        vi.restoreAllMocks()
    })

    it('A: the released version reads a record with the new field', () => {
        updateDeviceSettings({ performanceProfile: 'low-spec', nativeFileLogEnabled: false, snapshotKeepCount: 2, sidebarColumns: 3 })
        const stored = JSON.parse(localStorage.getItem('risuNestDeviceSettings')!)
        const read = released.loadDeviceSettings(createLocalDeviceMarkers(localStorage))
        console.log('R2 A stored', JSON.stringify(stored))
        console.log('R2 A released reads', JSON.stringify(read))
        const { luaMemoryLimitMiB: _, ...without } = stored
        localStorage.setItem('risuNestDeviceSettings', JSON.stringify(without))
        console.log('R2 A released reads it without the field', JSON.stringify(released.reloadDeviceSettings()))
    })

    it('B: leaving the page during a change, and two quick changes', async () => {
        const order: unknown[] = []
        let release: (() => void) | undefined
        let limit = 1024
        native.invoke.mockImplementation(async (_name: string, args: { limitMiB?: number }) => {
            order.push(args)
            if (args.limitMiB !== undefined) {
                if (args.limitMiB === 512) await new Promise<void>((resolve) => { release = resolve })
                limit = args.limitMiB || 1024
            }
            return { ...stats, limitMiB: limit }
        })
        const first = await open()
        await first.choose('512')
        await vi.waitFor(() => expect(release).toBeTruthy())
        await unmount(mounted!)
        mounted = undefined
        const second = applyLuaMemoryLimit(2048, true)
        const reading = readLuaMemory()
        release!()
        await second
        console.log('R2 B', JSON.stringify(order), 'stored', getDeviceSettings().luaMemoryLimitMiB, 'read', (await reading).limitMiB,
            'disk', JSON.parse(localStorage.getItem('risuNestDeviceSettings')!).luaMemoryLimitMiB)
        expect(getDeviceSettings().luaMemoryLimitMiB).toBe(2048)
        expect(limit).toBe(2048)
    })

    it('C: the poll while hidden, after a failure and after leaving', async () => {
        vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] })
        native.invoke.mockResolvedValue(stats)
        const { target } = await open()
        const calls = () => native.invoke.mock.calls.length
        const start = calls()
        await vi.advanceTimersByTimeAsync(9000)
        const visible = calls() - start
        const hidden = vi.spyOn(document, 'hidden', 'get').mockReturnValue(true)
        const beforeHidden = calls()
        await vi.advanceTimersByTimeAsync(9000)
        const whileHidden = calls() - beforeHidden
        hidden.mockReturnValue(false)
        native.invoke.mockRejectedValueOnce(new Error('synthetic'))
        await vi.advanceTimersByTimeAsync(3000)
        await tick()
        const alert = target.querySelector('[role=alert]')?.textContent
        const afterFailure = calls()
        await vi.advanceTimersByTimeAsync(9000)
        const pollsAfterFailure = calls() - afterFailure
        await unmount(mounted!)
        mounted = undefined
        const left = calls()
        await vi.advanceTimersByTimeAsync(9000)
        console.log('R2 C visible', visible, 'hidden', whileHidden, 'alert', alert, 'after a failure', pollsAfterFailure, 'after leaving', calls() - left)
    })

    it('D: the select after a custom value that is already stored, and equal to a preset', async () => {
        native.invoke.mockImplementation(async (_name: string, args: { limitMiB?: number }) => ({ ...stats, limitMiB: args.limitMiB || 1024 }))
        const { target, select, choose } = await open()
        await choose('512')
        await vi.waitFor(() => expect(getDeviceSettings().luaMemoryLimitMiB).toBe(512))
        await choose('custom')
        const input = () => target.querySelector<HTMLInputElement>('input[type=number]')!
        console.log('R2 D custom starts at', input().value)
        target.querySelector<HTMLButtonElement>('button[type=submit]')!.click()
        await tick(); await new Promise((resolve) => setTimeout(resolve, 20))
        console.log('R2 D after applying the stored value again: select', select.value)
        for (const value of ['', '1e3', '300.5', '99999', '-1']) {
            input().value = value
            input().dispatchEvent(new Event('input', { bubbles: true }))
            input().dispatchEvent(new Event('change', { bubbles: true }))
            await tick()
            console.log('R2 D typed', JSON.stringify(value), 'field', input().value, 'apply disabled', target.querySelector<HTMLButtonElement>('button[type=submit]')!.disabled)
        }
        await choose('0')
        await vi.waitFor(() => expect(getDeviceSettings().luaMemoryLimitMiB).toBe(0))
        console.log('R2 D automatic: select', select.value, 'text', target.textContent?.replace(/\s+/g, ' '))
    })

    it('E: the native value and the shown value when the rollback fails too', async () => {
        native.invoke.mockResolvedValue(stats)
        const { target, select, choose } = await open()
        vi.spyOn(localStorage, 'setItem').mockImplementationOnce(() => { throw new Error('disk full') })
        native.invoke.mockResolvedValueOnce({ ...stats, limitMiB: 256 }).mockRejectedValueOnce(new Error('rollback'))
        await choose('256')
        await vi.waitFor(() => expect(target.querySelector('[role=alert]')).toBeTruthy())
        console.log('R2 E select', select.value, 'stored', getDeviceSettings().luaMemoryLimitMiB, 'text', target.textContent?.replace(/\s+/g, ' '))
    })
})
