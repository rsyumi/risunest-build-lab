import { isTauri } from '../platform'
import { applyLuaMemoryLimit, pendingLuaMemoryChanges } from '../nativeLuaMemory'
import { getDeviceMarkers, reloadDeviceMarkers } from './deviceMarkers'
import { reloadDeviceSettings } from './deviceSettings'
import { reloadAppUpdateSettings } from '../update/settings'

export async function flushDeviceStateBeforeRestore(): Promise<void> {
    if (isTauri) await pendingLuaMemoryChanges()
    await getDeviceMarkers().flush()
}

export async function refreshDeviceStateAfterRestore(): Promise<void> {
    await reloadDeviceMarkers()
    const settings = reloadDeviceSettings()
    reloadAppUpdateSettings()
    const { applyHubSelection } = await import('../characterCards')
    applyHubSelection(getDeviceMarkers())
    if (isTauri) {
        await applyLuaMemoryLimit(settings.luaMemoryLimitMiB)
        const { setNativeLogFileEnabled } = await import('../nativeLog')
        await setNativeLogFileEnabled(settings.nativeFileLogEnabled)
    }
}
