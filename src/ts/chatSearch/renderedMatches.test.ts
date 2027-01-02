import { describe, expect, it } from 'vitest'
import { findRanges } from '../textSearch'
import { domRange, locateRendered, readRenderedText } from './renderedMatches'

const located = (text: string, word: string, rendered: string) =>
    locateRendered(text, findRanges(text, new RegExp(word, 'g')), rendered).map(place =>
        place && rendered.slice(Math.max(0, place.start - 4), place.start) + `[${rendered.slice(place.start, place.end)}]`)

describe('finding stored matches in the shown text', () => {
    it('goes by order where the display keeps every match', () => {
        expect(located('**moon** and *moon*', 'moon', 'moon and moon')).toEqual(['[moon]', 'and [moon]'])
    })

    it('goes by order where the words around the matches differ, as with tags', () => {
        expect(located('<b>moon</b> <i>moon</i>', 'moon', 'moon moon')).toEqual(['[moon]', 'oon [moon]'])
    })

    it('goes by the words around a match where the display repeats or drops some', () => {
        const text = 'The old moon rose. Her moon pendant shone. A third moon followed.'
        expect(located(text, 'moon', 'moon status\nThe old moon rose. A third moon followed.'))
            .toEqual(['old [moon]', null, 'ird [moon]'])
    })

    it('marks nothing where the shown text does not hold the match', () => {
        expect(located('{{user}} and moon', 'user', 'Mina and moon')).toEqual([null])
        expect(located('moon', 'moon', 'moon moon')).toEqual(['[moon]'])
    })

    it('has no place for an empty range, as left by a replace with nothing', () => {
        expect(locateRendered('ab', [{ start: 1, end: 1 }], 'ab')).toEqual([null])
    })
})

it('spans the elements a match is shown in, and leaves out text that is not read', () => {
    const root = document.createElement('div')
    root.innerHTML = '<style>.moon{}</style><p>Full <em>mo</em>on.</p>'
    const rendered = readRenderedText(root)
    expect(rendered.text).toBe('Full moon.')
    const range = domRange(rendered, { start: 5, end: 9 })!
    expect(range.toString()).toBe('moon')
    expect([range.startContainer.parentElement!.tagName, range.endContainer.parentElement!.tagName]).toEqual(['EM', 'P'])
})
