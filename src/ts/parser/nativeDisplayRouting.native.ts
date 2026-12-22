// The app build has no TypeScript display engine, whatever the device setting says.
export function routesDisplayNatively(_text: string): boolean {
    return true
}
