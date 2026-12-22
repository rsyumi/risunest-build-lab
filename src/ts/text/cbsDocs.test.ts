import { expect, test } from 'vitest'
// The app loads the stores through the parser; entered from `cbs`, its effect runs before they exist.
import '../parser/parser.svelte'
import { defaultCBSRegisterArg, registerCBS } from '../cbs'

// `vitest -u` writes the file again after a registration changes.
test('the documentation page lists every registered CBS function', async () => {
    const docs: { name: string, description: string, alias: string[] }[] = []
    registerCBS({
        ...defaultCBSRegisterArg,
        registerFunction: ({ name, description, alias, internalOnly }) => {
            if (!internalOnly) docs.push({ name, description, alias: alias ?? [] })
        },
    })
    await expect(`${JSON.stringify(docs, null, 2)}\n`).toMatchFileSnapshot('./cbsDocs.json')
})
