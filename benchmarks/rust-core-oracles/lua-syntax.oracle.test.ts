// @vitest-environment node
import { expect, it } from 'vitest'
import { checkRisunestLuaSyntax, type RisunestLuaSyntaxResult } from '../../src/ts/plugins/risunestLuaSyntaxCheck'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

type Source = string | { u: number[] } | { repeat: [string, number][] }
type Nest = { from: number, to: number, open: string, core: string, close: string, statement?: boolean }
type SyntaxCase = OracleCase & ({ source: Source } | { nest: Nest })

function decode(source: Source): string {
    if (typeof source === 'string') return source
    return 'u' in source ? String.fromCharCode(...source.u) : source.repeat.map(([text, count]) => text.repeat(count)).join('')
}

async function deepest({ from, to, open, core, close, statement }: Nest): Promise<{ deepest: number, beyond: RisunestLuaSyntaxResult }> {
    for (let depth = from; depth <= to; depth++) {
        const beyond = await checkRisunestLuaSyntax(`${statement ? '' : 'x = '}${open.repeat(depth)}${core}${close.repeat(depth)}`)
        if (!beyond.ok) return { deepest: depth - 1, beyond }
    }
    throw new Error('No nesting was refused')
}

it('records what the Lua syntax check answers', async () => {
    const set = readOracleCases<SyntaxCase>('lua', 'syntax')
    const results: unknown[] = []
    for (const entry of set.cases) {
        results.push('nest' in entry ? await deepest(entry.nest) : await checkRisunestLuaSyntax(decode(entry.source)))
    }
    expect(['written', 'matched']).toContain(settleOracle(set, results, {
        generator: import.meta.url,
        tsSources: ['src/ts/plugins/risunestLuaSyntaxCheck.ts', 'src/ts/process/luaScriptLines.ts', 'src/ts/process/luaCodeWrapper.ts',
            'src/ts/process/luaRuntime.ts'],
    }))
}, 60_000)
