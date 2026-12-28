import { installCommandWitness } from './commandWitness.mjs'

// This verification entry suspends only startup. All UI code comes from the product entry.
const witness = installCommandWitness(globalThis.__TAURI_INTERNALS__)
let release
const ready = new Promise(resolve => { release = resolve })
Object.defineProperty(globalThis, '__risunestOllamaUi', { value: Object.freeze({
    build: __OLLAMA_ROUTE_BUILD__,
    token: crypto.randomUUID(),
    witness,
    release,
}) })
await ready
const { subscribeGenerationEnd } = await import('../../../src/ts/process/generationEnd')
subscribeGenerationEnd(witness.recordGenerationEnd)
const { default: starting } = await import('../../../src/main.ts')
await starting

const { capturePluginParticipation, pluginStorageStore, pluginV2 } = await import('../../../src/ts/plugins/plugins.svelte')
const { additionalFloatingActionButtons, additionalSettingsMenu } = await import('../../../src/ts/stores.svelte')
Object.defineProperty(globalThis, '__risunestOllamaPluginWitness', { value: () => ({
    ...capturePluginParticipation(),
    button: additionalFloatingActionButtons.some(item => item.id === 'ollama-route-test-button'),
    setting: additionalSettingsMenu.some(item => item.id === 'ollama-route-test-setting'),
    editInput: pluginV2.editinput.size,
    editDisplay: pluginV2.editdisplay.size,
}) })
const pluginFixtureStorage = pluginStorageStore.forOwner('ollama-route-plugin-fixture')
Object.defineProperty(globalThis, '__risunestOllamaPluginRoundTrip', { value: () => pluginFixtureStorage.getItem('ollama-route-x1') })

