import type {
    BlobMetadata,
    BlobStore,
    BlobWriteMetadata,
    NewInlayImageInput,
} from './blobStore'
import {
    createCompleteAssetRepositoryBlobStore,
    ConditionalAssetWriteConflictError,
    type AssetObjectUrlResolver,
    type CompleteAssetRepositoryBlobStore,
    type DurableAssetWriteSessionFactory,
    type NewInlayImageEncoder,
    type PreparedCompleteAssetWrite,
    type RemoteAssetReader,
} from './assetRepository'
import { hashPayloadBytes, type ImmutablePayloadCas } from './payloadCas'
import { readCurrentRevision, RevisionConflictError, type PersistentDataStore, type AssetAlias } from './persistentDataStore'
import type { PersistentStorageAuthority } from './persistentStorageAuthority'

export function createNativeAssetBlobStore(input: {
    imageGeometry?: import('./imageGeometry').ImageGeometryStore
    remote?: RemoteAssetReader
    store: PersistentDataStore
    cas: ImmutablePayloadCas
    objectUrls: AssetObjectUrlResolver
    newInlayImages: NewInlayImageEncoder
    writeSessions: DurableAssetWriteSessionFactory
}): CompleteAssetRepositoryBlobStore {
    return createCompleteAssetRepositoryBlobStore({
        imageGeometry: input.imageGeometry,
        remote: input.remote,
        store: input.store,
        cas: input.cas,
        objectUrls: input.objectUrls,
        newInlayImages: input.newInlayImages,
        writeSessions: input.writeSessions,
    })
}

export interface StagedRuntimeAssetWrite {
    readonly prepared: PreparedCompleteAssetWrite
}

export type RuntimeAssetRepositoryDispatcher = BlobStore &
    Required<Pick<BlobStore, 'putNewInlayImage'>> & {
        prepareSelectedAsset?: CompleteAssetRepositoryBlobStore['prepareSelectedAsset']
        stagePut(
            key: string,
            ownedData: Uint8Array,
            metadata: BlobWriteMetadata,
            verifyContent?: boolean,
        ): Promise<StagedRuntimeAssetWrite>
        stageNewInlayImage(
            key: string,
            ownedData: Uint8Array,
            input: NewInlayImageInput,
        ): Promise<StagedRuntimeAssetWrite>
        activateStagedWrite(staged: StagedRuntimeAssetWrite, expectedAlias?: AssetAlias): Promise<BlobMetadata>
        abortStagedWrite(staged: StagedRuntimeAssetWrite): Promise<void>
    }

export interface StorageOnlyMutationCoordinator {
    getStorageAuthorityEpoch(): number
    runStorageOnlyMutation(
        operation: (expectedRevision: number) => Promise<number>,
    ): Promise<void>
}

export function createCoordinatorOwnedAssetBlobStore(
    store: RuntimeAssetRepositoryDispatcher,
    authority: PersistentStorageAuthority,
    runtime: StorageOnlyMutationCoordinator,
): BlobStore {
    const invocationTails = new Map<string, Promise<void>>()
    const reserveInvocation = (key: string) => {
        const previous = invocationTails.get(key) ?? Promise.resolve()
        let releaseOwn!: () => void
        const own = new Promise<void>((resolve) => { releaseOwn = resolve })
        const tail = previous.then(() => own)
        invocationTails.set(key, tail)
        return {
            previous,
            release() {
                releaseOwn()
                void tail.then(() => {
                    if (invocationTails.get(key) === tail) invocationTails.delete(key)
                })
            },
        }
    }
    const mutate = async <T>(
        key: string,
        operation: () => Promise<T>,
        expectedAuthorityEpoch?: number,
    ): Promise<T> => {
        let result!: T
        let operationFailure: { error: unknown } | null = null
        await runtime.runStorageOnlyMutation((expectedRevision) =>
            authority.gate.runKeyedWrite(key, async () => {
                const before = await readCurrentRevision(authority.rawStore)
                if (before !== expectedRevision) {
                    throw new RevisionConflictError(expectedRevision, before)
                }
                if (
                    expectedAuthorityEpoch !== undefined
                    && runtime.getStorageAuthorityEpoch() !== expectedAuthorityEpoch
                ) {
                    throw new Error(
                        'Asset storage authority changed before staged write activation',
                    )
                }
                try {
                    result = await operation()
                } catch (error) {
                    operationFailure = { error }
                }
                try {
                    return await readCurrentRevision(authority.rawStore)
                } catch (error) {
                    if (!operationFailure) throw error
                    throw new AggregateError(
                        [operationFailure.error, error],
                        `Asset mutation and revision read failed for ${key}`,
                    )
                }
            }))
        if (operationFailure) throw operationFailure.error
        return result
    }
    const stageInInvocationOrder = async <T>(
        key: string,
        prepare: () => ReturnType<RuntimeAssetRepositoryDispatcher['stagePut']>,
        beforeActivate?: () => Promise<void> | void,
        expectedAuthorityEpoch = runtime.getStorageAuthorityEpoch(),
    ): Promise<T> => {
        const invocation = reserveInvocation(key)
        let staged: StagedRuntimeAssetWrite | undefined
        try {
            staged = await prepare()
            await invocation.previous
            try {
                return await mutate(
                    key,
                    async () => {
                        await beforeActivate?.()
                        return store.activateStagedWrite(staged!) as Promise<T>
                    },
                    expectedAuthorityEpoch,
                )
            } catch (error) {
                try {
                    await store.abortStagedWrite(staged)
                } catch (abortError) {
                    throw new AggregateError(
                        [error, abortError],
                        `Staged asset write and cleanup failed for ${key}`,
                    )
                }
                throw error
            }
        } finally {
            invocation.release()
        }
    }
    const mutateInInvocationOrder = async <T>(
        key: string,
        operation: () => Promise<T>,
    ): Promise<T> => {
        const invocation = reserveInvocation(key)
        const expectedAuthorityEpoch = runtime.getStorageAuthorityEpoch()
        try {
            await invocation.previous
            return await mutate(key, operation, expectedAuthorityEpoch)
        } finally {
            invocation.release()
        }
    }
    const coordinated: BlobStore = {
        putSelectedAsset: store.prepareSelectedAsset ? async (source, describe, beforeActivate) => {
            const epoch = runtime.getStorageAuthorityEpoch()
            const prepared = await store.prepareSelectedAsset!(source, describe)
            // The alias key is known only after the native reader finishes hashing.
            return stageInInvocationOrder<BlobMetadata>(prepared.key, async () => ({ prepared }), beforeActivate, epoch)
        } : undefined,
        async captureConditionalWrite(key) {
            const identity = { kind: key.startsWith('assets/') ? 'asset' as const : 'inlay' as const, key }
            const epoch = runtime.getStorageAuthorityEpoch()
            const original = await authority.rawStore.readAssetAlias(identity)
            if (!original || epoch !== runtime.getStorageAuthorityEpoch()) return null
            const expected = JSON.stringify(original.value)
            let used = false
            return async (data, metadata, sourceBytes) => {
                if (used) throw new Error('Conditional asset writer already used')
                used = true
                if (sourceBytes.length !== original.value.size || await hashPayloadBytes(sourceBytes) !== original.value.objectHash) return null
                const invocation = reserveInvocation(key)
                let staged: StagedRuntimeAssetWrite | undefined
                try {
                    staged = await store.stagePut(key, data.slice(), { ...metadata, ...(metadata.kind === 'inlay' ? { metadata: original.value.metadata } : {}) })
                    await invocation.previous
                    return await mutate(key, async () => {
                        const current = await authority.rawStore.readAssetAlias(identity)
                        if (epoch !== runtime.getStorageAuthorityEpoch() || !current || JSON.stringify(current.value) !== expected) {
                            await store.abortStagedWrite(staged!)
                            return null
                        }
                        return store.activateStagedWrite(staged!, original.value)
                    })
                } catch (error) {
                    if (staged) await store.abortStagedWrite(staged)
                    if (error instanceof ConditionalAssetWriteConflictError) return null
                    throw error
                } finally {
                    invocation.release()
                }
            }
        },
        async put(key, data, metadata) {
            const ownedData = data.slice()
            const ownedMetadata = { ...metadata }
            return stageInInvocationOrder(
                key,
                () => store.stagePut(key, ownedData, ownedMetadata),
            )
        },
        async putVerified(key, data, metadata, beforeActivate) {
            const ownedData = data.slice()
            const ownedMetadata = { ...metadata }
            return stageInInvocationOrder(
                key, () => store.stagePut(key, ownedData, ownedMetadata, true), beforeActivate,
            )
        },
        read: (key, range, options) => store.read(key, range, options),
        stat: (key) => store.stat(key),
        statMany: store.statMany?.bind(store),
        list: (query) => store.list(query),
        remove: (key) => mutateInInvocationOrder(key, () => store.remove(key)),
        resolveUrl: (key) => store.resolveUrl(key),
        imageGeometry: store.imageGeometry,
        resolveImageSource: store.resolveImageSource ? async key => {
            const epoch = runtime.getStorageAuthorityEpoch()
            const source = await store.resolveImageSource!(key)
            if (!source || epoch !== runtime.getStorageAuthorityEpoch()) return null
            const record = source.recordDimensions
            source.recordDimensions = (width, height) => {
                if (epoch !== runtime.getStorageAuthorityEpoch()) return Promise.reject(new DOMException('Image storage changed', 'AbortError'))
                return record(width, height)
            }
            return source
        } : undefined,
    }
    coordinated.putNewInlayImage = (key, data, input) => {
        const ownedData = data.slice()
        const ownedInput = { ...input }
        return stageInInvocationOrder(
            key,
            () => store.stageNewInlayImage(key, ownedData, ownedInput),
        )
    }
    return coordinated
}

export function createRuntimeAssetRepositoryDispatcher(
    store: CompleteAssetRepositoryBlobStore,
): RuntimeAssetRepositoryDispatcher {
    const activationStarted = new WeakSet<StagedRuntimeAssetWrite>()
    const abortStarted = new WeakSet<StagedRuntimeAssetWrite>()
    return {
        prepareSelectedAsset: store.prepareSelectedAsset,
        async stagePut(key, ownedData, metadata, verifyContent) {
            return { prepared: await store.prepareOwnedPut(key, ownedData, metadata, verifyContent) }
        },
        async stageNewInlayImage(key, ownedData, request) {
            return {
                prepared: await store.prepareOwnedNewInlayImage(key, ownedData, request),
            }
        },
        async activateStagedWrite(staged, expectedAlias) {
            activationStarted.add(staged)
            return staged.prepared.activate(expectedAlias)
        },
        async abortStagedWrite(staged) {
            if (activationStarted.has(staged) || abortStarted.has(staged)) return
            abortStarted.add(staged)
            await staged.prepared.abort()
        },
        put: (key, data, metadata) => store.put(key, data, metadata),
        putNewInlayImage: (key, data, request) => store.putNewInlayImage(key, data, request),
        read: (key, range, options) => store.read(key, range, options),
        stat: (key) => store.stat(key),
        statMany: store.statMany?.bind(store),
        list: (query) => store.list(query),
        remove: (key) => store.remove(key),
        resolveUrl: (key) => store.resolveUrl(key),
        imageGeometry: store.imageGeometry,
        resolveImageSource: store.resolveImageSource?.bind(store),
    }
}
