import { afterEach, expect, it, vi } from 'vitest'
import { nativeTurns } from './nativeTurns'

afterEach(() => vi.useRealTimers())

function calls(turn: ReturnType<typeof nativeTurns>) {
    const started: string[] = []
    const start = (name: string, signal?: AbortSignal) => turn(signal).then(end => {
        started.push(name)
        return end
    })
    return { started, start }
}

it('starts waiting calls in their order, each end letting one in', async () => {
    const { started, start } = calls(nativeTurns(2))
    const [end] = await Promise.all([start('a'), start('b')])
    const c = start('c')
    void start('d')
    await Promise.resolve()
    expect(started).toEqual(['a', 'b'])
    end()
    end()
    await c
    await new Promise(resolve => setTimeout(resolve))
    expect(started).toEqual(['a', 'b', 'c'])
})

it('drops an aborted call from the queue', async () => {
    const { started, start } = calls(nativeTurns(1))
    const end = await start('a')
    const stop = new AbortController()
    const stopped = start('b', stop.signal)
    const c = start('c')
    stop.abort(new Error('stopped'))
    await expect(stopped).rejects.toThrow('stopped')
    await expect(start('late', stop.signal)).rejects.toThrow('stopped')
    end()
    await c
    expect(started).toEqual(['a', 'c'])
})

it('passes the turn of a call that never ends on once', async () => {
    vi.useFakeTimers()
    const { started, start } = calls(nativeTurns(1))
    const end = await start('hangs')
    void start('b')
    void start('c')
    await vi.advanceTimersByTimeAsync(599_999)
    expect(started).toEqual(['hangs'])
    await vi.advanceTimersByTimeAsync(1)
    expect(started).toEqual(['hangs', 'b'])
    end()
    await vi.advanceTimersByTimeAsync(0)
    expect(started).toEqual(['hangs', 'b'])
})
