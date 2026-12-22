import { DBState } from "src/ts/stores.svelte";
import { MCPClient } from "./mcplib";
import type { NativeMCPClient } from "./nativeMcp";

/** The client of a remote entry. It stores the sign-in of a server that asks for one under the entry. */
export async function openRemoteMCP(entry: string, url: string): Promise<MCPClient | NativeMCPClient> {
    const client = new MCPClient(url);
    client.registerRefreshToken = (arg) => {
        DBState.db.authRefreshes.push({
            url: entry,
            ...arg
        })
    }
    client.getRefreshToken = async () => {
        return DBState.db.authRefreshes.find(refresh => refresh.url === entry);
    }
    return client;
}
