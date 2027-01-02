import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { initializeDeviceMarkers, installDeviceMarkers, type DeviceMarkerStorage } from './deviceMarkers'
import { commitIOSZoomSetting, getDeviceSettings, reloadDeviceSettings, updateDeviceSettings } from './deviceSettings'
import { commitLuaSettings, getLuaSettings, subscribeLuaSettings, takeOverFormerLuaSettings } from './luaSettings'

/** The fields of the record in version 1.8.0, which refuses it with one more or one less. */
const releasedDeviceSettings = {
    schema: 'risunest.device-settings/v1', performanceProfile: 'normal', androidKeepAliveDuringGeneration: true,
    nativeFileLogEnabled: true, generationHistoryLimitEnabled: false, generationHistoryLimitMultiplier: 2, messageSendKey: 'enter',
    sidebarColumns: 1, pluginOutputCurrentChatOnly: false, automaticSnapshotsEnabled: true, snapshotKeepCount: 8,
    personaListView: 'list', androidKeepRunningInBackground: false, iosKeepAliveDuringTasks: true, iosKeepRunningInBackground: false,
    iosLiveActivity: true, iosPreventFocusZoom: false, iosAllowPinchZoom: true,
}

describe('Lua settings of this device', () => {
    const disk = new Map<string, string>()
    const write = vi.fn<(key: string, value: unknown) => Promise<void>>()
    let markers: DeviceMarkerStorage

    const store = (key: string, value: unknown) => { disk.set(key, JSON.stringify(value)) }
    const stored = (key: 'risuNestLuaSettings' | 'risuNestDeviceSettings') => JSON.parse(disk.get(key) ?? 'null')

    /** Reads the device file again, as the next start does. */
    async function start() {
        markers = await initializeDeviceMarkers({
            get: async key => disk.get(key) ?? null,
            readMany: async keys => keys.map(key => disk.get(key) ?? null),
            set: write,
            patch: async () => { throw new Error('Unexpected settings patch') },
        })
        reloadDeviceSettings()
    }

    beforeEach(async () => {
        disk.clear()
        write.mockReset().mockImplementation(async (key, value) => { disk.set(key, value as string) })
        await start()
    })

    afterEach(() => installDeviceMarkers(null))

    it('keeps the limit and the device settings when this version and version 1.8.0 write in turn', async () => {
        await commitLuaSettings({ memoryLimitMiB: 768 })
        updateDeviceSettings({ messageSendKey: 'button' })
        await markers.flush()
        expect(stored('risuNestDeviceSettings')).toEqual({ ...releasedDeviceSettings, messageSendKey: 'button' })

        store('risuNestDeviceSettings', { ...releasedDeviceSettings, messageSendKey: 'button', sidebarColumns: 3 })
        await start()
        expect(getLuaSettings()).toEqual({ memoryLimitMiB: 768 })
        expect(getDeviceSettings()).toMatchObject({ messageSendKey: 'button', sidebarColumns: 3 })
    })

    it('keeps the fields of a later version when it changes its own', async () => {
        store('risuNestLuaSettings', { engine: { name: 'synthetic' }, memoryLimitMiB: 512 })
        await start()
        expect(getLuaSettings()).toEqual({ memoryLimitMiB: 512 })
        await commitLuaSettings({ memoryLimitMiB: 768 })
        expect(stored('risuNestLuaSettings')).toEqual({ engine: { name: 'synthetic' }, memoryLimitMiB: 768 })
    })

    it.each([-1, 255, 8193, 512.5, '512', null])('takes the automatic limit for %j, which it does not store itself', async (memoryLimitMiB) => {
        store('risuNestLuaSettings', { memoryLimitMiB })
        await start()
        expect(getLuaSettings()).toEqual({ memoryLimitMiB: 0 })
        await commitLuaSettings({ memoryLimitMiB: 768 })
        await expect(commitLuaSettings({ memoryLimitMiB: memoryLimitMiB as number })).rejects.toThrow('Invalid Lua memory limit')
        expect(stored('risuNestLuaSettings')).toEqual({ memoryLimitMiB: 768 })
    })

    it('announces a change once it is stored', async () => {
        let finish!: () => void
        write.mockImplementationOnce(async (key, value) => {
            await new Promise<void>(resolve => { finish = resolve })
            disk.set(key, value as string)
        })
        const listener = vi.fn()
        const unsubscribe = subscribeLuaSettings(listener)
        try {
            const change = commitLuaSettings({ memoryLimitMiB: 768 })
            await vi.waitFor(() => expect(finish).toBeDefined())
            expect(getLuaSettings().memoryLimitMiB).toBe(0)
            expect(listener).not.toHaveBeenCalled()
            finish()
            await change
            expect(listener).toHaveBeenCalledExactlyOnceWith({ memoryLimitMiB: 768 })
            write.mockRejectedValueOnce(new Error('synthetic storage failure'))
            await expect(commitLuaSettings({ memoryLimitMiB: 1024 })).rejects.toThrow('synthetic storage failure')
            expect(getLuaSettings().memoryLimitMiB).toBe(768)
            expect(listener).toHaveBeenCalledOnce()
        } finally { unsubscribe() }
    })

    it('changes the limit and a zoom setting at the same time', async () => {
        await Promise.all([commitIOSZoomSetting('iosPreventFocusZoom', true), commitLuaSettings({ memoryLimitMiB: 768 })])
        expect(stored('risuNestLuaSettings')).toEqual({ memoryLimitMiB: 768 })
        expect(stored('risuNestDeviceSettings')).toEqual({ ...releasedDeviceSettings, iosPreventFocusZoom: true })
    })

    describe('from an unreleased version, which kept the limit in the device settings', () => {
        const former = { ...releasedDeviceSettings, messageSendKey: 'button' }

        it.each([0, 1])('takes the limit over and holds it all the while, with an end before write %i', async (written) => {
            store('risuNestDeviceSettings', { ...former, luaMemoryLimitMiB: 768 })
            await start()
            for (let index = 0; index < written; index++) write.mockImplementationOnce(async (key, value) => { disk.set(key, value as string) })
            write.mockRejectedValueOnce(new Error('synthetic end of the app'))
            await expect(takeOverFormerLuaSettings()).rejects.toThrow('synthetic end of the app')
            expect(getLuaSettings()).toEqual({ memoryLimitMiB: 768 })

            await start()
            expect(getLuaSettings()).toEqual({ memoryLimitMiB: 768 })
            await takeOverFormerLuaSettings()
            expect(stored('risuNestLuaSettings')).toEqual({ memoryLimitMiB: 768 })
            expect(stored('risuNestDeviceSettings')).toEqual(former)
        })

        it.each([
            ['an invalid limit becomes automatic', null, 255, { memoryLimitMiB: 0 }],
            ['the limit of the new record stays', { memoryLimitMiB: 1024 }, 768, { memoryLimitMiB: 1024 }],
        ])('%s, and the other device settings stay', async (_name, current, luaMemoryLimitMiB, expected) => {
            store('risuNestDeviceSettings', { ...former, luaMemoryLimitMiB })
            if (current) store('risuNestLuaSettings', current)
            await start()
            expect(getLuaSettings()).toEqual(expected)
            await takeOverFormerLuaSettings()
            expect(getLuaSettings()).toEqual(expected)
            expect(stored('risuNestDeviceSettings')).toEqual(former)
        })

        it('keeps a device setting that changes meanwhile', async () => {
            store('risuNestDeviceSettings', { ...former, luaMemoryLimitMiB: 768 })
            await start()
            const moved = takeOverFormerLuaSettings()
            updateDeviceSettings({ sidebarColumns: 3 })
            await moved
            await markers.flush()
            expect(stored('risuNestDeviceSettings')).toEqual({ ...former, sidebarColumns: 3 })
            expect(stored('risuNestLuaSettings')).toEqual({ memoryLimitMiB: 768 })
        })
    })
})
