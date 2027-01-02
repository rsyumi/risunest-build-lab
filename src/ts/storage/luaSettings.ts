import { getDeviceMarkers } from './deviceMarkers'

/** The settings of the Lua system on this device. */
export interface RisuNestLuaSettings {
    /** Zero uses the native default for the device. */
    memoryLimitMiB: number
}

type StoredFields = Record<string, unknown>

export const MIN_LUA_MEMORY_MIB = 256
export const MAX_LUA_MEMORY_MIB = 8192

const storageKey = 'risuNestLuaSettings'
const deviceSettingsKey = 'risuNestDeviceSettings'

function validMemoryLimit(value: unknown): value is number {
    return value === 0 || (typeof value === 'number' && Number.isInteger(value) &&
        value >= MIN_LUA_MEMORY_MIB && value <= MAX_LUA_MEMORY_MIB)
}

/** Each field is checked on its own, so an unusable one takes its default and leaves the others. */
function normalize({ memoryLimitMiB }: StoredFields): RisuNestLuaSettings {
    return { memoryLimitMiB: validMemoryLimit(memoryLimitMiB) ? memoryLimitMiB : 0 }
}

function readFields(key: string): StoredFields | undefined {
    const stored = getDeviceMarkers().getItem(key)
    try {
        const value: unknown = JSON.parse(stored ?? 'null')
        return value && typeof value === 'object' && !Array.isArray(value) ? value as StoredFields : undefined
    } catch {
        return undefined
    }
}

/** The limit that an unreleased version stored among the device settings. */
function readFormerFields(): StoredFields | undefined {
    const settings = readFields(deviceSettingsKey)
    return settings && 'luaMemoryLimitMiB' in settings ? { memoryLimitMiB: settings.luaMemoryLimitMiB } : undefined
}

const listeners = new Set<(settings: RisuNestLuaSettings) => void>()

export function getLuaSettings(): RisuNestLuaSettings {
    return normalize(readFields(storageKey) ?? readFormerFields() ?? {})
}

async function commitFields(key: string, fields: StoredFields): Promise<void> {
    const markers = getDeviceMarkers()
    if (!markers.commitItem) throw new Error('Lua settings require durable device markers')
    await markers.commitItem(key, JSON.stringify(fields))
}

/** Publishes the change after its durable write. Fields that this version does not know stay in the record. */
export async function commitLuaSettings(changes: Partial<RisuNestLuaSettings>): Promise<void> {
    if ('memoryLimitMiB' in changes && !validMemoryLimit(changes.memoryLimitMiB)) throw new Error('Invalid Lua memory limit')
    await commitFields(storageKey, { ...readFields(storageKey), ...changes })
    for (const listener of listeners) listener(getLuaSettings())
}

/** Released versions refuse device settings with a field they do not know, so the former limit leaves that record. */
export async function takeOverFormerLuaSettings(): Promise<void> {
    if (!readFormerFields()) return
    // The old record gives the limit up only once the new one holds it.
    if (!readFields(storageKey)) await commitLuaSettings(getLuaSettings())
    const { luaMemoryLimitMiB: _moved, ...settings } = readFields(deviceSettingsKey) ?? {}
    await commitFields(deviceSettingsKey, settings)
}

export function subscribeLuaSettings(listener: (settings: RisuNestLuaSettings) => void): () => void {
    listeners.add(listener)
    return () => listeners.delete(listener)
}
