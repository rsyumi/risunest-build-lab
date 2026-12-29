import type { OpenAIChat } from "./index.svelte";
import type { character } from "../storage/database.svelte";
import { splitExampleMessages } from "./exampleMessageSplit";
import { risuChatParser } from "./scripts";

export function exampleMessage(char:character, userName:string):OpenAIChat[]{
    return splitExampleMessages(char).map((r) => {
        return {
            role: r.role,
            content: risuChatParser(r.content, {chara: char}),
            name: r.name,
            memo: r.memo
        }
    })
}