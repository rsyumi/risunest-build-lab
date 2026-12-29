<script lang="ts">
    import Chats from '../../src/lib/ChatScreens/Chats.svelte'
    import { host } from './zzState.svelte'
    let chats: any = $state()
    $effect(() => { host.instance = chats })
</script>
<Chats bind:this={chats} currentCharacter={host.owner} viewportSource={host.source} bind:hasNewUnreadMessage={host.unread}
    onReroll={() => {}} unReroll={() => {}} currentUsername="User" userIcon="" />
