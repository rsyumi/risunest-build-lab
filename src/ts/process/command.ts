import { refuseGenerationWhilePluginsWait } from '../plugins/pluginStartupRefusal'
import { get } from "svelte/store";
import { getCurrentCharacter, getCurrentChat, getDatabase, setCurrentChat, setDatabase } from "../storage/database.svelte";
import { selectedCharID } from "../stores.svelte";
import { alertInput, alertMd, alertNormal, alertSelect } from "../alert";
import { sayTTS } from "./tts";
import { isTauri } from "../platform";
import { hasCbsSyntax } from "../parser/cbsSyntax";
import { risuChatParser } from "../text/webParser";
import { sendChat } from "./index.svelte";
import { runTriggerCommandInTypeScript } from "./interactionFallback";
import { setSelectedChatVariable } from './selectedChatVariables'
import {
    getActiveConversationSession,
    getPersistentNavigationGeneration,
    getPersistentStorageAuthorityEpoch,
} from '../storage/persistentDataRuntime.svelte'
import type { ActiveConversationPin } from '../storage/activeConversationSession'
import type { ConversationOperationContext } from './conversationOperationContext'
import type { OutputScriptConversation } from './outputScriptConversation'
import type { GenerationReservation } from './generationState'
import { ConversationSessionInactiveError } from '../storage/activeConversationSession'
import {
    appendConversationComment,
    appendConversationMessage,
    captureConversationMutationTarget,
    cutConversationMessages,
    isConversationMutationTargetCurrent,
    rebindConversationMutationTarget,
    refreshConversationMutationTarget,
    resetConversationWithMessage,
    retainConversationDeleteSlice,
} from '../conversationMutations'

export interface CommandGeneration {
    signal: AbortSignal
    reservation: GenerationReservation
    /** Runs what reads or edits the messages in the page over the complete conversation; null once it was left. Unset where that is already loaded. */
    withCompleteConversation?<T>(run: () => Promise<T>): Promise<T | null>
}

const messageCommands = ['send', 'sendas', 'comment', 'cut', 'del', 'multisend']

export async function processMultiCommand(
    command: string,
    conversationOperation?: ConversationOperationContext,
    generation?: CommandGeneration,
    outputConversation?: OutputScriptConversation,
    source?: 'composer',
) {
    let pipe = ''
    const splited:string[] = []
    let lastIndex = 0
    let quoteDepth = false
    for(let i = 0; i<command.length; i++){
        const char = command[i]
        if(char === '"'){
            quoteDepth = !quoteDepth
        }
        else if(char === '|' && quoteDepth === false){
            splited.push(command.slice(lastIndex, i))
            lastIndex = i+1
        }
    }
    splited.push(command.slice(lastIndex))
    console.log(splited)
    for(let i = 0; i<splited.length; i++){
        if (generation?.signal.aborted) return pipe
        outputConversation?.requireActive()
        const part = splited[i].trim()
        const run = () => processCommand(part, pipe, conversationOperation, generation, outputConversation, source)
        // A command of a script that runs in the page has the conversation of that script.
        const complete = source === 'composer' && !conversationOperation && !outputConversation && generation?.withCompleteConversation
        const result = complete && messageCommands.includes(commandParser(part, pipe).commandName) ? await complete(run) : await run()
        if (result === null) throw new ConversationSessionInactiveError()
        console.log(pipe)
        if(result === false){
            return false
        }
        else{
            pipe = result
        }
    }
    return pipe
}


async function processCommand(
    command: string,
    pipe: string,
    conversationOperation?: ConversationOperationContext,
    generation?: CommandGeneration,
    outputConversation?: OutputScriptConversation,
    source?: 'composer',
): Promise<false | string> {
    let db = getDatabase()
    let currentChar = db.characters[get(selectedCharID)]
    let currentChat = currentChar.chats[currentChar.chatPage]
    // /trigger can run against an output window while the selected chat contains only metadata.
    let mutationTarget: ReturnType<typeof captureConversationMutationTarget>
    const getMutationTarget = () => mutationTarget ??= captureConversationMutationTarget(
        currentChar,
        currentChat,
        getActiveConversationSession(),
    )
    const mutationTargetIsCurrent = () => {
        if (generation?.signal.aborted) return false
        const currentDatabase = getDatabase()
        const currentIndex = get(selectedCharID)
        const character = currentDatabase.characters[currentIndex]
        return isConversationMutationTargetCurrent(
            getMutationTarget(),
            character,
            character?.chats[character.chatPage],
            getActiveConversationSession(),
        )
    }
    const refreshMutationTarget = (rebind?: { characterId: string, conversationId: string | undefined }) => {
        const currentDatabase = getDatabase()
        const currentIndex = get(selectedCharID)
        const character = currentDatabase.characters[currentIndex]
        const refreshedTarget = refreshConversationMutationTarget(
            getMutationTarget(),
            character,
            character?.chats[character.chatPage],
            getActiveConversationSession(),
        ) ?? (rebind && rebindConversationMutationTarget(
            rebind, character, character?.chats[character.chatPage], getActiveConversationSession(),
        ))
        if (!refreshedTarget) return false
        mutationTarget = refreshedTarget
        return true
    }
    let {commandName, arg, namedArg} = commandParser(command, pipe)

    if(!arg){
        arg = pipe
    }

    const namedArgKeys = Object.keys(namedArg)
    // A command of a running script reads and writes through the conversation that script holds.
    const fromComposer = source === 'composer' && !conversationOperation && !outputConversation
    if (isTauri && fromComposer) {
        const values = [arg, ...namedArgKeys.map(key => namedArg[key])]
        if (values.some(hasCbsSyntax)) {
            const { evaluateTexts } = await import('../text/textService')
            const [text, ...named] = await evaluateTexts(values.map(text => ({ text })))
            if (generation?.signal.aborted) return pipe
            db = getDatabase()
            const character = db.characters[get(selectedCharID)]
            const chat = character?.chats[character.chatPage]
            if (character?.chaId !== currentChar.chaId || chat?.id !== currentChat.id) throw new ConversationSessionInactiveError()
            currentChar = character
            currentChat = chat
            arg = text.text
            namedArgKeys.forEach((key, index) => { namedArg[key] = named[index].text })
        }
    } else {
        const options = { chara: currentChar.type === 'character' ? currentChar : null }
        arg = risuChatParser(arg, options)
        for(const key of namedArgKeys) namedArg[key] = risuChatParser(namedArg[key], options)
    }

    switch(commandName){
        //STScript compatibility commands
        case 'input':{
            pipe = await alertInput(arg)
            return pipe
        }
        case 'echo':
        case 'popup':{
            alertNormal(arg)
            return pipe
        }
        case 'pass':{
            pipe = arg
            return pipe
        }
        case 'buttons': {
            if(namedArg.labels){
                try {
                    const JSONLabels = JSON.parse(namedArg.labels)
                    if(Array.isArray(JSONLabels)){
                        pipe = await alertSelect(JSONLabels)
                    }
                } catch (error) {}
            }
            return pipe
        }
        case 'setinput': {
            //NOT IMPLEMENTED
            return false
        }
        case 'speak': {
            if(currentChar.type === 'character'){
                await sayTTS(currentChar, arg)
                return pipe
            }

            return pipe
        }
        case 'send': {
            appendConversationMessage(getMutationTarget(), {
                role: "user",
                data: arg
            })
            setDatabase(db)
            return pipe
        }
        case 'sendas': {
            //name not implemented
            appendConversationMessage(getMutationTarget(), {
                role: "char",
                data: arg
            })
            setDatabase(db)
            return pipe
        }
        case 'comment': {
            //works differently, but its close enough
            const addition = `<Comment>\n${arg}\n</Comment>`
            appendConversationComment(getMutationTarget(), addition)
            setDatabase(db)
            return pipe
        }
        case 'cut':{
            cutConversationMessages(getMutationTarget(), arg)
            setDatabase(db)
            return pipe
        }
        case 'del': {
            retainConversationDeleteSlice(getMutationTarget(), arg)
            if(!isNaN(parseInt(arg))) setDatabase(db)
            return pipe
        }
        case 'len':{
            try {
                const parsed = JSON.parse(arg)
                if(Array.isArray(parsed)){
                    pipe = parsed.length.toString()
                }
            } catch (error) {}
            return pipe
        }
        case 'multisend':{
            if (refuseGenerationWhilePluginsWait()) return pipe
            const splited = arg.split('|||')
            let clearMode = false
            if(splited[0] && splited[0].trim() === 'clear'){
                clearMode = true
                splited.shift()
            }
            const composer = source === 'composer' && generation
            const owner = composer && {
                characterId: currentChar.chaId,
                conversationId: currentChat.id,
                navigation: getPersistentNavigationGeneration(),
                authority: getPersistentStorageAuthorityEpoch(),
            }
            const ownerIsCurrent = () => !owner || (composer && composer.reservation.isCurrent() &&
                getPersistentNavigationGeneration() === owner.navigation &&
                getPersistentStorageAuthorityEpoch() === owner.authority)
            let replacementPin: ActiveConversationPin | undefined
            try {
                for(const e of splited){
                    if (generation?.signal.aborted) return pipe
                    if (!ownerIsCurrent() || !mutationTargetIsCurrent()) return false
                    const message = { role: 'user', data: e } as const
                    if(clearMode) resetConversationWithMessage(getMutationTarget(), message)
                    else appendConversationMessage(getMutationTarget(), message)
                    if (!refreshMutationTarget()) return false
                    const previousSession = mutationTarget.session
                    const completed = generation ? await sendChat({
                        signal: generation.signal,
                        nativeIntent: composer ? 'ordinary' : undefined,
                    }, generation.reservation) : await sendChat()
                    if (!ownerIsCurrent() || !refreshMutationTarget(completed && owner ? owner : undefined)) return false
                    if (mutationTarget.session !== previousSession) {
                        replacementPin?.release()
                        replacementPin = mutationTarget.session?.acquirePin('compatibility')
                    }
                }
                return ''
            } finally {
                replacementPin?.release()
            }
        }
        case 'setvar':{
            setSelectedChatVariable(namedArg['key'], arg)
            return ''
        }
        case 'addvar':{
            const db = getDatabase()
            const char = db.characters[get(selectedCharID)]
            const value = char.chats[char.chatPage].scriptstate?.['$' + namedArg['key']]
            setSelectedChatVariable(namedArg['key'], (Number(value) + Number(arg)).toString())
            return ''
        }
        case 'getvar':{
            const db = getDatabase()
            const selectedChar = get(selectedCharID)
            const char = db.characters[selectedChar]
            const chat = char.chats[char.chatPage]
            pipe = chat.scriptstate?.['$' + namedArg['key']]?.toString() ?? 'null'
            return pipe
        }
        case 'test_lorebook':{
            const { activateLore } = await import('../text/textService')
            const p = await activateLore()
            console.log(p)
            alertNormal(p.actives.map((e)=>e.prompt).join('§'))
            return JSON.stringify(p)
        }
        case 'trigger':{
            if (fromComposer) {
                const { runTriggerCommand } = await import('./nativeInteraction')
                await runTriggerCommand(arg, generation)
            } else {
                await runTriggerCommandInTypeScript(arg, { conversationOperation, outputConversation, generation })
            }
            if (generation?.signal.aborted) return pipe
            return
        }
        case '?':{
            alertMd(`
            # /input [text]
            - Show input dialog
            - Return input text
            - Example: /input Hello World
            # /echo [text]
            - Show alert dialog
            - Return input text
            - Example: /echo Hello World
            # /popup [text]
            - Show alert dialog
            - Return input text
            - Example: /popup Hello World
            # /pass [text]
            - Return input text
            - Example: /pass Hello World
            # /buttons [labels]
            - Show select dialog
            - Return selected label
            - Example: /buttons Yes§No
            # /speak [text]
            - Speak text
            - Example: /speak Hello World
            # /send [text]
            - Send text to chat
            - Example: /send Hello World
            # /sendas [text]
            - Send text to chat as character
            - Example: /sendas Hello World
            # /comment [text]
            - Add comment to chat
            - Example: /comment Hello World
            # /cut [index]
            - Cut chat message
            - Example: /cut 1
            # /del [size]
            - Delete chat message
            - Example: /del 1
            # /len [array]
            - Return length of array
            - Example: /len Hello§World
            # /setvar key=[key] [value]
            - Set variable
            - Example: /setvar key=hello world
            # /addvar key=[key] [value]
            - Add value to variable
            - Example: /addvar key=damage 10
            # /getvar key=[key]
            - Get variable
            - Example: /getvar key=damage
            # /trigger [name]
            - Run trigger
            # /?
            - Show help
            `)
            return 'help'
        }


    }
    return false
}


function commandParser(command:string, pipe:string){
    if(command.startsWith('/')){
        command = command.slice(1)
    }
    const sliced = command.split(' ').filter((e)=>e!='')
    const commandName = sliced[0]
    let argArray:string[] = []
    let namedArg:{[key:string]:string} = {}
    for(let i = 1; i<sliced.length; i++){
        if(sliced[i].includes('=')){
            const [key, value] = sliced[i].split('=')
            namedArg[key] = value
        }
        else{
            argArray.push(sliced[i])
        }
    }
    const arg = argArray.join(' ')
        .replace('{{pipe}}', pipe) //STScript compatibility
        .replace('{{slot}}', pipe) //Risu default
    return {commandName, arg, namedArg}

}
