import { untrack } from 'svelte'
import { getModelInfo } from '../model/modellist'
import { getCurrentCharacter, getEffectivePresetId, type character } from '../storage/database.svelte'
import {
    flushPendingDataLocallyForCheckpoint, peekActiveConversationSession, peekDisplayRecordRevision, peekSelectedConversationAuthority,
} from '../storage/persistentDataRuntime.svelte'
import { DBState } from '../stores.svelte'
import { openDisplayHistory } from './displayHistory'
import { nativeDisplayContext } from './nativeDisplayRender'
import type { CbsConditions, ParseMarkdownRenderContext, simpleCharacterArgument } from './parser.svelte'

/** What the app core displays a text of this message against. Undefined when the message cannot be named. */
export function displayContextFor(
    char: character | simpleCharacterArgument, chatID: number, renderContext: ParseMarkdownRenderContext, conditions: CbsConditions,
) {
    return untrack(() => nativeDisplayContext(char, chatID, renderContext, conditions, getCurrentCharacter(),
        () => getEffectivePresetId(), (characterId, conversationId) => openDisplayHistory({
            captureSelectedConversationAuthority: peekSelectedConversationAuthority, getActiveConversationSession: peekActiveConversationSession,
            peekDisplayRecordRevision, flushPendingDataLocallyForCheckpoint,
        }, characterId, conversationId)))
}

export function displayPluginModel(context: ParseMarkdownRenderContext) {
    return untrack(() => {
        const db = context.scriptContext?.parserContext.database ?? DBState.db
        return typeof db.aiModel === 'string' && db.aiModel.startsWith('pluginmodel:::') ? getModelInfo(db.aiModel, db) : undefined
    })
}
