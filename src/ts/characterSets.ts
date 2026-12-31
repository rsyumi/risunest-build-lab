import { currentLocale } from 'src/lang'

/** The sets the settings offer to exclude from replies. */
export const characterSets = [
    'Latn', 'Hani', 'Arab', 'Deva', 'Cyrl', 'Beng', 'Hira', 'Kana', 'Telu', 'Hang',
    'Taml', 'Thai', 'Gujr', 'Knda', 'Ethi', 'Khmr', 'Grek', 'Hebr',
]

/** The names of `sets` in the app language. A stored one that is no script code names itself. */
export function characterSetNames(sets: readonly string[]): Record<string, string> {
    const names = new Intl.DisplayNames([currentLocale()], { type: 'script' })
    return Object.fromEntries(sets.map(set => {
        try { return [set, names.of(set) ?? set] }
        catch { return [set, set] }
    }))
}
