import { language } from 'src/lang'
import { getPersistentStorageAuthorityEpoch } from './persistentDataRuntime.svelte'

/** Captures the loaded library. The returned check throws once another library or a reload has replaced it. */
export function captureStorageAuthority(): () => void {
    const epoch = getPersistentStorageAuthorityEpoch()
    return () => {
        if (getPersistentStorageAuthorityEpoch() !== epoch) throw new Error(language.risuSaveRevisionConflict)
    }
}
