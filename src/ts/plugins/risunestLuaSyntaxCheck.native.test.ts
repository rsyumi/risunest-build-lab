import { beforeEach, expect, test, vi } from 'vitest'

const invoke = vi.hoisted(() => vi.fn<(command: string, args: { source: string }) => Promise<unknown>>())
vi.mock('@tauri-apps/api/core', () => ({ invoke }))

import { checkRisunestLuaSyntax } from './risunestLuaSyntaxCheck.native'

beforeEach(() => { invoke.mockReset() })

test('gives the native compiler the whole source and returns its answer', async () => {
    const refused = { ok: false, line: 2, message: `[string "..."]:2: unexpected symbol near '='` }
    invoke.mockResolvedValueOnce(refused)
    // Isolated surrogates and NULs would not survive as a plain command string.
    const source = 'a = "\ud800"\nb = = "\0\udc00"'
    await expect(checkRisunestLuaSyntax(source)).resolves.toStrictEqual(refused)
    const [command, sent] = invoke.mock.calls[0]
    expect(command).toBe('native_script_check_syntax')
    expect(sent.source).not.toMatch(/\p{Surrogate}/u)
    expect(JSON.parse(sent.source)).toBe(source)
})

test('rejects a source that is not a string or is longer than 1,000,000 UTF-16 code units', async () => {
    invoke.mockResolvedValue({ ok: true })
    await expect(checkRisunestLuaSyntax(42)).rejects.toThrow(new TypeError('source must be a string'))
    const longest = 'x'.repeat(1_000_000)
    await expect(checkRisunestLuaSyntax(longest + 'x')).rejects.toThrow(new RangeError('source must be at most 1000000 UTF-16 code units'))
    await expect(checkRisunestLuaSyntax(longest)).resolves.toStrictEqual({ ok: true })
})

test('answers calls in the order they arrive, also after one the compiler could not answer', async () => {
    const commands: { source: string, settle: (answer: Promise<unknown>) => void }[] = []
    invoke.mockImplementation((_command, { source }) => new Promise(settle => { commands.push({ source: JSON.parse(source), settle }) }))
    const answers: unknown[] = []
    const settled = Promise.all(['first', 42, 'second'].map(source => checkRisunestLuaSyntax(source)
        .then(answer => answers.push(answer), error => answers.push(error))))
    await vi.waitFor(() => expect(commands.map(command => command.source)).toEqual(['first']))
    commands[0].settle(Promise.reject('the Lua syntax check stopped'))
    await vi.waitFor(() => expect(commands.map(command => command.source)).toEqual(['first', 'second']))
    commands[1].settle(Promise.resolve({ ok: true }))
    await settled
    expect(answers).toEqual([new Error('the Lua syntax check stopped'), new TypeError('source must be a string'), { ok: true }])
})
