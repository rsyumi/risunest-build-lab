import { vi, type Mock } from 'vitest'
import { nativePersistentRevisionLease, type NativePersistentRevisionLease } from '../../src/ts/storage/nativePersistentExport'

/** A pin of `revision` as the native store gives it, which answers only `reads`. */
export function nativeRevisionPin(
    revision: number,
    reads: Partial<NativePersistentRevisionLease>,
): NativePersistentRevisionLease & { release: Mock<() => Promise<void>> } {
    const pin = {
        revision,
        [nativePersistentRevisionLease]: `snapshot-${revision}`,
        release: vi.fn(async () => {}),
        ...reads,
    } satisfies Partial<NativePersistentRevisionLease>
    return pin as never
}
