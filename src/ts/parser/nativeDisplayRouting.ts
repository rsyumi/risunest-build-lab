import { isTauri } from '../platform'
import { getNativeDisplayRender } from '../storage/deviceSettings'

export function routesDisplayNatively(_text: string): boolean {
    return isTauri && getNativeDisplayRender() !== false
}
