import type { OutputPluginDispatch } from "../request/request";
import { approveLocalMCP, forgetLocalMCPApproval } from './stdioApproval';
import { getCurrentCharacter, getCurrentChat, getDatabase } from "src/ts/storage/database.svelte";
import { assertPersistentMutationAllowed, commitPreparedUnitIntent, peekActiveConversationSession, subscribeActiveConversationViewportSource, waitForNativeGenerationTarget } from "src/ts/storage/persistentDataRuntime.svelte";
import { generatingConversations } from "src/ts/storage/generatingConversationRegistry";
import { MCPClient, type JsonRPC, type MCPTool, type RPCToolCallContent } from "./mcplib";
import { DBState, selectedCharID } from "src/ts/stores.svelte";
import { joinAbortSignals } from "src/ts/abortSignals";
import type { RisuAccessTarget } from "./risuaccess/handler";
import { getModuleMcps } from "../modules";
import { alertError, alertInput, alertNormal } from "src/ts/alert";
import { language } from 'src/lang';
import { v4 } from "uuid";
import { MCPClientLike } from "./internalmcp";
import type { NativeHostCall } from "src/ts/storage/nativeGeneration";
import { isTauriDesktop } from "src/ts/platform"
import { sleep } from "src/ts/util";
import { registeredCustomPluginMCPs } from "./pluginmcp";
import { spawnMCPProcess, writeMCPMessage } from "./stdio";
import { applyNativeMCPOrder, NativeMCPClient, nativeMcpRoute, openNativeStdioMCP, openRemoteMCP, orderNativeMCPs, pageStdio, releaseNativeStdio, releasePageStdio } from "./nativeMcp";

export type MCPToolWithURL = MCPTool & {
    mcpURL: string;
};

export const MCPs:Record<string,MCPClient|MCPClientLike|NativeMCPClient> = {};
export const callOnlyMCPs:Record<string,MCPClient|MCPClientLike|NativeMCPClient> = {};
const callOnlyMCPUrls = [
    'internal:risuai',
]

let nativeSelection: { entries: string[], callOnly: string[] } | undefined
let openingFileMCP: Promise<MCPClientLike> | undefined;

// The active page selection owns the directory grant, including a picker still awaiting a decision.
export function releaseUnselectedFileMCP(selected?: string[]) {
    if (!(openingFileMCP || MCPs['internal:fs']) || (selected ?? getModuleMcps()).includes('internal:fs')) return;
    openingFileMCP = undefined;
    MCPs['internal:fs']?.destroy();
    delete MCPs['internal:fs'];
}

function fileMCP(signal?: AbortSignal): Promise<MCPClientLike> {
    const current = MCPs['internal:fs'];
    if (current instanceof MCPClientLike) return Promise.resolve(current);
    if (openingFileMCP) return openingFileMCP;

    const opening: Promise<MCPClientLike> = import('./filesystemclient').then(async ({ FileSystemClient }) => {
        const assertCurrent = () => {
            signal?.throwIfAborted();
            if (openingFileMCP !== opening) throw new Error('File MCP is no longer selected');
        };
        assertCurrent();
        const client = new FileSystemClient();
        await client.checkHandshake();
        assertCurrent();
        MCPs['internal:fs'] = client;
        return client;
    }).finally(() => {
        if (openingFileMCP === opening) openingFileMCP = undefined;
    });
    openingFileMCP = opening;
    return opening;
}

async function openPageMCP(entry: string, signal?: AbortSignal, target?: RisuAccessTarget): Promise<MCPClientLike | undefined> {
    if (entry === 'internal:fs') return fileMCP(signal);
    let client: MCPClientLike | undefined;
    if (entry.startsWith('plugin:')) client = registeredCustomPluginMCPs.get(entry);
    else if (entry === 'internal:risuai') client = new (await import('./risuaccess')).RisuAccessClient(target);
    else if (entry === 'internal:aiaccess') client = new (await import('./aiaccess')).AIAccessClient();
    else throw new Error('Unsupported page MCP entry');
    signal?.throwIfAborted();
    await client?.checkHandshake();
    return client;
}

// runLLM resolves its tools and triggers from the live selection, including on later rounds.
async function callSelectedAI(client: MCPClientLike, call: Extract<NativeHostCall, { kind: 'mcp', action: 'call' }>,
    target: RisuAccessTarget, signal: AbortSignal) {
    const changed = new AbortController();
    const checkSelection = () => {
        if (getCurrentCharacter()?.chaId !== target.characterId || getCurrentChat()?.id !== target.conversationId) {
            changed.abort(new Error('AI Access conversation changed'));
        }
    };
    checkSelection();
    changed.signal.throwIfAborted();
    const scope = joinAbortSignals([signal, changed.signal]);
    const unsubscribe = subscribeActiveConversationViewportSource(checkSelection);
    const unselect = selectedCharID.subscribe(checkSelection);
    try {
        const beforePlugin = async () => {
            checkSelection();
            scope.signal.throwIfAborted();
        };
        const result = await client.callTool(call.name, call.arguments, { signal: scope.signal, beforePlugin });
        checkSelection();
        scope.signal.throwIfAborted();
        return result;
    } finally {
        unselect();
        unsubscribe();
        scope.dispose();
    }
}

// A generation pins the registration across the initial offer and the owner's later re-list before each call.
export function createNativeMCPDispatch(signal: AbortSignal, origin?: RisuAccessTarget) {
    const target = origin && { characterId: origin.characterId, conversationId: origin.conversationId };
    const slots = new Map<string, { client: MCPClientLike | undefined; listed: boolean }>();
    return async (call: Extract<NativeHostCall, { kind: 'mcp' }>) => {
        signal.throwIfAborted();
        const { entry, action } = call;
        let slot = slots.get(entry);
        if (!slot && action === 'initialize') {
            const client = await openPageMCP(entry, signal, target);
            signal.throwIfAborted();
            slot = { client, listed: false };
            slots.set(entry, slot);
        }
        if (!slot) throw new Error('Page MCP is not initialized');
        const client = slot.client;
        const assertCurrent = () => {
            signal.throwIfAborted();
            if (client && entry.startsWith('plugin:') && registeredCustomPluginMCPs.get(entry) !== client) {
                throw new Error('Plugin MCP is no longer registered');
            }
            if (entry === 'internal:fs' && MCPs[entry] !== client) throw new Error('File MCP is no longer selected');
        };
        assertCurrent();
        if (action === 'initialize') return !!client;
        if (!client) throw new Error('Plugin MCP is no longer registered');
        try {
            if (action === 'list') {
                slot.listed = false;
                const tools = await client.getToolList();
                slot.listed = true;
                return tools;
            }
            if (action !== 'call' || !slot.listed) throw new Error('Page MCP tools have not been listed');
            slot.listed = false;
            if (entry === 'internal:aiaccess' && target) {
                return await callSelectedAI(client, call, target, signal);
            }
            const dispatch = entry === 'internal:aiaccess' || entry === 'internal:risuai' || entry === 'internal:fs'
                ? { signal, beforePlugin: async () => signal.throwIfAborted() } : undefined;
            return await client.callTool(call.name, call.arguments, dispatch);
        } finally {
            assertCurrent();
        }
    };
}

export async function initializeMCPs(additionalMCPs?:string[]) {
    if(isTauriDesktop && !nativeMcpRoute()) await releaseNativeStdio();
    const db = getDatabase()
    const mcpUrls = getModuleMcps()
    if(additionalMCPs && additionalMCPs.length > 0) {
        for(const mcp of additionalMCPs) {
            if(!mcpUrls.includes(mcp)) {
                mcpUrls.push(mcp);
            }
        }
    }
    const callOnlyMCPUrlsThatIsNotInDefault:string[] = [];
    for(const mcp of callOnlyMCPUrls) {
        if(!mcpUrls.includes(mcp)) {
            mcpUrls.push(mcp);
            callOnlyMCPUrlsThatIsNotInDefault.push(mcp);
        }
    }
    releaseUnselectedFileMCP(mcpUrls);
    // Concurrent listings of the same selection can share clients. A different selection supersedes a slow listing.
    const sameEntries = (a: string[], b: string[]) => a.length === b.length && a.every((entry, index) => entry === b[index]);
    if(!nativeMcpRoute()) nativeSelection = undefined;
    else if(!nativeSelection || !sameEntries(nativeSelection.entries, mcpUrls) || !sameEntries(nativeSelection.callOnly, callOnlyMCPUrlsThatIsNotInDefault)) {
        nativeSelection = { entries: mcpUrls, callOnly: callOnlyMCPUrlsThatIsNotInDefault };
    }
    const selection = nativeSelection;
    const nativeOrder = selection ? await orderNativeMCPs(mcpUrls, callOnlyMCPUrlsThatIsNotInDefault) : undefined;
    const assertCurrentSelection = () => {
        if(selection !== nativeSelection || (selection && !nativeMcpRoute())) throw new Error('MCP client changed');
    };
    assertCurrentSelection();
    for (const clients of [MCPs, callOnlyMCPs]) {
        for (const key of Object.keys(clients)) {
            if (key.startsWith('stdio:') && (clients[key] instanceof NativeMCPClient) !== nativeMcpRoute() && !parseStdioEntry(key).url) {
                const previous = clients[key];
                if (!(previous instanceof NativeMCPClient)) await releasePageStdio(key);
                assertCurrentSelection();
                if (clients[key] === previous) delete clients[key];
            }
            if (key.startsWith('plugin:') && clients[key] !== registeredCustomPluginMCPs.get(key)) {
                delete clients[key];
            }
        }
    }
    for(const mcp of mcpUrls) {
        assertCurrentSelection();
        if(!MCPs[mcp]) {

            let mcpUrl = mcp;

            if(mcp.startsWith('internal:')) {
                switch(mcp) {
                    case 'internal:fs':
                        await fileMCP();
                        continue;
                    case 'internal:risuai':
                    case 'internal:aiaccess': {
                        const client = await openPageMCP(mcp);
                        assertCurrentSelection();
                        MCPs[mcp] = client;
                        continue;
                    }
                    case 'internal:googlesearch': {
                        const { GoogleSearchClient } = await import('./googlesearchclient');
                        assertCurrentSelection();
                        MCPs[mcp] = new GoogleSearchClient();
                        break;
                    }
                    case 'internal:graphmem':{
                        const { GraphMemClient } = await import('./graphmem');
                        assertCurrentSelection();
                        MCPs[mcp] = new GraphMemClient();
                        break;
                    }
                    case 'internal:dice':{
                        const { DiceClient } = await import('./dice');
                        assertCurrentSelection();
                        MCPs[mcp] = new DiceClient();
                        break;
                    }
                }

                await MCPs[mcp].checkHandshake();
                continue;
            }

            if(mcp.startsWith('plugin:')){
                const customMCP = registeredCustomPluginMCPs.get(mcp);
                if(customMCP){
                    MCPs[mcp] = customMCP;
                    await MCPs[mcp].checkHandshake();
                    continue;
                }
                continue;
            }
            if(mcp.startsWith('stdio:')){
                const MCPData = parseStdioEntry(mcp);
                if(MCPData.url) {
                    mcpUrl = MCPData.url;
                }
                else if(MCPData.command && MCPData.args) {
                    if(!isTauriDesktop){
                        throw new Error(`Failed to initialize stdio MCP: Error: ${language.mcpDesktopOnly}`);
                    }

                    if(nativeMcpRoute()) {
                        const client = await openNativeStdioMCP(mcp);
                        assertCurrentSelection();
                        if(client) MCPs[mcp] = client;
                        continue;
                    }

                    let stop: (() => Promise<void>) | undefined;
                    let complete: (() => void) | undefined;
                    try {
                        const command = MCPData.command as string;
                        const args: string[] = Array.isArray(MCPData.args) ? MCPData.args : [MCPData.args];
                        const env: Record<string, string> = MCPData.env || {};

                        if (!await approveLocalMCP(MCPData)) continue;

                        const { Command } = await import('@tauri-apps/plugin-shell');
                        await releaseNativeStdio();
                        if(nativeMcpRoute()) throw new Error('MCP client changed');
                        const previous = pageStdio.get(mcp);
                        if (previous) {
                            await previous.ready;
                            if (MCPs[mcp]) continue;
                            throw new Error('MCP client stopped');
                        }
                        const listeners = new Set<(message: JsonRPC) => void | Promise<void>>();
                        const cmd = Command.create(command, args, {
                            env,
                            // Decode non-UTF-8 diagnostics without a shell error event.
                            encoding: 'utf-8'
                        })
                        let gotPong = false;
                        let pingIds: string[] = [];
                        cmd.stdout.on('data', ((line) => {
                            try {
                                const data = JSON.parse(line);
                                if(pingIds.includes(data.id)){
                                    gotPong = true
                                    return
                                }
                                for(const listener of listeners) {
                                    listener(data);
                                }
                            } catch {
                                console.error('Failed to parse MCP JSON');
                            }
                        }))
                        const client = new MCPClient(mcp);
                        const handoff = new AbortController();
                        let stopping: Promise<void> | undefined;
                        let exited = false;
                        const forget = () => {
                            listeners.clear();
                            if (MCPs[mcp] === client) delete MCPs[mcp];
                            if (pageStdio.get(mcp)?.handoff === handoff) pageStdio.delete(mcp);
                        };
                        const closed = () => {
                            exited = true;
                            if (!stopping) handoff.abort();
                            forget();
                        };
                        const failed = () => {
                            if (stopping) return;
                            handoff.abort();
                            void stop?.().catch(() => console.error('Failed to stop stdio MCP'));
                        };
                        cmd.on('close', closed);
                        cmd.on('error', failed);
                        const starting = spawnMCPProcess(command, () => cmd.spawn());
                        stop = () => stopping ??= starting.then(child => exited ? undefined : child.kill(), () => {}).then(forget).catch(() => {
                            stopping = undefined;
                            throw new Error('Failed to stop stdio MCP');
                        });
                        const ready = new Promise<void>(resolve => { complete = resolve });
                        pageStdio.set(mcp, { ready, handoff, stop });
                        const child = await starting;
                        if (stopping || nativeMcpRoute()) throw new Error('MCP client changed');
                        client.customTransport = {
                            signal: handoff.signal,
                            send: async (data) => {
                                await writeMCPMessage(child, data)
                            },
                            addListener: (callback) => {
                                listeners.add(callback);
                            },
                            removeListener: (callback) => {
                                listeners.delete(callback);
                            },
                        }

                        client.onDestroy = () => {
                            void stop?.().catch(() => console.error('Failed to stop stdio MCP'));
                        }

                        //ping-pong before handshake, ensure MCP is ready
                        for(let i=0;i<10;i++){
                            if (handoff.signal.aborted) throw new Error('MCP client stopped');
                            const pingId = v4();
                            pingIds.push(pingId);
                            await writeMCPMessage(child, {
                                jsonrpc: "2.0",
                                id: pingId,
                                method: "ping"
                            })
                            await sleep(1000)
                            if(gotPong || handoff.signal.aborted){
                                break;
                            }
                        }

                        if(!gotPong){
                            throw new Error('MCP did not respond');
                        }

                        if (stopping || nativeMcpRoute()) throw new Error('MCP client changed');
                        await client.checkHandshake();
                        if (handoff.signal.aborted) throw new Error('MCP client stopped');
                        if (stopping || nativeMcpRoute()) throw new Error('MCP client changed');
                        MCPs[mcp] = client;
                        continue
                    }
                    catch (error) {
                        await stop?.().catch(() => {});
                        throw new Error(`Failed to initialize stdio MCP: ${error}`, { cause: error });
                    }
                    finally {
                        complete?.();
                    }
                }
                else {
                    throw new Error('Failed to initialize stdio MCP: Error: MCP JSON does not contain a valid URL');
                }
            }

            const registerRefresh:typeof MCPClient.prototype.registerRefreshToken = (arg) => {
                DBState.db.authRefreshes.push({
                    url: mcp,
                    ...arg
                })
            }

            const getRefresh:typeof MCPClient.prototype.getRefreshToken = async () => {
                return DBState.db.authRefreshes.find(refresh => refresh.url === mcp);
            }

            try {
                
                if(
                    !mcpUrl.startsWith('https://') &&
                    !mcpUrl.startsWith('http://')
                ){
                    throw new Error('Invalid MCP URL');
                }
                    
                const mcpClient = await openRemoteMCP(mcp, mcpUrl, () => {
                    const client = new MCPClient(mcpUrl);
                    client.registerRefreshToken = registerRefresh;
                    client.getRefreshToken = getRefresh;
                    return client;
                });
                await mcpClient.checkHandshake()
                if(selection === nativeSelection) MCPs[mcp] = mcpClient;
            } catch (error) {
                if(mcp.startsWith('stdio:')) console.error('MCP: Failed to initialize remote MCP');
                else console.error(`MCP: Failed to initialize MCP at ${mcp}:`, error);
            }
        }
    }

    assertCurrentSelection();
    for(const key of Object.keys(MCPs)) {
        if(!mcpUrls.includes(key)) {
            MCPs[key].destroy()
            delete MCPs[key];
        }
    }

    for(const mcp of callOnlyMCPUrlsThatIsNotInDefault) {
        if(MCPs[mcp]) {
            callOnlyMCPs[mcp] = MCPs[mcp];
            delete MCPs[mcp];
        }
    }

    if(nativeOrder) applyNativeMCPOrder(MCPs, nativeOrder);
}

export async function getMCPTools(additionalMCPs?:string[], dispatch?: OutputPluginDispatch) {
    dispatch?.signal.throwIfAborted();
    await initializeMCPs(additionalMCPs);
    dispatch?.signal.throwIfAborted();
    const tools:MCPToolWithURL[] = [];
    for(const key of Object.keys(MCPs)) {
        const list = await MCPs[key].getToolList(dispatch);
        dispatch?.signal.throwIfAborted();
        const t = list.map(tool => {
            return {
                ...tool,
                mcpURL: key
            }
        })

        tools.push(...t);
    }
    return tools;
}

export async function getMCPMeta(additionalMCPs?:string[]) {
    await initializeMCPs(additionalMCPs);
    const meta:Record<string, typeof MCPClient.prototype.serverInfo> = {};
    for(const key of Object.keys(MCPs)) {
        meta[key] = MCPs[key].serverInfo
    }
    return meta;
}

export async function callMCPTool(methodName:string, args:any, dispatch?: OutputPluginDispatch):Promise<RPCToolCallContent[]> {
    dispatch?.signal.throwIfAborted();
    await initializeMCPs();
    dispatch?.signal.throwIfAborted();
    const combinedMCPs = {...MCPs, ...callOnlyMCPs};
    for(const key of Object.keys(combinedMCPs)) {
        const tools = await combinedMCPs[key].getToolList(dispatch);
        dispatch?.signal.throwIfAborted();
        const tool = tools.find(t => t.name === methodName);
        if(tool) {
            return await combinedMCPs[key].callTool(methodName, args, dispatch);
        }
    }
    return  [{
        type: 'text',
        text: `Tool ${methodName} not found on any MCP`
    }]
}

//Currently just a wrapper for getMCPTools, but can be extended later for more than MCPs
export async function getTools(dispatch?: OutputPluginDispatch){
    return await getMCPTools(undefined, dispatch);
}

//Currently just a wrapper for callMCPTool, but can be extended later for more than MCPs
export async function callTool(methodName:string, args:any, dispatch?: OutputPluginDispatch) {
    return await callMCPTool(methodName, args, dispatch);
}

function parseStdioEntry(entry: string) {
    try {
        const config = JSON.parse(entry.slice('stdio:'.length));
        if (!config || typeof config !== 'object') throw new Error();
        return config;
    } catch {
        throw new Error('Failed to initialize stdio MCP: Invalid MCP JSON');
    }
}

export async function importMCPModule(){
    const x = await alertInput('Please enter the URL of the MCP module to import:', [
        ['internal:aiaccess', 'LLM Call Client (internal:aiaccess)'],
        ['internal:risuai', 'Risu Access Client (internal:risuai)'],
        ['internal:fs', 'File System Client (internal:fs)'],
        ['internal:googlesearch', 'Google Search Client (internal:googlesearch)'],
        ['internal:dice', 'Dice Tool Client (internal:dice)'],
        ['internal:graphmem', 'Graph Memory Client (internal:graphmem)'],
        ['https://mcp.paypal.com/sse', 'PayPal MCP (https://mcp.paypal.com/sse)'],
        ['https://mcp.linear.app/sse', 'Linear MCP (https://mcp.linear.app/sse)'],
        ['https://rag-mcp-2.whatsmcp.workers.dev/sse', 'OneContext MCP (https://rag-mcp-2.whatsmcp.workers.dev/sse)'],
        ['https://browser.mcp.cloudflare.com/sse', 'Cloudflare Browser MCP (https://browser.mcp.cloudflare.com/sse)'],
        ['https://mcp.deepwiki.com/mcp', 'DeepWiki MCP (https://mcp.deepwiki.com/mcp)'],
    ])

    if(
        !x.startsWith('http://localhost') &&
        !x.startsWith('http://127') &&
        !x.startsWith('https:') &&
        !x.startsWith('internal:') &&
        !x.startsWith('stdio:') &&
        !x.startsWith('plugin:')
    ){
        alertError('Invalid URL');
        return;
    }
    let registered = false
    try {
        if (x.startsWith('stdio:')) {
            const config = parseStdioEntry(x);
            if (!config.url && config.command && config.args) {
                if (!isTauriDesktop) {
                    throw new Error(language.mcpDesktopOnly);
                }
                const confirmed = await approveLocalMCP(config);
                if (!confirmed) return;
            }
        }
        const metas = (await getMCPMeta([x]))
        const meta = metas[x];
        if(!meta) {
            alertError('MCP module not found or invalid URL');
            return;
        }
        const db = getDatabase();
        db.modules.push({
            name: meta.serverInfo.name,
            description: "MCP from " + x,
            mcp: {
                url: x
            },
            id: v4(),
            lorebook: [{
                comment: "MCP Info",
                content: `@@mcp\n\n<MCP Info>Name:${meta.serverInfo.name}\nVersion:${meta.serverInfo.version}\nInst:${meta.instructions ?? 'None'}</MCP Info>`,
                key: '',
                alwaysActive: true,
                secondkey: "",
                insertorder: 0,
                mode: "normal",
                selective: false
            }]
        })
        registered = true
        alertNormal(`MCP module imported successfully!\nName: ${meta.serverInfo.name}`);

    } catch (error) {
        alertError(error)
    } finally {
        // A local command approved for a module that was not added has no owner.
        if (!registered) {
            await forgetLocalMCPApproval(x, getDatabase().modules.flatMap((module) => module.mcp?.url ? [module.mcp.url] : []))
                .catch((error) => console.error('Failed to remove the local MCP approval:', error))
        }
    }
}

export type toolCallData = {
    call: {
        id: string,
        name: string,
        arg: any
    },
    response: RPCToolCallContent[],
}

export interface ToolCallTarget {
    characterId: string
    conversationId: string
    authorityEpoch: number
    ownsReservation(): boolean
    isCurrent(): boolean
}

// A stream can finish a tool after Stop released the send and navigation changed the active chat.
async function recordLateToolCall(target: ToolCallTarget, call: toolCallData) {
    const { characterId, conversationId, authorityEpoch } = target
    assertPersistentMutationAllowed(authorityEpoch)
    let deferred: boolean
    do {
        deferred = false
        // A late receipt must not cancel a newer send. Wait outside the save queue.
        if (!target.ownsReservation()) {
            await new Promise<void>(resolve => generatingConversations.afterRelease(target, resolve))
            assertPersistentMutationAllowed(authorityEpoch)
        }
        const outcome = await waitForNativeGenerationTarget(target)
        assertPersistentMutationAllowed(authorityEpoch)
        if (outcome === 'fenced') return
        await commitPreparedUnitIntent('generation-tool-call', async reader => {
            assertPersistentMutationAllowed(authorityEpoch)
            const stored = await reader.readConversationSelection(characterId, conversationId, ['toolCalls'], [])
            assertPersistentMutationAllowed(authorityEpoch)
            if (!stored) return null
            const records = (stored.fields.toolCalls ?? {}) as Record<string, toolCallData>
            if (Object.hasOwn(records, call.call.id)) return null
            if (!target.ownsReservation() && generatingConversations.snapshot().some(entry =>
                entry.characterId === characterId && entry.conversationId === conversationId)) {
                deferred = true
                return null
            }
            return {
                unitMutations: [{ type: 'set', key: JSON.stringify(['conversation', characterId, conversationId, 'toolCalls']),
                    value: { ...records, [call.call.id]: call } }],
                conversations: [],
            }
        })
        assertPersistentMutationAllowed(authorityEpoch)
    } while (deferred)
}

export async function encodeToolCall(call:toolCallData, target?: ToolCallTarget){
    call.call.id = call.call.id || v4();
    const chat = !target || (target.ownsReservation() && target.isCurrent()) ? getCurrentChat() : undefined
    if (target && (!chat || target.characterId !== getCurrentCharacter()?.chaId || target.conversationId !== chat.id)) {
        await recordLateToolCall(target, call)
    } else if(chat){
        const session = peekActiveConversationSession()
        if (session?.matchesConversation(getCurrentCharacter()?.chaId, chat)) {
            session.recordToolCall(call)
        } else {
            chat.toolCalls ??= {}
            chat.toolCalls[call.call.id] = call
        }
    }
    return `<tool_call>${call.call.id}\uf100${call.call.name}</tool_call>\n\n`;
}

export async function decodeToolCall(text:string):Promise<toolCallData|undefined> {
    text = text.trim();
    if(text.startsWith('<tool_call>')){
        text = text.slice('<tool_call>'.length, 0).trim();
    }
    if(text.endsWith('</tool_call>')){
        text = text.slice(0, -'</tool_call>'.length).trim();
    }
    const [callId, callName] = text.split('\uf100');
    if(!callId) {
        return undefined;
    }
    return getCurrentChat()?.toolCalls?.[callId];
}
