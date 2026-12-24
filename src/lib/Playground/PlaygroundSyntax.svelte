<script lang="ts">
    import TextAreaInput from "../UI/GUI/TextAreaInput.svelte";
    import { latestEvaluation } from 'src/ts/text/latestEvaluation';
    import { evaluateText } from 'src/ts/text/textService';
    import { language } from 'src/lang';
    import { sleep } from 'src/ts/util';
    let input = $state("");
    let output = $state("");
    const run = latestEvaluation()
    const onInput = async () => {
        try {
            await sleep(1)
            const result = await run(() => evaluateText(input, { consistantChar: true }))
            if (result !== undefined) output = result
        } catch (e) {
            output = `${language.error}: ${e}`
        }
    }
</script>

<h2 class="text-4xl text-textcolor my-6 font-black relative">{language.syntax}</h2>

<span class="text-textcolor text-lg">{language.input}</span>

<TextAreaInput highlight onInput={onInput} bind:value={input} optimaizedInput={false} />

<span class="text-textcolor text-lg">{language.editorText.result}</span>

<TextAreaInput value={output} />