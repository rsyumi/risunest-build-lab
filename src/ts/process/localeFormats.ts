import type { NativeLocaleFormat } from '../storage/nativeGeneration'

// Every number is a single digit but the year, so a text shows whether the locale pads it.
const sample = (hour: number) => Date.UTC(2004, 3, 4, hour, 4, 4)

function captureFormat(options: Intl.DateTimeFormatOptions): NativeLocaleFormat | undefined {
    const formatter = new Intl.DateTimeFormat(undefined, { ...options, timeZone: 'UTC' })
    const { calendar, numberingSystem } = formatter.resolvedOptions()
    if (numberingSystem !== 'latn' || options.year && calendar !== 'gregory') return
    // An engine may write a plain space for the narrow one that its own parts hold.
    const split = (hour: number) => {
        const day = formatter.formatToParts(sample(hour))
        return day.map(({ value }) => value).join('') === formatter.format(sample(hour)) ? day
            : day.map(({ type, value }) => ({ type, value: value.replaceAll('\u202f', ' ') }))
    }
    const parts: NativeLocaleFormat['parts'] = []
    for (const { type, value } of split(4)) {
        const field = type === 'literal' ? { literal: value }
            : type === 'hour' || type === 'dayPeriod' || type === 'year' && value === '2004' ? type
            : value !== '4' && value !== '04' ? undefined
            : type === 'month' ? { month: { twoDigit: value === '04' } }
            : type === 'day' ? { day: { twoDigit: value === '04' } }
            : type === 'minute' ? { minute: { twoDigit: value === '04' } }
            : type === 'second' ? { second: { twoDigit: value === '04' } }
            : undefined
        if (!field) return
        parts.push(field)
    }
    if (!parts.includes('hour')) return { parts }
    const days = Array.from({ length: 24 }, (_, hour) => split(hour))
    const texts = (field: string) => days.map(day => day.find(({ type }) => type === field)?.value ?? '')
    return { parts, hours: texts('hour'), ...(parts.includes('dayPeriod') && { dayPeriods: texts('dayPeriod') }) }
}

/** The default locale's `toLocaleTimeString()` and `toLocaleDateString()`. */
export function captureLocaleFormats() {
    const time = captureFormat({ hour: 'numeric', minute: 'numeric', second: 'numeric' })
    const date = captureFormat({ year: 'numeric', month: 'numeric', day: 'numeric' })
    return { ...(time && { time }), ...(date && { date }) }
}
