// @vitest-environment happy-dom

import { describe, expect, test } from 'vitest'

import { readFileSync } from 'node:fs'
const observerSource = readFileSync('src/ts/observer.svelte.ts', 'utf8')

describe('Observer export', () => {
    test('passes binary data to downloadFile instead of creating object URLs', () => {
        expect(observerSource).toContain('downloadFile')
        expect(observerSource).toContain('new Uint8Array(await blob.arrayBuffer())')
        expect(observerSource).not.toContain('downloadBlobWithObjectUrl')
    })
})
