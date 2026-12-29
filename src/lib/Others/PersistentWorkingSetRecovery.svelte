<script lang="ts">
    import { language } from 'src/lang'
    import SettingButton from 'src/lib/Setting/RisuNest/SettingButton.svelte'
    import PersistentReceiveConflict from './PersistentReceiveConflict.svelte'
    import {
        persistentReceiveConflict,
        persistentWorkingSetRefreshRevision,
        resolveStoredReceiveConflict,
        retryCommittedWorkingSetRefresh,
    } from 'src/ts/storage/persistentDataRuntime.svelte'

    import {
        externalApplicationRecovery,
        retryExternalApplication,
    } from 'src/ts/storage/sync/external/applicationRecovery'

    const unknown = $derived($externalApplicationRecovery?.confirmationPending === true)
    const conflict = $derived($externalApplicationRecovery === null && $persistentWorkingSetRefreshRevision !== null
        ? $persistentReceiveConflict : null)
    const recovery = $derived($externalApplicationRecovery?.jobId ?? (conflict ? null : $persistentWorkingSetRefreshRevision))
    const title = $derived(unknown
        ? language.risuNest.persistentData.confirmApplicationTitle
        : language.risuNest.persistentData.refreshTitle)
    let panel = $state<HTMLDivElement | undefined>()
    let refreshing = $state(false)
    let refreshFailed = $state(false)

    $effect(() => {
        if (recovery !== null) panel?.focus()
        refreshFailed = false
    })

    async function runConflictAction<T>(id: string, run: () => Promise<T>, stale: T): Promise<T> {
        if (refreshing || conflict?.id !== id) return stale
        refreshing = true
        try {
            return await run()
        } finally {
            refreshing = false
        }
    }

    async function refresh(): Promise<void> {
        if (refreshing || recovery === null) return
        const owner = recovery
        refreshing = true
        refreshFailed = false
        try {
            if ($externalApplicationRecovery !== null) {
                await retryExternalApplication()
            } else {
                const outcome = await retryCommittedWorkingSetRefresh()
                refreshFailed = owner === recovery && outcome?.projection === 'refresh-required'
            }
        } catch {
            // An operation that settled as not applied closes the dialog before its error arrives.
            refreshFailed = owner === recovery
        } finally {
            refreshing = false
        }
    }
</script>

{#if conflict}
    <PersistentReceiveConflict
        {conflict}
        blocked={refreshing}
        retry={(id) => runConflictAction(id, retryCommittedWorkingSetRefresh, null)}
        resolve={(request) => runConflictAction(request.id, () => resolveStoredReceiveConflict(request), { kind: 'conflict-changed' } as const)}
    />
{:else if recovery !== null}
    <div class="fixed inset-0 z-work-dialog-recovery flex items-center justify-center bg-black/60 p-4">
        <div
            bind:this={panel}
            tabindex="-1"
            role="dialog"
            aria-modal="true"
            aria-label={title}
            data-testid="persistent-working-set-recovery"
            class="risunest-ui risunest-dialog flex max-h-[90dvh] w-full max-w-lg flex-col gap-4 overflow-y-auto rounded-lg border border-darkborderc bg-darkbg p-5 text-textcolor outline-hidden">
            <h2 class="text-lg font-bold">{title}</h2>
            <p class="text-sm text-subtext">{unknown
                ? language.risuNest.persistentData.confirmApplicationHelp
                : language.risuNest.persistentData.refreshHelp}</p>
            {#if refreshFailed}
                <p role="alert" class="text-sm text-danger-400">{unknown
                    ? language.risuNest.persistentData.confirmApplicationFailed
                    : language.risuNest.persistentData.refreshFailed}</p>
            {/if}
            <SettingButton class="self-end" busy={refreshing} onclick={refresh}>
                {unknown
                    ? language.risuNest.persistentData.confirmApplication
                    : language.risuNest.persistentData.refresh}
            </SettingButton>
        </div>
    </div>
{/if}
