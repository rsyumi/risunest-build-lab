<script lang="ts">
    import { onMount } from 'svelte'
    import { language } from 'src/lang'
    import { changeLuaMemoryLimit, readLuaMemory, type LuaMemoryStatus } from 'src/ts/nativeLuaMemory'
    import { getLuaSettings, subscribeLuaSettings, MAX_LUA_MEMORY_MIB, MIN_LUA_MEMORY_MIB } from 'src/ts/storage/luaSettings'
    import NumberInput from 'src/lib/UI/GUI/NumberInput.svelte'
    import SelectInput from 'src/lib/UI/GUI/SelectInput.svelte'
    import SettingButton from '../RisuNest/SettingButton.svelte'
    import SettingNotice from '../RisuNest/SettingNotice.svelte'
    import SettingRow from '../RisuNest/SettingRow.svelte'

    const text = $derived(language.risuNest.lua)
    const presets = [256, 512, 1024, 2048, 4096]
    const format = (mib: number) => mib % 1024 === 0 ? `${mib / 1024} GiB` : `${mib} MiB`
    const option = (mib: number) => mib === 0 || presets.includes(mib) ? String(mib) : 'custom'
    let stored = getLuaSettings().memoryLimitMiB
    let choice = $state(option(stored))
    let custom = $state(stored)
    let valid = $derived(Number.isInteger(custom) && custom >= MIN_LUA_MEMORY_MIB && custom <= MAX_LUA_MEMORY_MIB)
    let status = $state.raw<LuaMemoryStatus>()
    let usedMiB = $derived((status?.usedBytes ?? 0) / 1024 ** 2)
    let used = $derived(`${usedMiB.toFixed(1)} MiB`)
    let busy = $state(false)
    let failed = $state<'refresh' | 'clear' | number>()
    let reading = false
    let version = 0

    onMount(() => {
        const unsubscribe = subscribeLuaSettings(({ memoryLimitMiB }) => {
            if (memoryLimitMiB === stored) return
            failed = undefined
            stored = memoryLimitMiB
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
            status = await (limitMiB === 'clear' ? readLuaMemory(true) : changeLuaMemoryLimit(limitMiB))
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

{#snippet placeholder(size: string)}
    <div class="rounded-md bg-darkbutton {size} {failed === undefined ? 'motion-safe:animate-pulse' : ''}" aria-hidden="true"></div>
{/snippet}

{#snippet failure()}
    <SettingNotice role="alert" text={text.memoryFailed} />
    <SettingButton class="mt-2" size="sm" variant="secondary" onclick={retry}>{language.retry}</SettingButton>
{/snippet}

<!-- Every line has its height before the first reading, so the rows below stay in place when the figures arrive. -->
<div data-lua-usage class="px-4 py-3">
    <div class="flex items-end justify-between gap-3">
        <div class="min-w-40 shrink-0">
            <div class="text-xs text-subtext">{text.usage}</div>
            <div class="flex h-7 items-center tabular-nums">
                {#if status}
                    <div><span class="text-xl font-bold">{used}</span> <span class="text-sm text-subtext">/ {format(status.limitMiB)}</span></div>
                {:else}
                    {@render placeholder('h-5 w-32')}
                {/if}
            </div>
        </div>
        <SettingButton variant="secondary" size="sm" disabled={busy || !status?.idle}
            onclick={() => void change('clear')}>{text.clearIdle}</SettingButton>
    </div>
    <div class="mt-2.5 h-1.5 overflow-hidden rounded-full bg-darkborderc/70">
        {#if status}
            <div role="meter" aria-label={text.usage} aria-valuemin={0} aria-valuemax={status.limitMiB}
                aria-valuenow={Math.min(usedMiB, status.limitMiB)} aria-valuetext={`${used} / ${format(status.limitMiB)}`} class="h-full w-full">
                <div class="h-full bg-borderc transition-[width] duration-300 {usedMiB > 0 ? 'min-w-1.5' : ''}"
                    style:width={`${Math.min(1, usedMiB / status.limitMiB) * 100}%`}></div>
            </div>
        {/if}
    </div>
    <div class="mt-2.5 flex h-5 items-center text-sm tabular-nums">
        {#if status}
            {text.engines.replace('{active}', String(status.active)).replace('{idle}', String(status.idle))}
        {:else}
            {@render placeholder('h-3.5 w-28')}
        {/if}
    </div>
    <p class="mt-0.5 max-w-[62ch] text-[13px] leading-normal text-subtext">{text.clearIdleHelp}</p>
    {#if failed === 'refresh' || failed === 'clear'}
        <div class="mt-2">{@render failure()}</div>
    {/if}
</div>

<div data-lua-limit>
    <SettingRow label={text.memory} help={text.memoryHelp}>
        <fieldset disabled={busy} class="flex w-full min-w-0 flex-wrap items-start gap-2 @xl:w-auto @xl:justify-end">
            <SelectInput value={choice} ariaLabel={text.memory}
                className={`flex-[1_1_11rem] @xl:flex-none ${choice === 'custom' ? '@xl:min-w-36' : '@xl:min-w-44'}`}
                onchange={(event) => select(event.currentTarget.value)}>
                <option value="0">{text.auto}{status ? ` (${format(status.defaultMiB)})` : ''}</option>
                {#each presets as size}
                    <option value={String(size)}>{format(size)}</option>
                {/each}
                <option value="custom">{text.custom}</option>
            </SelectInput>
            {#if choice === 'custom'}
                <form class="min-w-0 flex-[1_1_14rem] @xl:flex-none" onsubmit={(event) => { event.preventDefault(); if (valid) void change(custom) }}>
                    <div class="flex items-stretch gap-2">
                        <NumberInput bind:value={custom} min={MIN_LUA_MEMORY_MIB} max={MAX_LUA_MEMORY_MIB} size="md"
                            ariaLabel={`${text.memory} (MiB)`} className="min-w-0 flex-1 text-right tabular-nums @xl:w-20 @xl:flex-none" />
                        <span class="self-center text-sm">MiB</span>
                        <SettingButton type="submit" disabled={!valid}>{text.apply}</SettingButton>
                    </div>
                    <div class="mt-1 text-[13px] text-subtext tabular-nums">{MIN_LUA_MEMORY_MIB}–{MAX_LUA_MEMORY_MIB} MiB</div>
                </form>
            {/if}
        </fieldset>
    </SettingRow>
    {#if typeof failed === 'number'}
        <div class="px-4 pb-3">{@render failure()}</div>
    {/if}
</div>
