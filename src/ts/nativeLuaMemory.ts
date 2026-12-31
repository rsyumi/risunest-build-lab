import { invoke } from '@tauri-apps/api/core'
import { commitLuaMemoryLimit, getDeviceSettings } from './storage/deviceSettings'

export interface LuaMemoryStatus {
    limitMiB: number
    defaultMiB: number
    usedBytes: number
    active: number
    idle: number
}

let pending = Promise.resolve()

export function pendingLuaMemoryChanges(): Promise<void> {
    return pending
}

export async function readLuaMemory(clearIdle = false): Promise<LuaMemoryStatus> {
    await pending
    return invoke('native_lua_memory', clearIdle ? { clearIdle: true } : {})
}

// A settings panel can close and reopen while a change is still being committed.
export function applyLuaMemoryLimit(limitMiB: number, save = false): Promise<LuaMemoryStatus> {
    const change = pending.then(async () => {
        const status = await invoke<LuaMemoryStatus>('native_lua_memory', { limitMiB })
        if (save) {
            try {
                await commitLuaMemoryLimit(limitMiB)
            } catch (error) {
                await invoke('native_lua_memory', { limitMiB: getDeviceSettings().luaMemoryLimitMiB })
                throw error
            }
        }
        return status
    })
    pending = change.then(() => undefined, () => undefined)
    return change
}
