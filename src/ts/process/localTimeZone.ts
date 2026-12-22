import type { NativeGenerationHost } from '../storage/nativeGeneration'

const hour = 3_600_000
const day = 24 * hour

/** Hourly offsets covering recent history and the start of last year. */
export function localTimeZone(now = Date.now()): NativeGenerationHost['timeZone'] {
    return sampleZone(Date.UTC(new Date(now).getUTCFullYear() - 2, 11, 1), now + 30 * day, hour)
}

/** Explicit CBS timestamps can resolve near the Unix epoch. Cover those and the next calendar year. */
export function displayTimeZone(year: number): NativeGenerationHost['timeZone'] {
    return sampleZone(Date.UTC(1969, 0, 1), Date.UTC(year + 2, 0, 1), day)
}

function sampleZone(start: number, end: number, step: number): NativeGenerationHost['timeZone'] {
    const offset = (t: number) => {
        const date = new Date(t)
        return Date.UTC(date.getFullYear(), date.getMonth(), date.getDate(), date.getHours(), date.getMinutes(),
            date.getSeconds(), date.getMilliseconds()) - t
    }
    const transitions: [number, number][] = [[start, offset(start)]]
    for (let t = start; t < end;) {
        const next = Math.min(t + step, end)
        if (offset(next) === offset(t)) {
            t = next
            continue
        }
        let low = t
        let high = next
        while (high - low > 1) {
            const middle = Math.floor((low + high) / 2)
            if (offset(middle) === offset(low)) low = middle
            else high = middle
        }
        if (high < end) transitions.push([high, offset(high)])
        t = high
    }
    return { transitions, end }
}
