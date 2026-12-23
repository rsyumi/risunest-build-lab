import { describe, expect, it, vi } from 'vitest'
import taxonomy from './tests/fixtures/nativeFileTaxonomyV1Golden.json'
import { ANDROID_SAF_HANDOFF_ID_PATTERNS } from './nativeFileJobRecovery'
import {
    consumeAndroidSpoolBatch,
    isAndroidNativeContentSpool,
    type AndroidSpoolReady,
} from './androidSafBridge'

// Characterization guard for the native export/import filename taxonomy that
// is independently hardcoded in Kotlin (SafFileBridge), Rust
// (native_file_jobs handoff cleanup, persistent_store export naming), and
// TypeScript. Each side pins itself to the same golden fixture; a drift on
// any side fails that side's suite.

const HANDOFF_KIND_TO_JOB_KINDS: Record<
    string,
    (keyof typeof ANDROID_SAF_HANDOFF_ID_PATTERNS)[]
> = {
    'raw-recovery': ['export-raw-recovery'],
    'portable-backup': ['export-portable-backup'],
    'legacy-backup': ['export-compatible-local-backup'],
    'character-charx': ['export-character-charx', 'export-module-charx'],
    'character-card': ['export-character-card'],
    'risu-module': ['export-risu-module'],
    preset: ['export-preset', 'export-translator-preset'],
    'dataset-export': ['export-dataset'],
    'all-chats-export': ['export-all-chats'],
    // The renderer also writes download handoffs; gallery jobs recover theirs.
    download: ['export-gallery-file', 'export-gallery-zip', 'export-editor-json', 'export-chat-html'],
}
const jobPatterns = (kind: string) =>
    HANDOFF_KIND_TO_JOB_KINDS[kind]!.map((job) => ANDROID_SAF_HANDOFF_ID_PATTERNS[job]!)

function spoolSource(displayName: string): AndroidSpoolReady {
    return { token: 'token-1', displayName, bytes: 4, totalBytes: 4 }
}

describe('native file taxonomy golden fixture', () => {
    it('covers every recovery pattern with a fixture grammar and vice versa', () => {
        expect(
            Object.values(HANDOFF_KIND_TO_JOB_KINDS).flat().sort(),
        ).toEqual(Object.keys(ANDROID_SAF_HANDOFF_ID_PATTERNS).sort())
        expect(
            taxonomy.managedHandoffs.map((grammar) => grammar.kind).sort(),
        ).toEqual(Object.keys(HANDOFF_KIND_TO_JOB_KINDS).sort())
    })

    it('accepts every managed handoff grammar and captures the export id', () => {
        for (const grammar of taxonomy.managedHandoffs) {
            for (const job of HANDOFF_KIND_TO_JOB_KINDS[grammar.kind]) {
                const pattern = ANDROID_SAF_HANDOFF_ID_PATTERNS[job]!
                for (const suffix of grammar.suffixes) {
                    const excluded = (job === 'export-module-charx' && suffix !== '.charx')
                        || (job === 'export-preset' && suffix === '.risutl')
                        || (job === 'export-translator-preset' && suffix !== '.risutl')
                    const expected = excluded ? undefined : taxonomy.uuid
                    const name = `${grammar.prefix}${taxonomy.uuid}${suffix}`
                    const path = `C:\\app\\${taxonomy.handoffDirectory.replaceAll('/', '\\')}\\${name}`
                    expect(pattern.exec(path)?.[1], name).toBe(expected)
                    expect(
                        pattern.exec(
                            `/data/app/${taxonomy.handoffDirectory}/${name}`,
                        )?.[1],
                        name,
                    ).toBe(expected)
                }
            }
        }
    })

    it('rejects malformed managed module names', () => {
        const pattern = ANDROID_SAF_HANDOFF_ID_PATTERNS['export-risu-module']!
        for (const name of taxonomy.rejectedModuleNames) {
            expect(
                pattern.exec(`/data/app/${taxonomy.handoffDirectory}/${name}`),
                name,
            ).toBeNull()
        }
    })

    it('rejects a grammar name against every other grammar', () => {
        for (const grammar of taxonomy.managedHandoffs) {
            const name = `${grammar.prefix}${taxonomy.uuid}${grammar.suffixes[0]}`
            for (const other of taxonomy.managedHandoffs) {
                if (other.kind === grammar.kind) continue
                for (const pattern of jobPatterns(other.kind)) {
                    expect(
                        pattern.exec(`/x/${name}`),
                        `${name} vs ${other.kind}`,
                    ).toBeNull()
                }
            }
        }
    })

    it('routes database spool suffixes to restore and content suffixes to unsupported', async () => {
        const suffixes = [
            ...taxonomy.spoolSuffixes.database.map(
                (suffix) => [suffix, 'restore'] as const,
            ),
            ...taxonomy.spoolSuffixes.content.map(
                (suffix) => [suffix, 'unsupported'] as const,
            ),
        ]
        for (const [suffix, route] of suffixes) {
            const restore = vi.fn(async () => {})
            const unsupported = vi.fn()
            await consumeAndroidSpoolBatch(
                {
                    requestId: 'request-1',
                    ready: [spoolSource(`import${suffix}`)],
                    failures: [],
                },
                { restore, unsupported },
            )
            expect(restore.mock.calls.length, suffix).toBe(
                route === 'restore' ? 1 : 0,
            )
            expect(unsupported.mock.calls.length, suffix).toBe(
                route === 'unsupported' ? 1 : 0,
            )
        }
    })

    it('classifies exactly the content suffixes as native content spools', () => {
        for (const suffix of taxonomy.spoolSuffixes.content) {
            expect(
                isAndroidNativeContentSpool(spoolSource(`a${suffix}`)),
                suffix,
            ).toBe(true)
            expect(
                isAndroidNativeContentSpool(
                    spoolSource(`a${suffix.toUpperCase()}`),
                ),
                suffix,
            ).toBe(true)
        }
        for (const suffix of taxonomy.spoolSuffixes.database) {
            expect(
                isAndroidNativeContentSpool(spoolSource(`a${suffix}`)),
                suffix,
            ).toBe(false)
        }
        expect(isAndroidNativeContentSpool(spoolSource('a.txt'))).toBe(false)
    })

    it('keeps the database and content spool subsets disjoint', () => {
        const database = new Set(taxonomy.spoolSuffixes.database)
        for (const suffix of taxonomy.spoolSuffixes.content) {
            expect(database.has(suffix), suffix).toBe(false)
        }
    })
})
