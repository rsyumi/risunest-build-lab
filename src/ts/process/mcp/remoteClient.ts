import { DBState } from "src/ts/stores.svelte";
import { MCPClient } from "./mcplib";
import type { NativeMCPClient } from "./nativeMcp";

/** Whether this page holds the connection of the client. */
export function isPageClient(client: unknown): client is MCPClient {
    return client instanceof MCPClient;
}

/** The client of a remote entry. It stores the sign-in of a server that asks for one under the entry. */
export async function openRemoteMCP(entry: string, url: string): Promise<MCPClient | NativeMCPClient> {
    const client = new MCPClient(url);
    client.registerRefreshToken = (arg) => {
        DBState.db.authRefreshes = [
            ...DBState.db.authRefreshes.filter(refresh => refresh.url !== entry),
            { url: entry, ...arg },
        ]
    }
    client.getRefreshToken = async () => {
        return DBState.db.authRefreshes.findLast(refresh => refresh.url === entry);
    }
    return client;
}
