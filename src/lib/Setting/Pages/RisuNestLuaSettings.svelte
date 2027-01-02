<script lang="ts">
    import { language } from 'src/lang'
    import RisuNestLuaMemory from './RisuNestLuaMemory.svelte'
    import SettingGroup from '../RisuNest/SettingGroup.svelte'
</script>

<SettingGroup id="risunest-lua" title={language.risuNest.lua.title}>
    <RisuNestLuaMemory />
</SettingGroup>
