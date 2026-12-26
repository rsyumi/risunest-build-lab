import { expect, it, vi } from 'vitest'
import { latestEvaluation } from './latestEvaluation'

it('keeps only the newest of the evaluations asked for while one runs', async () => {
    const run = latestEvaluation()
    const started: string[] = []
    const gates: Record<string, { resolve(text: string): void, reject(error: Error): void }> = {}
    const evaluate = (name: string) => run(() => {
        started.push(name)
        return new Promise<string>((resolve, reject) => { gates[name] = { resolve, reject } })
    })
    const [first, second, third] = [evaluate('first'), evaluate('second'), evaluate('third')]
    gates.first.reject(new Error('replaced'))
    await expect(first).resolves.toBeUndefined()
    await expect(second).resolves.toBeUndefined()
    await vi.waitFor(() => expect(started).toEqual(['first', 'third']))
    gates.third.resolve('newest')
    await expect(third).resolves.toBe('newest')
    const failing = evaluate('last')
    gates.last.reject(new Error('shown'))
    await expect(failing).rejects.toThrow('shown')
    const cancelled = evaluate('cancelled')
    run.cancel()
    gates.cancelled.resolve('late')
    await expect(cancelled).resolves.toBeUndefined()
})
