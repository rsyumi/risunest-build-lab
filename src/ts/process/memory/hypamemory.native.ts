import { invoke } from '@tauri-apps/api/core'
import { getDatabase } from 'src/ts/storage/database.svelte'
import { startNativeEmbeddingHost } from '../nativePluginHost'
import { localModels } from './localModels'
import type { HypaModel, memoryVector, VectorArray } from './hypamemory'

export { localModels }

type Reply =
    | { scored: [text: string | null, score: number | null][] }
    | { vectors: (number[] | null)[] }
    | 'prepared'
    | { failed: { message: string, thrownText: boolean } }
    | 'cancelled'

/** Embeds and ranks in native, with the settings of this page and the cache a Send uses. */
export class HypaProcesser {
    signal?: AbortSignal
    oaikey: string
    /** Stays empty. Native holds the vectors of a search. */
    vectors: memoryVector[]
    model: HypaModel
    customEmbeddingUrl: string
    customKey: string
    customModel: string
    private documents: string[] = []

    constructor(model: HypaModel | 'auto' = 'auto', customEmbeddingUrl?: string) {
        this.vectors = []
        const db = getDatabase()
        this.model = model === 'auto' ? db.hypaModel || 'MiniLM' : model
        this.customEmbeddingUrl = customEmbeddingUrl?.trim() || db.hypaCustomSettings?.url?.trim() || ''
        // Kept with the URL, since settings changed later can belong to another server.
        this.customKey = db.hypaCustomSettings?.key?.trim() || ''
        this.customModel = db.hypaCustomSettings?.model?.trim() || ''
    }

    async embedDocuments(texts: string[]): Promise<VectorArray[]> {
        return texts.length ? await this.getEmbeds(texts, 'document') : []
    }

    async getEmbeds(input: string[] | string, inputType: 'query' | 'document' = 'query'): Promise<VectorArray[]> {
        const reply = await this.ask({ texts: input, purpose: inputType })
        if (reply === 'prepared' || !('vectors' in reply)) throw new Error('Invalid native embedding reply')
        const local = Object.hasOwn(localModels.models, this.model)
        return reply.vectors.map(vector => local && vector ? Float32Array.from(vector) : vector)
    }

    /** Embeds the texts into the cache, which every search of them reads. A failure adds none. */
    async addText(texts: string[]) {
        if (!texts.length) return
        const added = [...texts]
        const reply = await this.ask({ documents: added })
        if (reply !== 'prepared') throw new Error('Invalid native embedding reply')
        this.documents = this.documents.concat(added)
    }

    async similaritySearch(query: string) {
        return (await this.similaritySearchScored(query)).map(result => result[0])
    }

    async similaritySearchScored(query: string): Promise<[string, number][]> {
        const reply = await this.ask({ documents: this.documents, query })
        if (reply === 'prepared' || !('scored' in reply)) throw new Error('Invalid native embedding reply')
        return reply.scored.map(([text, score]) => [text ?? undefined, score ?? NaN])
    }

    similarityCheck(query1: number[], query2: number[]) {
        return query1.reduce((dot, value, index) => dot + value * query2[index], 0)
    }

    private async ask(input: { documents: string[], query?: string } | { texts: string[] | string, purpose: string }) {
        const { signal } = this
        signal?.throwIfAborted()
        const db = getDatabase()
        const operation = crypto.randomUUID()
        const settings = {
            hypaModel: this.model,
            supaMemoryKey: this.oaikey?.trim() || db.supaMemoryKey,
            voyageApiKey: db.voyageApiKey,
            hypaCustomSettings: { url: this.customEmbeddingUrl, key: this.customKey, model: this.customModel },
        }
        const host = startNativeEmbeddingHost(operation, signal)
        try {
            const reply = await invoke<Reply>('native_embedding_search', { request: { operation, settings, input: JSON.stringify(input) } })
            signal?.throwIfAborted()
            if (reply === 'cancelled') throw host.failure() ?? new Error('Embedding was cancelled')
            if (reply !== 'prepared' && 'failed' in reply) throw reply.failed.thrownText ? reply.failed.message : new Error(reply.failed.message)
            return reply
        } finally {
            host.stop()
        }
    }
}
