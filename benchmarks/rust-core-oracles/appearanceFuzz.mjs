// Seeded random appearance preset databases, odd stored values included.
export const fields = ['theme', 'guiHTML', 'customCSS', 'waifuWidth', 'waifuWidth2', 'colorSchemeName', 'colorScheme', 'customColorScheme', 'textTheme',
    'customTextTheme', 'font', 'customFont', 'radiusScale', 'customBackground', 'roundIcons', 'textScreenColor', 'textBorder', 'textScreenRounded',
    'textScreenBorder', 'unformatQuotes', 'blockquoteStyling', 'customQuotes', 'customQuotesData', 'zoomsize', 'lineHeight', 'iconsize', 'textAreaSize',
    'textAreaTextSize', 'sideBarSize', 'assetWidth', 'animationSpeed', 'menuSideBar', 'betaMobileGUI', 'useLegacyGUI']
const colorKeys = ['bgcolor', 'darkbg', 'borderc', 'selected', 'draculared', 'textcolor', 'textcolor2', 'darkBorderc', 'darkbutton', 'type']
const textKeys = ['FontColorStandard', 'FontColorBold', 'FontColorItalic', 'FontColorItalicBold', 'FontColorQuote1', 'FontColorQuote2']
export function generator(seed) {
    let state = seed >>> 0
    const next = () => {
        state = (state + 0x6d2b79f5) >>> 0
        let t = state
        t = Math.imul(t ^ (t >>> 15), t | 1)
        t ^= t + Math.imul(t ^ (t >>> 7), t | 61)
        return ((t ^ (t >>> 14)) >>> 0) / 4294967296
    }
    const pick = list => list[Math.floor(next() * list.length)]
    const odd = () => pick([null, '', ' ', 'text', '한글 😀', '#123456', 'custom', 'light', 'dark', 'default', 0, 1, -1, 1.5, 1.4999999, 0.1, 80, 1e21, 1e-7, 2147483648,
        true, false, [], {}, ['a', 'b', 'c', 'd'], ['a', 5, 'c', 'd'], ['a', 'b', 'c', 'd', 'e'], { a: 1 }, [null], '0', 'true'])
    const record = keys => {
        const value = {}
        for (const key of keys) if (next() < 0.8) value[key] = next() < 0.85 ? (key === 'type' ? pick(['light', 'dark']) : `#${Math.floor(next() * 0xffffff).toString(16).padStart(6, '0')}`) : odd()
        if (next() < 0.2) value.other = odd()
        return value
    }
    const full = keys => Object.fromEntries(keys.map(key => [key, key === 'type' ? pick(['light', 'dark']) : '#0a0b0c']))
    const plain = field => {
        if (field === 'colorScheme' || field === 'customColorScheme') return next() < 0.5 ? full(colorKeys) : record(colorKeys)
        if (field === 'customTextTheme') return next() < 0.5 ? full(textKeys) : record(textKeys)
        if (field === 'colorSchemeName') return pick(['custom', 'custom', 'default', 'light', 'realblack', 'unknown'])
        if (field === 'customQuotesData') return pick([['a', 'b', 'c', 'd'], ['“', '”', '‘', '’'], ['a']])
        if (field === 'radiusScale') return pick([0, 0.5, 1, 1.5, 1.6, -0.1, 3])
        return pick(['text', 'waifu', 'assets/a.png', 12, 0, 40, true, false, null, ''])
    }
    const settings = density => {
        const value = {}
        const order = next() < 0.3 ? [...fields].reverse() : fields
        for (const field of order) if (next() < density) value[field] = next() < 0.7 ? plain(field) : odd()
        return value
    }
    const preset = () => {
        if (next() < 0.08) return pick([null, 'text', 5, [], [1], true])
        const value = next() < 0.5 ? { unknown: odd(), 5: 'index' } : {}
        const id = () => { if (next() < 0.75) value.id = next() < 0.85 ? pick(['a', 'b', 'c', '1', '0']) : odd() }
        const early = next() < 0.5
        if (early) id()
        if (next() < 0.8) value.name = next() < 0.8 ? pick(['A', 'B', ' 이름 ', 'Default']) : odd()
        Object.assign(value, settings(pick([0, 0.2, 0.7, 1])))
        if (!early) id()
        return value
    }
    return function database() {
        const value = {}
        const root = settings(pick([0, 0.3, 1]))
        const presets = Array.from({ length: pick([0, 1, 1, 2, 3, 5]) }, preset)
        const parts = [
            () => Object.assign(value, root),
            () => { if (next() < 0.93) value.appearancePresets = presets },
            () => { if (next() < 0.9) value.appearancePresetId = next() < 0.75 ? pick([0, 1, 2, 'a', 'b', 'c', '0', '1']) : odd() },
            () => { if (next() < 0.3) value.id = pick(['root', '', 5, null]) },
            () => { if (next() < 0.5) value.modules = [{ name: 'M' }] },
        ]
        while (parts.length) parts.splice(Math.floor(next() * parts.length), 1)[0]()
        return value
    }
}
