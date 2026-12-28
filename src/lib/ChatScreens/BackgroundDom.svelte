<script lang="ts">
    import { routesDisplayNatively } from 'src/ts/parser/nativeDisplayRouting'
    import { risuChatParser } from 'src/ts/text/webParser'
    import { type character } from 'src/ts/storage/database.svelte'
    import { DBState } from 'src/ts/stores.svelte'
    import { moduleBackgroundEmbedding, ReloadGUIPointer, ScriptDisplayRebuildPointer, ScriptDisplayRefreshPointer, selIdState } from 'src/ts/stores.svelte'
    import DeferredMarkdown from 'src/lib/UI/DeferredMarkdown.svelte'
    import LiveDisplayParserBoundary from './LiveDisplayParserBoundary.svelte'

    let backgroundHTML = $derived(DBState.db?.characters?.[selIdState.selId]?.backgroundHTML)
    let currentChar: character = $derived(DBState.db?.characters?.[selIdState.selId])
    let backgroundRoot = $state<HTMLElement>()
</script>

{#if backgroundHTML || $moduleBackgroundEmbedding}
    {#if selIdState.selId > -1}
        {#key currentChar?.chaId}
            <div class="absolute top-0 left-0 w-full h-full" bind:this={backgroundRoot}>
                <LiveDisplayParserBoundary
                    source={(backgroundHTML || '') + '\n' + ($moduleBackgroundEmbedding || '')}
                    character={currentChar}
                    refreshRevision={$ReloadGUIPointer + $ScriptDisplayRefreshPointer}
                    preservePendingContent
                    parseFirst
                    trackDisplayRender
                >
                    {#snippet children(signal, projection)}
                        <DeferredMarkdown
                            data={projection?.parsedSource ?? (routesDisplayNatively('') ? '' : risuChatParser(
                                (backgroundHTML || '') + '\n' + ($moduleBackgroundEmbedding || ''),
                                projection ? {
                                    ...projection.context.parserContext,
                                    db: projection.context.parserContext.database,
                                    chara: projection.context.parserContext.character,
                                } : { chara: currentChar },
                            ))}
                            root={backgroundRoot}
                            character={currentChar}
                            mode="back"
                            {signal}
                            scriptContext={projection?.context}
                            rebuildRevision={$ScriptDisplayRebuildPointer}
                            preservePendingContent
                            trackDisplayRender
                        />
                    {/snippet}
                </LiveDisplayParserBoundary>
            </div>
        {/key}
    {/if}
{/if}
