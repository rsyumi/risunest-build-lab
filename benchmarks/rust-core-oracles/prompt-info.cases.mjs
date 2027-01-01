// Writes tests/fixtures/rust-core/prompt-info/send.cases.json, the synthetic records of the prompt info oracle
// (`prompt-info.oracle.test.ts`). Each case overrides the Ollama baseline (`tests/fixtures/native-generation/ollama-text.json`):
// `root`, `character` and `conversation` are merged into it, and `presets` replace its preset list, each merged over the
// baseline preset. `promptInfoInsideChat` is the setting at send start (on unless given), and `switch` is assigned to the
// root while the request is pending. Toggle templates sit on the presets, the place `customPromptTemplateToggle` takes them
// from.
// Add cases here, run `node benchmarks/rust-core-oracles/prompt-info.cases.mjs`, then regenerate the expected file with
// RUST_CORE_ORACLE_WRITE=1.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname } from 'node:path'
import { fileURLToPath } from 'node:url'

const cases = []
const add = (id, values) => cases.push({ id, ...values })
const preset = (template, fields = {}) => ({ id: 'preset-a', name: 'Synthetic preset', customPromptTemplateToggle: template, ...fields })
const variables = (values) => ({ explicitGlobalChatVariables: values })

add('off', { promptInfoInsideChat: false, presets: [preset('flag=Flag')], root: variables({ toggle_flag: '1' }) })
add('no-toggles', { presets: [preset('')], root: variables({ toggle_flag: '1' }) })
add('boolean-on', { presets: [preset('flag=Flag')], root: variables({ toggle_flag: '1' }) })
add('boolean-off', {
    presets: [preset('flag=Flag\nother=Other\nmissing=Missing')],
    root: variables({ toggle_flag: '0', toggle_other: 'true' }),
})
add('select-and-text', {
    presets: [preset('mode=Mode=select=Low,High\nname=Name=text=Alpha,Beta\narea=Area=textarea\nbare=Bare=text')],
    root: variables({ toggle_mode: '1', toggle_name: '0', toggle_area: '1', toggle_bare: '0' }),
})
// Selected through the global list, the character, the preset's integration by namespace and the bound persona, in root
// order with the persona's module last, then the character's own toggles; the unselected module adds nothing.
add('module-toggles', {
    presets: [preset('p_flag=P flag', { moduleIntergration: 'ns.c' })],
    root: {
        ...variables({ toggle_p_flag: '1', toggle_a_flag: '1', toggle_b_mode: '1', toggle_c_text: '0', toggle_poison: '1', toggle_e_flag: '1',
            toggle_own: '1' }),
        modules: [
            { id: 'module-c', name: 'Module C', namespace: 'ns.c', customModuleToggle: 'c_text=C text=text=Fixed' },
            { id: 'module-a', name: 'Module A', customModuleToggle: 'a_flag=A flag' },
            { id: 'module-d', name: 'Module D', customModuleToggle: 'poison=Poison' },
            { id: 'module-b', name: 'Module B', customModuleToggle: 'b_mode=B mode=select=One,Two' },
            { id: 'module-empty', name: 'Module without toggles', customModuleToggle: '' },
        ],
        enabledModules: ['module-a', 'module-empty'],
        personas: [
            { id: 'persona-a', name: 'Synthetic user', personaPrompt: 'Synthetic persona.', note: '', icon: '' },
            { id: 'persona-b', name: 'Bound user', personaPrompt: 'Bound persona.', note: '', icon: '',
                embeddedModule: { id: 'module-e', name: 'Module E', customModuleToggle: 'e_flag=E flag' } },
        ],
    },
    character: { modules: ['module-b'], customModuleToggle: 'own=Own' },
    conversation: { bindedPersona: 'persona-b' },
})
// `options[raw]` for values that are no option index: the length, `Array.prototype` and an inherited method among them.
const outside = ['5', undefined, '01', '+1', '1.0', ' 1', '-0', '', 'length', '__proto__', 'constructor', '4294967295']
add('value-outside-options', {
    presets: [preset([...outside.map((_, index) => `o${index}=O${index}=select=A,B`), 'empty=Empty=select='].join('\n'))],
    root: variables(Object.fromEntries([...outside.flatMap((value, index) => value === undefined ? [] : [[`toggle_o${index}`, value]]),
        ['toggle_empty', '0']])),
})
// The conversation's preset binding is the preset the send applies, in place of `botPresetsId`.
add('effective-preset', {
    presets: [
        preset('sel=Selected toggle', { name: 'Selected' }),
        preset('bound=Bound toggle', { id: 'preset-b', name: 'Bound' }),
    ],
    root: { customPromptTemplateToggle: 'decoy=Decoy', ...variables({ toggle_sel: '1', toggle_bound: '1', toggle_decoy: '1' }) },
    conversation: { promptPresetId: 'preset-b' },
})
add('switched-while-pending', {
    presets: [preset('flag=Flag\nmode=Mode=select=Low,High')],
    root: variables({ toggle_flag: '1', toggle_mode: '1' }),
    switch: { promptInfoInsideChat: false, explicitGlobalChatVariables: { toggle_flag: '0', toggle_mode: '0' } },
})
add('enabled-while-pending', {
    promptInfoInsideChat: false,
    presets: [preset('flag=Flag\nmode=Mode=select=Low,High')],
    root: variables({ toggle_flag: '1', toggle_mode: '1' }),
    switch: { promptInfoInsideChat: true },
})
add('bound-toggles', {
    presets: [preset('flag=Flag\nshared=Shared')],
    root: variables({ toggle_flag: '0', toggle_shared: '1' }),
    conversation: { savedToggleValues: { toggle_flag: '1' } },
})
add('binding-disabled', {
    presets: [preset('flag=Flag\nshared=Shared')],
    root: { disableToggleBinding: true, ...variables({ toggle_flag: '0', toggle_shared: '1' }) },
    conversation: { savedToggleValues: { toggle_flag: '1' } },
})
add('global-variables-fallback', { presets: [preset('flag=Flag')], root: { globalChatVariables: { toggle_flag: '1' } } })
add('syntax-edges', {
    presets: [preset([
        'g=Group=group', '=Divider=divider', 'x=Caption text=caption', 'y==caption', 'crlf=CRLF\r', '=nokey', 'nokv',
        'five=Five=select=A,B=extra', 'ge=End=groupEnd', '', 'k=Kept',
    ].join('\n'))],
    root: variables({ toggle_g: '1', toggle_: '1', toggle_x: '1', toggle_y: '1', toggle_crlf: '1', toggle_five: '1', toggle_ge: '0',
        toggle_k: '1' }),
})
add('unnamed-preset', { presets: [preset('flag=Flag', { name: null })], root: variables({ toggle_flag: '1' }) })

// A switch and a select without a value read `0`, wherever they are defined; a text field without one adds nothing.
add('unset-toggles', {
    presets: [preset('flag=Flag\nmode=Mode=select=Low,High\nname=Name=text\narea=Area=textarea\nempty=Empty=select=')],
    root: {
        modules: [{ id: 'module-a', name: 'Module A', customModuleToggle: 'a_mode=A mode=select=One,Two\na_flag=A flag' }],
        enabledModules: ['module-a'],
    },
    character: { customModuleToggle: 'own_mode=Own mode=select=First,Second\nown_flag=Own flag' },
})
// The conversation's own value comes first unless it is empty or `null`, then the global one, then the default.
add('conversation-values', {
    presets: [preset(['kept', 'empty', 'nulled', 'unset', 'only'].map((key) => `${key}=${key}=select=A,B,C`).join('\n') + '\nflag=Flag')],
    root: variables({ toggle_kept: '1', toggle_empty: '1', toggle_nulled: '1', toggle_flag: '0' }),
    conversation: { GLGlobalVariables: { toggle_kept: '2', toggle_empty: '', toggle_nulled: 'null', toggle_unset: 'null', toggle_only: '2',
        toggle_flag: '1' } },
})
// Text fields show what was typed, line breaks and spaces included; an empty one and `null` add nothing.
add('text-values', {
    presets: [preset('name=Name=text=Alpha,Beta\narea=Area=textarea\nblank=Blank=text\nempty=Empty=textarea\nnulled=Nulled=text\nzero=Zero=text')],
    root: variables({ toggle_name: ' Typed name ', toggle_area: 'First line\nSecond {{char}} line', toggle_blank: '  ', toggle_empty: '',
        toggle_nulled: 'null', toggle_zero: '0' }),
})

const path = fileURLToPath(new URL('../../tests/fixtures/rust-core/prompt-info/send.cases.json', import.meta.url))
mkdirSync(dirname(path), { recursive: true })
writeFileSync(path, `${JSON.stringify({ schema: 1, cases }, null, 2)}\n`)
