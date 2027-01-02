// @vitest-environment happy-dom

import { afterEach, describe, expect, it, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'

const native = vi.hoisted(() => ({ enabled: false, invoke: vi.fn() }))
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule(() => ({
    runtime: native.enabled ? 'tauri' : 'web', os: 'windows',
})))
vi.mock('@tauri-apps/api/core', async importOriginal => ({
    ...await importOriginal<typeof import('@tauri-apps/api/core')>(), invoke: native.invoke,
}))

import { language } from 'src/lang'
import { getDeviceSettings, reloadDeviceSettings, updateDeviceSettings } from 'src/ts/storage/deviceSettings'
import RisuNestPerformanceSettings from './RisuNestPerformanceSettings.svelte'

const strings = language.risuNest.perf

describe('RisuNestPerformanceSettings', () => {
    let mounted: ReturnType<typeof mount> | undefined

    afterEach(async () => {
        if (mounted) await unmount(mounted)
        mounted = undefined
        document.body.replaceChildren()
        native.enabled = false
        native.invoke.mockReset()
        localStorage.clear()
        reloadDeviceSettings()
        vi.restoreAllMocks()
        vi.clearAllMocks()
    })

    it('exposes the selected profile as a pressed button and updates it on activation', async () => {
        const target = document.createElement('div')
        document.body.append(target)
        mounted = mount(RisuNestPerformanceSettings, { target })
        await tick()

        const group = target.querySelector(`[role="group"][aria-label="${strings.profile}"]`)
        const standard = [...target.querySelectorAll<HTMLButtonElement>('button')].find((button) => button.textContent === strings.profileNormal)
        const lowSpec = [...target.querySelectorAll<HTMLButtonElement>('button')].find((button) => button.textContent === strings.profileLowSpec)
        expect(group).not.toBeNull()
        expect(standard?.getAttribute('aria-pressed')).toBe('true')
        expect(lowSpec?.getAttribute('aria-pressed')).toBe('false')
        expect(localStorage.getItem('risuNestDeviceSettings')).toBeNull()
        expect(target.querySelector('select')).toBeNull()
        expect(native.invoke).not.toHaveBeenCalled()

        lowSpec?.click()
        await tick()

        expect(standard?.getAttribute('aria-pressed')).toBe('false')
        expect(lowSpec?.getAttribute('aria-pressed')).toBe('true')
        expect(getDeviceSettings().performanceProfile).toBe('low-spec')
    })

    it('offers sending only the current chat to plugins as unchecked and stores turning it on', async () => {
        const target = document.createElement('div')
        document.body.append(target)
        mounted = mount(RisuNestPerformanceSettings, { target })
        await tick()

        const toggle = [...target.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')].find((input) =>
            input.getAttribute('aria-label') === strings.pluginOutputCurrentChatOnly
                || input.closest('label')?.textContent?.includes(strings.pluginOutputCurrentChatOnly))
        expect(toggle?.checked).toBe(false)
        expect(target.textContent).toContain(strings.pluginOutputCurrentChatOnlyHelp)

        toggle!.click()
        await tick()

        expect(getDeviceSettings().pluginOutputCurrentChatOnly).toBe(true)
    })

    it('shows the loading limit only while the history limit is on and stores the toggle', async () => {
        const target = document.createElement('div')
        document.body.append(target)
        mounted = mount(RisuNestPerformanceSettings, { target })
        await tick()

        const toggle = target.querySelector<HTMLInputElement>(`input[type="checkbox"][aria-label="${strings.historyLimit}"]`)
            ?? [...target.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')].find((input) =>
                input.closest('label')?.textContent?.includes(strings.historyLimit))
        expect(toggle).toBeTruthy()
        expect(target.querySelector('input[type="number"]')).toBeNull()

        toggle!.click()
        await tick()

        expect(getDeviceSettings().generationHistoryLimitEnabled).toBe(true)
        const number = target.querySelector<HTMLInputElement>(`input[type="number"][aria-label="${strings.historyLimitMultiplier}"]`)
        expect(number?.value).toBe('2')

        toggle!.click()
        await tick()

        expect(getDeviceSettings().generationHistoryLimitEnabled).toBe(false)
        expect(target.querySelector('input[type="number"]')).toBeNull()
    })

    it('stores a loading limit below one as one and restores the stored value for invalid input', async () => {
        updateDeviceSettings({ generationHistoryLimitEnabled: true })
        const target = document.createElement('div')
        document.body.append(target)
        mounted = mount(RisuNestPerformanceSettings, { target })
        await tick()

        const number = target.querySelector<HTMLInputElement>(`input[type="number"][aria-label="${strings.historyLimitMultiplier}"]`)!
        number.value = '0.5'
        number.dispatchEvent(new Event('input', { bubbles: true }))
        number.dispatchEvent(new Event('change', { bubbles: true }))
        await tick()

        expect(getDeviceSettings().generationHistoryLimitMultiplier).toBe(1)
        expect(number.value).toBe('1')

        number.value = '3.5'
        number.dispatchEvent(new Event('input', { bubbles: true }))
        number.dispatchEvent(new Event('change', { bubbles: true }))
        await tick()
        expect(getDeviceSettings().generationHistoryLimitMultiplier).toBe(3.5)

        number.value = ''
        number.dispatchEvent(new Event('input', { bubbles: true }))
        number.dispatchEvent(new Event('change', { bubbles: true }))
        await tick()
        expect(getDeviceSettings().generationHistoryLimitMultiplier).toBe(3.5)
        expect(number.value).toBe('3.5')
    })

    const stats = { defaultMiB: 1024, limitMiB: 1024, usedBytes: 12.5 * 1024 ** 2, active: 2, idle: 3 }

    async function openLuaSettings() {
        native.enabled = true
        native.invoke.mockResolvedValue(stats)
        const target = document.body.appendChild(document.createElement('div'))
        mounted = mount(RisuNestPerformanceSettings, { target })
        await vi.waitFor(() => expect(target.textContent).toContain('12.5 MiB / 1 GiB'))
        const select = target.querySelector<HTMLSelectElement>(`select[aria-label="${strings.luaMemory}"]`)!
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
        await vi.waitFor(() => expect(getDeviceSettings().luaMemoryLimitMiB).toBe(512))
        expect(native.invoke).toHaveBeenCalledWith('native_lua_memory', { limitMiB: 512 })
        expect(target.textContent).toContain('12.5 MiB / 512 MiB')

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
        await vi.waitFor(() => expect(getDeviceSettings().luaMemoryLimitMiB).toBe(768))
        expect(native.invoke).toHaveBeenCalledWith('native_lua_memory', { limitMiB: 768 })
        expect(reloadDeviceSettings().luaMemoryLimitMiB).toBe(768)
        await choose('0')
        await vi.waitFor(() => expect(getDeviceSettings().luaMemoryLimitMiB).toBe(0))
        expect(native.invoke).toHaveBeenCalledWith('native_lua_memory', { limitMiB: 0 })
    })

    it('clears idle engines using the reported counts and keeps the old limit on failure', async () => {
        const { target, select, choose } = await openLuaSettings()
        expect(target.textContent).toContain(strings.luaEngines.replace('{active}', '2').replace('{idle}', '3'))
        const clear = [...target.querySelectorAll('button')].find(button => button.textContent?.trim() === strings.luaClearIdle)!
        native.invoke.mockResolvedValueOnce({ ...stats, idle: 0, usedBytes: 6 * 1024 ** 2 })
        clear.click()
        await vi.waitFor(() => expect(target.textContent).toContain('6.0 MiB / 1 GiB'))
        expect(native.invoke).toHaveBeenCalledWith('native_lua_memory', { clearIdle: true })
        expect(clear.disabled).toBe(true)
        native.invoke.mockRejectedValueOnce(new Error('unavailable'))
        await choose('4096')
        await vi.waitFor(() => expect(target.querySelector('[role=alert]')?.textContent).toContain(strings.luaMemoryFailed))
        expect(select.value).toBe('0')
        expect(getDeviceSettings().luaMemoryLimitMiB).toBe(0)
    })

    it('restores the previous native limit if the device write fails', async () => {
        const { target, select, choose } = await openLuaSettings()
        vi.spyOn(localStorage, 'setItem').mockImplementationOnce(() => { throw new Error('disk full') })
        await choose('2048')
        await vi.waitFor(() => expect(target.querySelector('[role=alert]')?.textContent).toContain(strings.luaMemoryFailed))
        expect(native.invoke).toHaveBeenCalledWith('native_lua_memory', { limitMiB: 2048 })
        expect(native.invoke).toHaveBeenLastCalledWith('native_lua_memory', { limitMiB: 0 })
        expect(select.value).toBe('0')
        expect(reloadDeviceSettings().luaMemoryLimitMiB).toBe(0)
        native.invoke.mockResolvedValueOnce({ ...stats, limitMiB: 2048 })
        const retry = [...target.querySelectorAll('button')].find(button => button.textContent?.trim() === language.retry)!
        retry.click()
        await vi.waitFor(() => expect(select.value).toBe('2048'))
        expect(reloadDeviceSettings().luaMemoryLimitMiB).toBe(2048)
    })
})
