import type { NativeGenerationHost } from '../storage/nativeGeneration'

const day = 86_400_000

let captured: { year: number, name: string, offsets: NativeGenerationHost['timeZone'] } | undefined

/** The offsets from the Unix epoch, which explicit CBS timestamps can resolve near, through the next calendar year. */
export function localTimeZone(now = Date.now()): NativeGenerationHost['timeZone'] {
    const year = new Date(now).getUTCFullYear()
    const name = Intl.DateTimeFormat().resolvedOptions().timeZone
    if (captured?.year !== year || captured.name !== name) {
        captured = { year, name, offsets: sampleZone(Date.UTC(1969, 0, 1), Date.UTC(year + 2, 0, 1), day) }
    }
    return captured.offsets
}

export function sampleZone(start: number, end: number, step: number): NativeGenerationHost['timeZone'] {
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
