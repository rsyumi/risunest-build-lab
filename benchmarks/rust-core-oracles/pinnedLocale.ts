import { vi } from 'vitest'

/** The default locale of `Intl` and `Date` and the browser language that the Send oracles record with, on any computer. */
export function pinDefaultLocale(): { mockRestore(): void }[] {
    const Format = Intl.DateTimeFormat
    const { toLocaleTimeString, toLocaleDateString } = Date.prototype
    return [
        vi.spyOn(navigator, 'language', 'get').mockReturnValue('fr-FR'),
        vi.spyOn(Intl, 'DateTimeFormat').mockImplementation(
            function (locales, options) { return new Format(locales ?? 'en-US', options) } as typeof Format),
        vi.spyOn(Date.prototype, 'toLocaleTimeString').mockImplementation(function (this: Date, locales, options) {
            return toLocaleTimeString.call(this, locales ?? 'en-US', options)
        }),
        vi.spyOn(Date.prototype, 'toLocaleDateString').mockImplementation(function (this: Date, locales, options) {
            return toLocaleDateString.call(this, locales ?? 'en-US', options)
        }),
    ]
}
