import type { triggerscript } from './triggers'

export function isTriggerArray(value: unknown): value is triggerscript[] {
    return Array.isArray(value) && value.every(item =>
        item !== null && typeof item === 'object' &&
        Object.hasOwn(item, 'comment') && Object.hasOwn(item, 'type') &&
        Object.hasOwn(item, 'conditions') && Object.hasOwn(item, 'effect') &&
        Array.isArray(item.conditions) && Array.isArray(item.effect)
    )
}
