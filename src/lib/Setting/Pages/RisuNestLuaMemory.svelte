<script lang="ts">
    import { onMount } from 'svelte'
    import { language } from 'src/lang'
    import { applyLuaMemoryLimit, readLuaMemory, type LuaMemoryStatus } from 'src/ts/nativeLuaMemory'
    import { getDeviceSettings, subscribeDeviceSettings, MAX_LUA_MEMORY_MIB, MIN_LUA_MEMORY_MIB } from 'src/ts/storage/deviceSettings'
    import NumberInput from 'src/lib/UI/GUI/NumberInput.svelte'
    import SelectInput from 'src/lib/UI/GUI/SelectInput.svelte'
    import SettingButton from '../RisuNest/SettingButton.svelte'
    import SettingNotice from '../RisuNest/SettingNotice.svelte'
    import SettingRow from '../RisuNest/SettingRow.svelte'

    const text = $derived(language.risuNest.perf)
    const presets = [256, 512, 1024, 2048, 4096]
    const format = (mib: number) => mib % 1024 === 0 ? `${mib / 1024} GiB` : `${mib} MiB`
    const option = (mib: number) => mib === 0 || presets.includes(mib) ? String(mib) : 'custom'
    let stored = getDeviceSettings().luaMemoryLimitMiB
    let choice = $state(option(stored))
    let custom = $state(stored)
    let valid = $derived(Number.isInteger(custom) && custom >= MIN_LUA_MEMORY_MIB && custom <= MAX_LUA_MEMORY_MIB)
    let status = $state.raw<LuaMemoryStatus>()
    let busy = $state(false)
    let failed = $state<'refresh' | 'clear' | number>()
    let reading = false
    let version = 0

    onMount(() => {
        const unsubscribe = subscribeDeviceSettings(({ luaMemoryLimitMiB }) => {
            if (luaMemoryLimitMiB === stored) return
            failed = undefined
            stored = luaMemoryLimitMiB
            choice = option(stored)
            custom = stored
        })
        void refresh()
        const timer = setInterval(() => {
            if (!document.hidden && failed === undefined) void refresh()
        }, 3000)
        return () => {
            unsubscribe()
            clearInterval(timer)
        }
    })

    async function refresh() {
        if (reading || busy) return
        reading = true
        const current = version
        try {
            const next = await readLuaMemory()
            if (current === version) {
                status = next
                failed = undefined
            }
        } catch {
            if (current === version) failed = 'refresh'
        } finally {
            reading = false
        }
    }

    async function change(limitMiB: number | 'clear') {
        if (busy) return
        version++
        busy = true
        failed = undefined
        try {
            status = await (limitMiB === 'clear' ? readLuaMemory(true) : applyLuaMemoryLimit(limitMiB, true))
        } catch {
            failed = limitMiB
            if (limitMiB !== 'clear') choice = option(stored)
        } finally {
            busy = false
        }
    }

    function select(value: string) {
        choice = value
        if (value === 'custom') {
            failed = undefined
            custom = status?.limitMiB ?? stored
        } else {
            void change(Number(value))
        }
    }

    function retry() {
        if (failed === 'refresh') void refresh()
        else if (failed !== undefined) void change(failed)
    }
</script>

<SettingRow label={text.luaMemory} help={text.luaMemoryHelp}>
    {#snippet below()}
        {#if status}
            <div class="mt-2 text-sm tabular-nums">
                <div>{text.luaUsage} {(status.usedBytes / 1024 ** 2).toFixed(1)} MiB / {format(status.limitMiB)}</div>
                <div class="text-subtext">{text.luaEngines.replace('{active}', String(status.active)).replace('{idle}', String(status.idle))}</div>
            </div>
        {/if}
        {#if failed !== undefined}
            <div class="mt-2"><SettingNotice role="alert" text={text.luaMemoryFailed} /></div>
            <SettingButton class="mt-2" size="sm" variant="secondary" onclick={retry}>{language.retry}</SettingButton>
        {/if}
    {/snippet}
    <fieldset disabled={busy} class="flex min-w-0 flex-col gap-2 @xl:items-end">
        <SelectInput value={choice} ariaLabel={text.luaMemory} className="w-full @xl:w-auto @xl:min-w-44"
            onchange={(event) => select(event.currentTarget.value)}>
            <option value="0">{text.luaAuto}{status ? ` (${format(status.defaultMiB)})` : ''}</option>
            {#each presets as size}
                <option value={String(size)}>{format(size)}</option>
            {/each}
            <option value="custom">{text.luaCustom}</option>
        </SelectInput>
        {#if choice === 'custom'}
            <form class="flex flex-wrap items-center gap-2" onsubmit={(event) => { event.preventDefault(); if (valid) void change(custom) }}>
                <NumberInput bind:value={custom} min={MIN_LUA_MEMORY_MIB} max={MAX_LUA_MEMORY_MIB}
                    ariaLabel={`${text.luaMemory} (MiB)`} className="w-24" />
                <span class="text-sm">MiB</span>
                <SettingButton type="submit" size="sm" disabled={!valid}>{text.luaApply}</SettingButton>
            </form>
            <span class="text-subtext text-sm">{MIN_LUA_MEMORY_MIB}–{MAX_LUA_MEMORY_MIB} MiB</span>
        {/if}
        {#if status}
            <SettingButton variant="secondary" size="sm" disabled={busy || status.idle === 0}
                onclick={() => void change('clear')}>{text.luaClearIdle}</SettingButton>
        {/if}
    </fieldset>
</SettingRow>
