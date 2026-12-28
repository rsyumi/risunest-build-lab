<script lang="ts">
    import XIcon from '@lucide/svelte/icons/x'
    import { language } from 'src/lang'
    import { leftFollowUps, type LeftFollowUp } from 'src/ts/process/leftFollowUps'
    import { DBState, selectedCharID } from 'src/ts/stores.svelte'

    const SHOWN_MS = 10_000

    const names: Record<LeftFollowUp, () => string> = {
        speech: () => language.modelSettings.speech,
        continue: () => language.risuNest.leftFollowUps.autoContinue,
        resend: () => language.triggerEffectSendAI,
        image: () => language.imageGeneration,
        suggestions: () => language.autoSuggest,
        multisend: () => '/multisend',
        autopilot: () => language.editorText.autopilot,
    }
    const elsewhere = $derived.by(() => {
        const character = DBState.db.characters[$selectedCharID]
        return character?.chaId !== $leftFollowUps?.characterId || character?.chats[character.chatPage]?.id !== $leftFollowUps?.conversationId
    })

    $effect(() => {
        if (!$leftFollowUps) return
        let timer: ReturnType<typeof setTimeout> | undefined
        // The time that the app is hidden does not count.
        const restart = () => {
            clearTimeout(timer)
            if (document.visibilityState === 'visible') timer = setTimeout(() => leftFollowUps.set(null), SHOWN_MS)
        }
        restart()
        document.addEventListener('visibilitychange', restart)
        return () => {
            clearTimeout(timer)
            document.removeEventListener('visibilitychange', restart)
        }
    })
</script>

{#if $leftFollowUps}
    <section role="status" class="risunest-ui risunest-notice rounded-lg border border-darkborderc bg-darkbg p-3 break-keep text-textcolor shadow-lg" data-left-follow-ups>
        <div class="flex items-start gap-2">
            <div class="min-w-0 flex-1">
                {#if elsewhere}<p class="font-semibold wrap-anywhere">{$leftFollowUps.name}</p>{/if}
                <p class="wrap-anywhere text-sm" class:mt-1={elsewhere}>{language.risuNest.leftFollowUps.notice.replace('{0}', $leftFollowUps.items.map(item => names[item]()).join(', '))}</p>
            </div>
            <button type="button" class="-mr-2 -mt-2 flex size-10 shrink-0 items-center justify-center rounded-md text-subtext transition-colors hover:bg-selected hover:text-textcolor" aria-label={language.close} title={language.close} onclick={() => leftFollowUps.set(null)}><XIcon size={18} aria-hidden="true" /></button>
        </div>
    </section>
{/if}
