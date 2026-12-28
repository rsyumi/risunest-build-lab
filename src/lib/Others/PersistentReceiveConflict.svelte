<script lang="ts">
    import { language } from 'src/lang'
    import SettingButton from 'src/lib/Setting/RisuNest/SettingButton.svelte'
    import type {
        CommittedApplyOutcome,
        PersistentReceiveConflict,
        PersistentReceiveConflictRequest,
        PersistentReceiveConflictOutcome,
    } from 'src/ts/storage/persistentDataRuntime'

    type Action = PersistentReceiveConflictRequest['action'] | 'retry'
    interface Props {
        conflict: PersistentReceiveConflict | null
        resolve: (request: PersistentReceiveConflictRequest) => Promise<PersistentReceiveConflictOutcome>
        retry: (id: string) => Promise<CommittedApplyOutcome | null>
        blocked?: boolean
    }
    let { conflict, resolve, retry, blocked = false }: Props = $props()
    let panel = $state<HTMLDivElement | undefined>()
    let busy = $state<Action | null>(null)
    let dialogState = $state<{ id: string; confirming?: boolean; failed?: boolean; settled?: boolean }>({ id: '' })
    const copy = $derived(language.risuNest.receiveConflict)
    const current = $derived(dialogState.id === conflict?.id ? dialogState : undefined)
    const confirming = $derived(conflict?.canDiscard && current?.confirming === true)
    const disabled = $derived(blocked || busy !== null || current?.settled === true)

    $effect(() => {
        if (!conflict || (!conflict.canDiscard && current?.confirming)) {
            dialogState = { id: conflict?.id ?? '' }
        }
    })

    $effect(() => {
        if (conflict?.id && !disabled) panel?.focus()
    })

    function confirmDiscard(confirming: boolean): void {
        if (!conflict?.canDiscard || disabled) return
        dialogState = { id: conflict.id, confirming }
        panel?.focus()
    }

    function navigate(event: KeyboardEvent): void {
        event.stopPropagation()
        if (event.key === 'Escape' && confirming && !disabled) {
            event.preventDefault()
            confirmDiscard(false)
        }
        if (event.key !== 'Tab' || !panel) return
        const buttons = panel.querySelectorAll<HTMLButtonElement>('button:enabled')
        const first = buttons[0]
        const last = buttons[buttons.length - 1]
        if (!first || (event.shiftKey ? event.target === first || event.target === panel : event.target === last)) {
            event.preventDefault()
            if (first) (event.shiftKey ? last : first).focus()
        }
    }

    async function act(action: Action): Promise<void> {
        if (!conflict || disabled) return
        if (action === 'save-separate-copy' && !conflict.canSaveSeparateCopy) return
        if (action === 'discard-covered-edits' && !confirming) return
        const id = conflict.id
        busy = action
        dialogState = { id, confirming: action === 'discard-covered-edits' }
        try {
            if (action === 'retry') {
                const outcome = await retry(id)
                if (conflict?.id === id) dialogState = { id, failed: outcome?.projection === 'refresh-required' }
                return
            }
            const outcome = await resolve({ id, action })
            if (conflict?.id === id) {
                // The owner replaces the conflict or opens committed-refresh recovery.
                dialogState = { id, settled: outcome.kind !== 'conflict-changed' }
            }
        } catch {
            if (conflict?.id === id) dialogState = { id, failed: true }
        } finally {
            busy = null
        }
    }
</script>

{#if conflict}
    <div class="fixed inset-0 z-work-dialog-recovery flex items-center justify-center bg-black/60 p-4">
        <!-- svelte-ignore a11y_no_noninteractive_element_interactions (keyboard navigation stays inside the dialog) -->
        <div bind:this={panel} tabindex="-1" role="dialog" aria-modal="true" aria-label={copy.title} onkeydown={navigate}
            class="flex max-h-[90dvh] w-full max-w-lg flex-col gap-4 overflow-y-auto rounded-lg border border-darkborderc bg-darkbg p-5 text-textcolor outline-hidden">
            <h2 class="text-lg font-bold">{copy.title}</h2>
            <p class="text-sm text-subtext">{conflict.kind === 'archived-owner' ? copy.archived : copy.unsaved}</p>
            {#if current?.failed || conflict.operationError != null}
                <p role="alert" class="text-sm text-danger-400">{copy.failed}</p>
            {/if}
            {#if confirming}
                <p class="text-sm" role="alert">{copy.discardConfirm}</p>
                <div class="flex flex-wrap gap-2">
                    <SettingButton variant="secondary" disabled={disabled} onclick={() => confirmDiscard(false)}>{language.cancel}</SettingButton>
                    <SettingButton variant="danger" busy={busy === 'discard-covered-edits'} disabled={disabled}
                        onclick={(event) => {
                            if (event.detail > 1) return
                            void act('discard-covered-edits')
                        }}>{copy.discard}</SettingButton>
                </div>
            {:else}
                {#if conflict.canSaveSeparateCopy}
                    <p class="text-sm text-subtext">{copy.copyHelp}</p>
                {/if}
                <div class="flex flex-wrap justify-end gap-2">
                    <SettingButton busy={busy === 'retry'} disabled={disabled} onclick={() => act('retry')}>{language.retry}</SettingButton>
                    {#if conflict.canDiscard}
                        <SettingButton variant="danger" disabled={disabled} onclick={() => confirmDiscard(true)}>{copy.discard}</SettingButton>
                    {/if}
                    {#if conflict.canSaveSeparateCopy}
                        <SettingButton busy={busy === 'save-separate-copy'} disabled={disabled} onclick={() => act('save-separate-copy')}>{copy.saveCopy}</SettingButton>
                    {/if}
                </div>
            {/if}
        </div>
    </div>
{/if}
