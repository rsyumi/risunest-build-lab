<script lang="ts">
    import { onDestroy } from 'svelte'
    import { language } from 'src/lang'
    import { isTauri } from 'src/ts/platform'
    import { DBState, ScriptDisplayRefreshPointer, selectedCharID } from 'src/ts/stores.svelte'
    import { presetEditorDBState } from 'src/ts/storage/presetEditor.svelte'
    import { latestEvaluation } from 'src/ts/text/latestEvaluation'
    import { evaluateText, selectedTextTarget } from 'src/ts/text/textService'
    import { risuChatParser } from 'src/ts/text/webParser'
    import { tokenize } from 'src/ts/tokenizer'
    import { getPersonaPrompt } from 'src/ts/util'
    import { windowedEditorHistory } from '../SideBars/characterEditor'
    import { createEditorHistory } from '../SideBars/editorHistory.svelte'
    import Toggles from '../SideBars/Toggles.svelte'
    import LoadingIndicator from '../UI/GUI/LoadingIndicator.svelte'

    interface Props {
        value: string
        presetEditor?: boolean
    }

    let { value, presetEditor = false }: Props = $props()
    // Opened from the settings window, the preview reads the preset it edits.
    const database = $derived(presetEditor ? presetEditorDBState.db : DBState.db)
    let tokens = $state<number | null>(0)
    let showToggles = $state(false)
    // The app core reads the history it needs itself.
    const history = createEditorHistory(() => isTauri || presetEditor ? null
        : windowedEditorHistory(database, $selectedCharID, value, getPersonaPrompt, 'editor-preview'))

    // Toggles change global chat variables, so the preview follows them.
    function followToggles() {
        try {
            $state.snapshot(DBState.db.globalChatVariables)
        } catch {}
    }

    let evaluated = $state('')
    let failed = $state(false)
    let retries = $state(0)
    const evaluate = latestEvaluation()
    onDestroy(evaluate.cancel)
    $effect(() => {
        if (!isTauri) return
        followToggles()
        $ScriptDisplayRefreshPointer
        $selectedCharID
        retries
        const text = value
        const target = selectedTextTarget(database)
        evaluate(() => evaluateText(text, { target })).then((result) => {
            if (result === undefined) return
            evaluated = result
            failed = false
        }, () => failed = true)
    })

    const parsed = $derived.by(() => {
        if (isTauri) return failed ? null : evaluated
        if (history.pending) return null
        followToggles()
        return risuChatParser(value, { db: database, historyAccess: history.access })
    })

    $effect(() => {
        const text = parsed
        if (text === null) return
        tokenize(text, database)
            .then((count) => { if (text === parsed) tokens = count })
            .catch(() => { if (text === parsed) tokens = null })
    })
</script>

{#if parsed === null}
    <div class="p-4">
        {#if failed || history.failed}
            <div class="flex flex-col items-start gap-3" role="alert">
                <span>{language.error}</span>
                <button class="rounded-lg border border-borderc px-3 py-1.5 hover:bg-darkbg" onclick={() => isTauri ? retries++ : history.retry()}>{language.hypaV3Modal.retry}</button>
            </div>
        {:else}
            <LoadingIndicator label={language.loadingChatData} compact />
        {/if}
    </div>
{:else}
<div class="flex min-h-0 flex-1 flex-col sm:flex-row">
    <div class="flex min-h-0 min-w-0 flex-1 flex-col">
        <div class="min-h-0 flex-1 overflow-y-auto px-4 py-3 text-base leading-relaxed whitespace-pre-wrap wrap-break-word sm:px-5 sm:py-4" data-text-editor-preview>{parsed}</div>
        <div class="flex shrink-0 items-center gap-3 border-t border-darkborderc px-4 py-2 text-sm text-textcolor2 sm:px-5">
            <button
                type="button"
                class="rounded-md px-2.5 py-1 transition-colors duration-200 hover:bg-selected hover:text-textcolor focus:outline-hidden focus-visible:ring-2 focus-visible:ring-selected"
                class:bg-selected={showToggles}
                class:text-textcolor={showToggles}
                aria-pressed={showToggles}
                onclick={() => (showToggles = !showToggles)}
            >{language.customPromptTemplateToggle}</button>
            <span>{language.tokens}: {tokens ?? '?'}</span>
        </div>
    </div>
    {#if showToggles}
        <div class="max-h-[45%] shrink-0 overflow-y-auto border-t border-darkborderc p-4 sm:max-h-none sm:w-80 sm:border-t-0 sm:border-l">
            <Toggles noContainer presetDatabase={database} editorPreview />
        </div>
    {/if}
</div>
{/if}
