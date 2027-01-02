<script lang="ts">
    interface Props {
        checked: boolean
        mixed?: boolean
        label: string
        /** Shows the label beside the box. */
        labelled?: boolean
        className?: string
        inert?: boolean
        onChange: () => void
    }

    let { checked, mixed = false, label, labelled = false, className = '', inert = false, onChange }: Props = $props()
</script>

<label class="risu-check flex shrink-0 cursor-pointer items-center gap-2.5 {className}" {inert}>
    <input type="checkbox" class="peer sr-only" {checked} indeterminate={mixed} aria-label={labelled ? undefined : label} onchange={onChange}>
    <span class="w-5 h-5 min-w-5 min-h-5 rounded-check border-2 border-darkborderc flex justify-center items-center risu-check-box {checked || mixed ? 'bg-primary-500 border-primary-500 text-primary-foreground' : 'bg-darkbutton'} peer-focus-visible:ring-2 peer-focus-visible:ring-borderc transition-colors duration-200" aria-hidden="true">
        {#if checked || mixed}
            <svg xmlns="http://www.w3.org/2000/svg" fill="none" viewBox="0 0 24 24" stroke="currentColor" class="w-3 h-3">
                <path stroke-linecap="round" stroke-linejoin="round" stroke-width="3" d={checked ? 'M5 13l4 4L19 7' : 'M5 12h14'} />
            </svg>
        {/if}
    </span>
    {#if labelled}<span>{label}</span>{/if}
</label>
