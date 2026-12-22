import { isTauri } from '../platform'

export function routesDisplayNatively(_text: string): boolean {
    return isTauri
}
