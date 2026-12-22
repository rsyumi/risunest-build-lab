<script lang="ts">
    import { onDestroy } from "svelte";
    import { language } from "src/lang";
    import { ParseMarkdown } from "src/ts/parser/parser.svelte";
    import { latestEvaluation } from "src/ts/text/latestEvaluation";
    import TextAreaInput from "../UI/GUI/TextAreaInput.svelte";
    let input = $state("");
    let output = $state("");
    const run = latestEvaluation()
    onDestroy(run.cancel)
    const onInput = async () => {
        try {
            output = await run(() => ParseMarkdown(input)) ?? output
        } catch (e) {
            output = `${language.error}: ${e}`
        }
    }
</script>

<h2 class="text-4xl text-textcolor my-6 font-black relative">{language.editorText.fullParser}</h2>

<span class="text-textcolor text-lg">{language.input}</span>

<TextAreaInput onInput={onInput} bind:value={input} optimaizedInput={false} />

<span class="text-textcolor text-lg">{language.editorText.html}</span>

<TextAreaInput value={output} />