// @vitest-environment happy-dom

import { afterEach, describe, expect, it, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'

const native = vi.hoisted(() => ({ invoke: vi.fn() }))
vi.mock('@tauri-apps/api/core', async importOriginal => ({
    ...await importOriginal<typeof import('@tauri-apps/api/core')>(), invoke: native.invoke,
}))

import { language } from 'src/lang'
import { getLuaSettings } from 'src/ts/storage/luaSettings'
import RisuNestLuaSettings from './RisuNestLuaSettings.svelte'

const strings = language.risuNest.lua
const stored = () => JSON.parse(localStorage.getItem('risuNestLuaSettings') ?? 'null')

describe('RisuNestLuaSettings', () => {
    let mounted: ReturnType<typeof mount> | undefined

    afterEach(async () => {
        if (mounted) await unmount(mounted)
        mounted = undefined
        document.body.replaceChildren()
        vi.restoreAllMocks()
        native.invoke.mockReset()
        localStorage.clear()
    })

    const stats = { defaultMiB: 1024, limitMiB: 1024, usedBytes: 12.5 * 1024 ** 2, active: 2, idle: 3 }

    async function openLuaSettings() {
        native.invoke.mockResolvedValue(stats)
        const target = document.body.appendChild(document.createElement('div'))
        mounted = mount(RisuNestLuaSettings, { target })
        await vi.waitFor(() => expect(target.textContent).toContain('12.5 MiB / 1 GiB'))
        const select = target.querySelector<HTMLSelectElement>(`select[aria-label="${strings.memory}"]`)!
        const choose = async (value: string) => {
            select.value = value
            select.dispatchEvent(new Event('change', { bubbles: true }))
            await tick()
        }
        return { target, select, choose }
    }

    it('applies a preset, a custom value and the platform default on this device', async () => {
        const { target, select, choose } = await openLuaSettings()
        expect(select.selectedOptions[0].textContent).toContain('1 GiB')
        native.invoke.mockResolvedValueOnce({ ...stats, limitMiB: 512 })
        await choose('512')
        await vi.waitFor(() => expect(target.textContent).toContain('12.5 MiB / 512 MiB'))
        expect(native.invoke).toHaveBeenCalledWith('native_lua_memory', { limitMiB: 512 })
        expect(getLuaSettings().memoryLimitMiB).toBe(512)

        await choose('custom')
        const input = target.querySelector<HTMLInputElement>('input[type=number]')!
        const apply = target.querySelector<HTMLButtonElement>('button[type=submit]')!
        input.value = '255'
        input.dispatchEvent(new Event('input', { bubbles: true }))
        await tick()
        expect(apply.disabled).toBe(true)
        input.value = '768'
        input.dispatchEvent(new Event('input', { bubbles: true }))
        native.invoke.mockResolvedValueOnce({ ...stats, limitMiB: 768 })
        await tick()
        apply.click()
        await vi.waitFor(() => expect(target.textContent).toContain('12.5 MiB / 768 MiB'))
        expect(native.invoke).toHaveBeenCalledWith('native_lua_memory', { limitMiB: 768 })
        expect(stored()).toEqual({ memoryLimitMiB: 768 })
        await choose('0')
        await vi.waitFor(() => expect(getLuaSettings().memoryLimitMiB).toBe(0))
        expect(native.invoke).toHaveBeenCalledWith('native_lua_memory', { limitMiB: 0 })
    })

    it('clears idle engines using the reported counts and keeps the old limit on failure', async () => {
        const { target, select, choose } = await openLuaSettings()
        expect(target.textContent).toContain(strings.engines.replace('{active}', '2').replace('{idle}', '3'))
        const clear = [...target.querySelectorAll('button')].find(button => button.textContent?.trim() === strings.clearIdle)!
        native.invoke.mockResolvedValueOnce({ ...stats, idle: 0, usedBytes: 6 * 1024 ** 2 })
        clear.click()
        await vi.waitFor(() => expect(target.textContent).toContain('6.0 MiB / 1 GiB'))
        expect(native.invoke).toHaveBeenCalledWith('native_lua_memory', { clearIdle: true })
        expect(clear.disabled).toBe(true)
        native.invoke.mockRejectedValueOnce(new Error('unavailable'))
        await choose('4096')
        await vi.waitFor(() => expect(target.querySelector('[data-lua-limit] [role=alert]')?.textContent).toContain(strings.memoryFailed))
        expect(select.value).toBe('0')
        expect(getLuaSettings().memoryLimitMiB).toBe(0)
    })

    it('reports a failed reading and a failed clearing beside the usage, and retries each', async () => {
        const { target } = await openLuaSettings()
        await unmount(mounted!)
        native.invoke.mockRejectedValueOnce(new Error('unavailable'))
        mounted = mount(RisuNestLuaSettings, { target })
        const usage = () => target.querySelector('[data-lua-usage]')!
        const button = (label: string) => [...usage().querySelectorAll('button')].find(button => button.textContent?.trim() === label)!
        await vi.waitFor(() => expect(usage().querySelector('[role=alert]')?.textContent).toContain(strings.memoryFailed))
        expect(button(strings.clearIdle).disabled).toBe(true)
        button(language.retry).click()
        await vi.waitFor(() => expect(usage().textContent).toContain('12.5 MiB / 1 GiB'))
        expect(target.querySelector('[role=alert]')).toBeNull()

        native.invoke.mockRejectedValueOnce(new Error('unavailable'))
        button(strings.clearIdle).click()
        await vi.waitFor(() => expect(usage().querySelector('[role=alert]')?.textContent).toContain(strings.memoryFailed))
        native.invoke.mockResolvedValueOnce({ ...stats, idle: 0 })
        button(language.retry).click()
        await vi.waitFor(() => expect(usage().textContent).toContain(strings.engines.replace('{active}', '2').replace('{idle}', '0')))
        expect(target.querySelector('[role=alert]')).toBeNull()
    })

    it('keeps the meter within a limit that was set below the current use', async () => {
        const { target, choose } = await openLuaSettings()
        native.invoke.mockResolvedValueOnce({ ...stats, limitMiB: 256, usedBytes: 300 * 1024 ** 2 })
        await choose('256')
        const meter = target.querySelector('[role=meter]')!
        await vi.waitFor(() => expect(meter.getAttribute('aria-valuetext')).toBe('300.0 MiB / 256 MiB'))
        expect(meter.getAttribute('aria-valuemax')).toBe('256')
        expect(meter.getAttribute('aria-valuenow')).toBe('256')
    })

    it('restores the previous native limit if the device write fails', async () => {
        const { target, select, choose } = await openLuaSettings()
        vi.spyOn(localStorage, 'setItem').mockImplementationOnce(() => { throw new Error('disk full') })
        await choose('2048')
        await vi.waitFor(() => expect(target.querySelector('[data-lua-limit] [role=alert]')?.textContent).toContain(strings.memoryFailed))
        expect(native.invoke).toHaveBeenCalledWith('native_lua_memory', { limitMiB: 2048 })
        expect(native.invoke).toHaveBeenLastCalledWith('native_lua_memory', { limitMiB: 0 })
        expect(select.value).toBe('0')
        expect(stored()).toBeNull()
        native.invoke.mockResolvedValueOnce({ ...stats, limitMiB: 2048 })
        const retry = [...target.querySelectorAll('button')].find(button => button.textContent?.trim() === language.retry)!
        retry.click()
        await vi.waitFor(() => expect(select.value).toBe('2048'))
        expect(stored()).toEqual({ memoryLimitMiB: 2048 })
    })
})
