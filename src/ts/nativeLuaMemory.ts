import { invoke } from '@tauri-apps/api/core'
import { commitLuaSettings, getLuaSettings, takeOverFormerLuaSettings } from './storage/luaSettings'

export interface LuaMemoryStatus {
    limitMiB: number
    defaultMiB: number
    usedBytes: number
    active: number
    idle: number
}

let pending = Promise.resolve()

// A settings panel can close and reopen while a change is still being committed.
function takeTurn<T>(change: () => Promise<T>): Promise<T> {
    const result = pending.then(change)
    pending = result.then(() => undefined, () => undefined)
    return result
}

export function pendingLuaMemoryChanges(): Promise<void> {
    return pending
}

export async function readLuaMemory(clearIdle = false): Promise<LuaMemoryStatus> {
    await pending
    return invoke('native_lua_memory', clearIdle ? { clearIdle: true } : {})
}

const applyStored = () => invoke('native_lua_memory', { limitMiB: getLuaSettings().memoryLimitMiB })

/** Puts the stored limit in force at a start and after a restore, which both go on if that fails. */
export function applyStoredLuaMemoryLimit(): Promise<void> {
    return takeTurn(async () => {
        try {
            await takeOverFormerLuaSettings()
        } catch (error) {
            console.error('Could not move the Lua settings out of the device settings', error)
        }
        try {
            await applyStored()
        } catch (error) {
            console.error('Could not apply the Lua memory limit', error)
        }
    })
}

export function changeLuaMemoryLimit(limitMiB: number): Promise<LuaMemoryStatus> {
    return takeTurn(async () => {
        const status = await invoke<LuaMemoryStatus>('native_lua_memory', { limitMiB })
        try {
            await commitLuaSettings({ memoryLimitMiB: limitMiB })
        } catch (error) {
            await applyStored()
            throw error
        }
        return status
    })
}
