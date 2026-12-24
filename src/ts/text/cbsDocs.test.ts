import { expect, test, vi } from 'vitest'
import { defaultCBSRegisterArg, registerCBS } from '../cbs'

vi.mock('../stores.svelte', async () => {
    const { writable } = await import('svelte/store')
    return { CurrentTriggerIdStore: writable(null) } satisfies Partial<typeof import('../stores.svelte')>
})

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
