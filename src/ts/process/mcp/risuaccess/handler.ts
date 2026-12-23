import { language } from 'src/lang'
import { alertConfirm } from 'src/ts/alert'
import { MCPToolHandler } from '../mcplib'

export type RisuAccessTarget = Readonly<{ characterId: string, conversationId: string }>

export abstract class RisuAccessHandler extends MCPToolHandler {
  constructor(protected readonly signal?: AbortSignal, protected readonly target?: RisuAccessTarget) {
    super()
  }

  protected async promptAccess(tool: string, action: string) {
    this.signal?.throwIfAborted()
    const approved = await alertConfirm(language.mcpAccessPrompt.replace('{{tool}}', tool).replace('{{action}}', action))
    this.signal?.throwIfAborted()
    return approved
  }
}
