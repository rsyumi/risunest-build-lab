import assert from 'node:assert/strict'
import { test } from 'node:test'
import { stale } from '../crates/lua-box/guest.mjs'

test('the packed Lua guest belongs to its sources', () => {
  assert.deepEqual(stale(), [], 'the packed Lua guest is stale, run pnpm lua:build-box')
})
