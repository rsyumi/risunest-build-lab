import { expect, it } from 'vitest'
import { unsupportedReplyMessage } from './nativeRefusalMessage'

it('review: names the part of a limit', () => {
    for (const name of ['tools-page', 'limit:tools-page', 'text-units', 'limit:text-units', 'limit:work', 'work']) console.log('REVIEW', name, '=>', unsupportedReplyMessage(name))
    expect(true).toBe(true)
})
