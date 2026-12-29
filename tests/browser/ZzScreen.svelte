<script lang="ts">
    import Chats from '../../src/lib/ChatScreens/Chats.svelte'
    import { host } from './zzState.svelte'
    let chats: any = $state()
    $effect(() => { host.instance = chats })
</script>
{#if host.open}
    <div class="h-full w-full flex flex-col">
        <div style="height: {host.header}px; flex: none"></div>
        <div style="flex: 1 1 0" class="min-h-0 w-full flex flex-col-reverse overflow-y-auto relative default-chat-screen" data-zz-list
            onscroll={() => { if (host.instance?.isAtBottom() ?? true) host.unread = false }}>
            <div class="mt-2 mb-2 flex items-stretch w-full"><div style="height:44px;width:100%" data-zz-composer></div></div>
            <Chats bind:this={chats} currentCharacter={host.owner} viewportSource={host.source} parserProjectionResolver={host.resolver} bind:hasNewUnreadMessage={host.unread}
                onReroll={() => {}} unReroll={() => {}} currentUsername="User" userIcon="" />
        </div>
    </div>
{/if}
