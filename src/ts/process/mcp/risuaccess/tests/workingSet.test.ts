import type { character } from 'src/ts/storage/database.svelte'
import { createLeaseStub, createStoreStub } from 'src/ts/storage/persistentDataStore.testSupport'
import { createCatalogCharacterStub } from 'src/ts/storage/workingSetCatalog'
import { DBState } from 'src/ts/stores.svelte'
import { beforeEach, expect, test, vi } from 'vitest'
import type { RPCToolCallTextContent } from '../../mcplib'
import { CharacterHandler } from '../characters'
import { ChatHandler } from '../chats'
import { RisuAccessClient } from '../client'

const runtimeMocks = vi.hoisted(() => ({
  unexpectedNativeRuntimeAccess: () => {
    throw new Error('Unexpected native runtime access in this test')
  },
  getRuntime: vi.fn(),
  mutateCharacter: vi.fn(),
  readCharacter: vi.fn(),
  readConversationAt: vi.fn(),
  readSelectedConversation: vi.fn(),
  readSelectedConversationWindow: vi.fn(),
}))

const alertMocks = vi.hoisted(() => ({
  confirm: vi.fn(),
}))

vi.mock(import('katex'), () => ({}))
vi.mock(import('src/ts/lite'), () => ({}))
vi.mock(import('src/ts/alert'), () => ({
  alertConfirm: alertMocks.confirm,
}))
vi.mock('src/ts/util', () => ({
  pickHashRand: () => 1,
}))
vi.mock(import('src/ts/storage/persistentDataRuntime.svelte'), () => ({
  acquireDestructiveReplacementFence: runtimeMocks.unexpectedNativeRuntimeAccess,
  capturePersistentMutationToken: runtimeMocks.unexpectedNativeRuntimeAccess,
  getPersistentDataRuntime: runtimeMocks.getRuntime,
  materializeMaximumCompatibilityWorkingSet: vi.fn(),
  mutateCharacterDetailFields: runtimeMocks.mutateCharacter,
  readPersistentCharacterDetail: runtimeMocks.readCharacter,
  readPersistentConversationAt: runtimeMocks.readConversationAt,
  readPersistentSelectedConversation: runtimeMocks.readSelectedConversation,
  readPersistentSelectedConversationWindow: runtimeMocks.readSelectedConversationWindow,
  releaseInactiveWorkingSet: vi.fn(),
}))
vi.mock('src/ts/stores.svelte', () => ({
  DBState: {
    db: {
      characters: [],
    },
  },
  selIdState: {
    selId: 0,
  },
  selectedCharID: {
    subscribe(run: (value: number) => void) {
      run(0)
      return () => undefined
    },
    set: vi.fn(),
    update: vi.fn(),
  },
}))

const makeCharacter = (overrides: Partial<character> = {}): character => ({
  chaId: 'char-1',
  name: 'Catalog name',
  type: 'character',
  desc: 'authoritative description',
  firstMessage: 'hello',
  chats: [
    {
      id: 'chat-1',
      message: [
        { role: 'user', data: 'oldest' },
        { role: 'char', data: 'newest' },
      ],
    },
  ],
  chatPage: 0,
  globalLore: [],
  customscript: [],
  triggerscript: [],
  additionalAssets: [],
  alternateGreetings: [],
  ...overrides,
} as character)

const makeCharacterDetail = (overrides: Partial<character> = {}) => {
  const { chats: _chats, ...detail } = makeCharacter(overrides)
  return detail
}

const text = (result: Awaited<ReturnType<CharacterHandler['handle']>>): string =>
  (result?.[0] as RPCToolCallTextContent).text

beforeEach(() => {
  vi.resetAllMocks()
  alertMocks.confirm.mockResolvedValue(true)
  runtimeMocks.getRuntime.mockImplementation(runtimeMocks.unexpectedNativeRuntimeAccess)
  DBState.db.characters = [{
    chaId: 'char-1',
    name: 'Catalog name',
    type: 'character',
    chats: [],
  } as character]
  runtimeMocks.readCharacter.mockResolvedValue(makeCharacterDetail())
  runtimeMocks.readConversationAt.mockResolvedValue(makeCharacter().chats[0])
  runtimeMocks.readSelectedConversation.mockResolvedValue({
    character: makeCharacterDetail(),
    conversation: makeCharacter().chats[0],
  })
  runtimeMocks.readSelectedConversationWindow.mockResolvedValue({
    revision: 4,
    character: makeCharacterDetail(),
    conversation: {
      characterId: 'char-1',
      conversationId: 'chat-1',
      messages: makeCharacter().chats[0].message,
      startIndex: 0,
      endIndex: 2,
      totalMessages: 2,
      hasMoreBefore: false,
      hasMoreAfter: false,
    },
  })
  runtimeMocks.mutateCharacter.mockImplementation(
    async (_id: string, _reason: string, mutate: (state: { character: character }) => void) => {
      const character = makeCharacter()
      await mutate({ character })
      return true
    },
  )
})

test('reads an inactive catalog stub through the authoritative detached character seam', async () => {
  const stub = DBState.db.characters[0]
  const result = await new CharacterHandler().getCharacterInfo('Catalog name', ['description'])

  expect(text(result)).toBe(JSON.stringify({ description: 'authoritative description' }))
  expect(runtimeMocks.readCharacter).toHaveBeenCalledWith('char-1', 'risuaccess-character-detail-read')
  expect(DBState.db.characters[0]).toBe(stub)
  expect((DBState.db.characters[0] as character).desc).toBeUndefined()
})

test('blank character ID resolves the selected catalog entry without installing the full character', async () => {
  const stub = DBState.db.characters[0]
  const result = await new CharacterHandler().getCharacterInfo('', ['id', 'name'])

  expect(text(result)).toBe(JSON.stringify({ id: 'char-1', name: 'Catalog name' }))
  expect(runtimeMocks.readCharacter).toHaveBeenCalledWith('char-1', 'risuaccess-character-detail-read')
  expect(DBState.db.characters[0]).toBe(stub)
})

test('reads the current resident character back through persistence after the runtime flush boundary', async () => {
  const live = makeCharacter({ desc: 'live working copy' })
  DBState.db.characters = [live]
  runtimeMocks.readCharacter.mockResolvedValue(makeCharacterDetail({ desc: 'persisted after flush' }))

  const result = await new CharacterHandler().getCharacterInfo('', ['description'])

  expect(text(result)).toBe(JSON.stringify({ description: 'persisted after flush' }))
  expect(runtimeMocks.readCharacter).toHaveBeenCalledWith('char-1', 'risuaccess-character-detail-read')
  expect(DBState.db.characters[0]).toBe(live)
  expect(live.desc).toBe('live working copy')
})

const origin = { characterId: 'char-1', conversationId: 'original' }

function installHistoryStore(onRead?: () => void, onRelease?: () => void) {
  const state = { generation: 1, epoch: 1 }
  const revision = 7
  const messages = makeCharacter().chats[0].message
  messages[0].data = 'original text'
  const lease = createLeaseStub({
    revision,
    readCharacter: async id => id === origin.characterId ? { revision, value: makeCharacterDetail() } : null,
    readConversationMetadata: async (characterId, conversationId) =>
      characterId === origin.characterId && conversationId === origin.conversationId
        ? { revision, value: { characterId, conversationId, totalMessages: messages.length, conversation: { id: conversationId, name: 'Original', note: '', localLore: [] } } }
        : null,
    readConversationWindow: async ({ characterId, conversationId, startIndex, limit }) => {
      if (characterId !== origin.characterId || conversationId !== origin.conversationId || startIndex !== 0 || limit !== 1) return null
      const duringRead = onRead
      onRead = undefined
      duringRead?.()
      return { revision, value: {
        characterId, conversationId, messages: messages.slice(startIndex, startIndex + limit),
        startIndex, endIndex: 1, totalMessages: messages.length, hasMoreBefore: false, hasMoreAfter: true,
      } }
    },
    release: async () => onRelease?.(),
  })
  runtimeMocks.getRuntime.mockReturnValue({
    store: createStoreStub({
      open: async () => {},
      readRevision: async () => revision,
      acquireRevision: async () => lease,
    }),
    flushPendingData: async () => {},
    getNavigationGeneration: () => state.generation,
    getStorageAuthorityEpoch: () => state.epoch,
  })
  return state
}

test.each(['same character', 'different character'])('native RisuAccess keeps the original history after navigation to a %s', async (destination) => {
  const client = new RisuAccessClient(origin)
  const current = makeCharacter({ chaId: destination === 'same character' ? 'char-1' : 'char-2' })
  DBState.db.characters = [current]
  installHistoryStore()
  const history = await client.callTool('risu-get-chat-history', { id: '', count: 1, offset: 1 })
  expect(text(history)).toBe(JSON.stringify([{ type: 'text', text: 'User: original text' }]))
  expect(DBState.db.characters[0]).toBe(current)

  const removed = new RisuAccessClient({ ...origin, conversationId: 'removed' })
  expect(text(await removed.callTool('risu-get-chat-history', { id: '' }))).toBe('Error: Original conversation is unavailable')
  const explicit = await client.callTool('risu-get-chat-history', { id: current.name })
  expect(JSON.parse(text(explicit))[0].text).toBe('Catalog name: newest')
})

test('native RisuAccess keeps the original window when the selected chat changes during the read', async () => {
  const next = makeCharacter()
  DBState.db.characters = [makeCharacter({ chats: [{ ...next.chats[0], id: origin.conversationId }] })]
  const state = installHistoryStore(() => {
    DBState.db.characters = [next]
    state.generation++
  })

  const history = await new RisuAccessClient(origin).callTool('risu-get-chat-history', { id: '', count: 1, offset: 1 })
  expect(text(history)).toBe(JSON.stringify([{ type: 'text', text: 'User: original text' }]))
  expect(DBState.db.characters[0]).toBe(next)
})

test.each(['storage replacement', 'read failure', 'port closure'])('native RisuAccess rejects original history after %s', async (loss) => {
  const controller = new AbortController()
  const state = installHistoryStore(() => {
    if (loss === 'read failure') throw new Error('Window unavailable')
    if (loss === 'storage replacement') {
      state.generation++
      state.epoch++
    }
  }, () => {
    if (loss === 'port closure') controller.abort(new Error('Port closed'))
  })

  const history = await new RisuAccessClient(origin).callTool('risu-get-chat-history', { id: '', count: 1, offset: 1 },
    { signal: controller.signal, beforePlugin: async () => {} })
  expect(text(history)).toBe(loss === 'port closure' ? 'Error: Port closed' : 'Error: Original conversation is unavailable')
})

test('native RisuAccess keeps an approved edit on its original character through an edit conflict', async () => {
  const client = new RisuAccessClient(origin)
  const controller = new AbortController()
  const original = makeCharacter()
  const current = makeCharacter({ chaId: 'char-2', name: 'New selection' })
  DBState.db.characters = [current, original]
  const find = (id: string) => [current, original].find(character => character.chaId === id)!
  runtimeMocks.readCharacter.mockImplementation(async (id: string) => makeCharacterDetail(find(id)))
  runtimeMocks.mutateCharacter.mockImplementation(async (id: string, _reason: string, mutate: (state: { character: character }) => void) => {
    await mutate({ character: makeCharacter(find(id)) })
    controller.abort()
    await mutate({ character: find(id) })
    return true
  })
  const result = await client.callTool('risu-set-character-info', { data: { description: 'approved' } },
    { signal: controller.signal, beforePlugin: async () => {} })
  expect(text(result)).toBe('Successfully updated character Catalog name')
  expect(original.desc).toBe('approved')
  expect(current.desc).toBe('authoritative description')
  const explicit = await client.callTool('risu-get-character-info', { id: current.name, fields: ['name'] })
  expect(JSON.parse(text(explicit))).toEqual({ name: current.name })
})

test('native RisuAccess prevents a queued approved edit after port closure', async () => {
  const controller = new AbortController()
  const original = makeCharacter()
  runtimeMocks.mutateCharacter.mockImplementation(async (_id: string, _reason: string, mutate: (state: { character: character }) => void) => {
    controller.abort(new Error('Port closed'))
    await mutate({ character: original })
    return true
  })
  const result = await new RisuAccessClient(origin).callTool('risu-set-character-info',
    { id: '', data: { description: 'cancelled' } }, { signal: controller.signal, beforePlugin: async () => {} })
  expect(original.desc).toBe('authoritative description')
  expect(text(result)).toBe('Error: Port closed')
})

test('reads the selected inactive conversation with one atomic persistence operation', async () => {
  const stub = DBState.db.characters[0]
  const result = await new ChatHandler().getChatHistory('char-1', 20, 0)

  expect((result[0] as RPCToolCallTextContent).text).toBe(JSON.stringify([
    { type: 'text', text: 'Catalog name: newest' },
    { type: 'text', text: 'User: oldest' },
  ]))
  expect(runtimeMocks.readSelectedConversationWindow).toHaveBeenCalledTimes(1)
  expect(runtimeMocks.readSelectedConversationWindow).toHaveBeenCalledWith(
    'char-1',
    20,
    0,
    'risuaccess-chat-history-read',
  )
  expect(runtimeMocks.readSelectedConversation).not.toHaveBeenCalled()
  expect(runtimeMocks.readCharacter).not.toHaveBeenCalled()
  expect(runtimeMocks.readConversationAt).not.toHaveBeenCalled()
  expect(DBState.db.characters[0]).toBe(stub)
})

test('reports a character missing when the atomic selected-conversation read returns null', async () => {
  runtimeMocks.readSelectedConversationWindow.mockResolvedValue(null)

  const result = await new ChatHandler().getChatHistory('char-1', 20, 0)

  expect((result[0] as RPCToolCallTextContent).text).toBe(
    'Error: Character with ID char-1 not found.',
  )
  expect(runtimeMocks.readSelectedConversationWindow).toHaveBeenCalledTimes(1)
})

test('returns an empty history when a character has no selected conversation', async () => {
  runtimeMocks.readSelectedConversationWindow.mockResolvedValue({
    revision: 4,
    character: makeCharacterDetail(),
    conversation: null,
  })

  const result = await new ChatHandler().getChatHistory('char-1', 20, 0)

  expect((result[0] as RPCToolCallTextContent).text).toBe(JSON.stringify([]))
  expect(runtimeMocks.readSelectedConversationWindow).toHaveBeenCalledTimes(1)
})

test('preserves newest-first offset paging without requesting a complete conversation', async () => {
  runtimeMocks.readSelectedConversationWindow.mockResolvedValue({
    revision: 4,
    character: makeCharacterDetail(),
    conversation: {
      characterId: 'char-1',
      conversationId: 'chat-1',
      messages: [
        { role: 'char', data: 'third newest', chatId: 'duplicate' },
        { role: 'user', data: 'second newest' },
        { role: 'char', data: 'newest', chatId: 'duplicate' },
      ],
      startIndex: 97,
      endIndex: 100,
      totalMessages: 102,
      hasMoreBefore: true,
      hasMoreAfter: true,
    },
  })

  const result = await new ChatHandler().getChatHistory('char-1', 3, 2)

  expect((result[0] as RPCToolCallTextContent).text).toBe(JSON.stringify([
    { type: 'text', text: 'Catalog name: newest' },
    { type: 'text', text: 'User: second newest' },
    { type: 'text', text: 'Catalog name: third newest' },
  ]))
  expect(runtimeMocks.readSelectedConversationWindow).toHaveBeenCalledWith(
    'char-1',
    3,
    2,
    'risuaccess-chat-history-read',
  )
  expect(runtimeMocks.readSelectedConversation).not.toHaveBeenCalled()
  expect(runtimeMocks.readConversationAt).not.toHaveBeenCalled()
})

test.each([false, true])('renames an inactive character by stable ID, with a newer catalog edit: %s', async (edited) => {
  const stub = createCatalogCharacterStub({
    id: 'char-1', name: 'Catalog name', type: 'character', configuredIndex: 0,
    recentAt: 0, trashed: false, conversationCount: 1,
  })
  DBState.db.characters[0] = stub
  let committed: character | undefined
  runtimeMocks.mutateCharacter.mockImplementation(
    async (_id: string, _reason: string, mutate: (state: { character: character }) => void) => {
      committed = makeCharacter()
      await mutate({ character: committed })
      if (edited) stub.name = 'Newer name'
      return true
    },
  )

  const result = await new CharacterHandler().setCharacterInfo('Catalog name', { name: 'Updated' })

  expect(text(result)).toBe('Successfully updated character Updated')
  expect(runtimeMocks.mutateCharacter).toHaveBeenCalledWith(
    'char-1',
    'risu-set-character-info',
    expect.any(Function),
  )
  expect(committed?.name).toBe('Updated')
  expect(DBState.db.characters[0]).toBe(stub)
  expect(stub.name).toBe(edited ? 'Newer name' : 'Updated')
  expect(stub.chats).toEqual([])
  expect(stub.desc).toBeUndefined()
})

test('does not report success when a persistent character commit fails', async () => {
  const failure = new Error('commit failed')
  runtimeMocks.mutateCharacter.mockRejectedValue(failure)

  await expect(
    new CharacterHandler().setCharacterInfo('char-1', { description: 'changed' }),
  ).rejects.toBe(failure)
})

test('routes lore, regex, asset, and Lua writes through persistent detail mutations', async () => {
  const makeMutableCharacter = () => makeCharacter({
    globalLore: [{
      alwaysActive: false,
      comment: 'Lore',
      content: 'old lore',
      insertorder: 100,
      key: 'old',
      mode: 'normal',
      secondkey: '',
      selective: false,
    }],
    customscript: [{
      ableFlag: true,
      comment: 'Regex',
      flag: '',
      in: 'old regex',
      out: 'old output',
      type: 'editdisplay',
    }],
    additionalAssets: [['Asset', 'asset/path', 'png']],
    triggerscript: [{
      comment: '',
      conditions: [],
      effect: [{ type: 'triggerlua', code: 'old lua' }],
      type: 'manual',
    }],
  })
  let committed = makeMutableCharacter()
  runtimeMocks.readCharacter.mockImplementation(async () => makeCharacterDetail())
  runtimeMocks.mutateCharacter.mockImplementation(
    async (_id: string, _reason: string, mutate: (state: { character: character }) => void) => {
      committed = makeMutableCharacter()
      await mutate({ character: committed })
      return true
    },
  )
  const handler = new CharacterHandler()

  await handler.setCharacterLorebook('char-1', 'Lore', 'new lore')
  expect(committed.globalLore[0].content).toBe('new lore')

  await handler.deleteCharacterLorebook('char-1', 'Lore')
  expect(committed.globalLore).toEqual([])

  await handler.setCharacterRegexScripts('char-1', 'Regex', undefined, 'new regex')
  expect(committed.customscript[0].in).toBe('new regex')

  await handler.deleteCharacterRegexScripts('char-1', 'Regex')
  expect(committed.customscript).toEqual([])

  await handler.deleteCharacterAdditionalAssets('char-1', 'Asset')
  expect(committed.additionalAssets).toEqual([])

  await handler.setCharacterLuaScript('char-1', 'new lua')
  expect(committed.triggerscript[0].effect[0]).toMatchObject({
    type: 'triggerlua',
    code: 'new lua',
  })
  expect(runtimeMocks.mutateCharacter).toHaveBeenCalledTimes(6)
})

test('preserves missing character error responses without changing selection', async () => {
  const handler = new CharacterHandler()
  runtimeMocks.readCharacter.mockResolvedValueOnce(null)
  expect(text(await handler.getCharacterInfo('char-1', ['name']))).toBe(
    'Error: Character with ID char-1 not found.',
  )

  runtimeMocks.readCharacter.mockResolvedValue(makeCharacterDetail())
  runtimeMocks.mutateCharacter.mockResolvedValueOnce(false)
  expect(text(await handler.setCharacterInfo('char-1', { name: 'Updated' }))).toBe(
    'Error: Character with ID char-1 not found.',
  )
  expect(DBState.db.characters[0].chaId).toBe('char-1')
})
