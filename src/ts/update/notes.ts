export type ReleaseNoteInline =
    | { type: 'text'; text: string }
    | { type: 'strong'; text: string }
    | { type: 'em'; text: string }
    | { type: 'code'; text: string }
    | { type: 'link'; text: string; url: string }

export type ReleaseNoteBlock =
    | { type: 'heading'; level: number; content: ReleaseNoteInline[] }
    | { type: 'paragraph'; content: ReleaseNoteInline[] }
    // An empty marker continues the previous item (a second paragraph inside it).
    | { type: 'list-item'; depth: number; marker: string; content: ReleaseNoteInline[] }

const NOTE_LIMIT_BYTES = 4096

export function selectLocalizedNotes(
    localized: Record<string, string>,
    locale: string,
    fallback: string,
): string {
    const normalized = locale.toLowerCase()
    const base = normalized.split('-')[0]
    const entries = Object.entries(localized)
    const selected = localized[locale]
        ?? entries.find(([key]) => key.toLowerCase() === normalized)?.[1]
        ?? entries.find(([key]) => key.toLowerCase() === base)?.[1]
        ?? localized.en
        ?? entries.find(([key]) => key.toLowerCase() === 'en')?.[1]
        ?? entries[0]?.[1]
        ?? fallback
        ?? ''
    return truncateAtLineBoundary(selected, NOTE_LIMIT_BYTES)
}

const isBlock = (node: Node | null) => node instanceof Element && /^(?:H[1-6]|P|UL|OL|BLOCKQUOTE|PRE|HR)$/.test(node.tagName)

// Notes arrive from the signed manifest and are rendered as Svelte elements, never as HTML: this reads the output of
// `renderReleaseNotes` in a document that runs and loads nothing. Images reduce to their alt text and fenced code
// becomes a plain code paragraph.
export function readReleaseNotes(html: string): ReleaseNoteBlock[] {
    const blocks: ReleaseNoteBlock[] = []
    const lists: { ordered: boolean; next: number }[] = []
    let itemStarted = false
    const pushInline = (nodes: Node[], heading = 0) => {
        const content = readInline(nodes)
        if (!content.length) return
        const list = lists.at(-1)
        if (list) {
            let marker = ''
            if (itemStarted) {
                marker = list.ordered ? `${list.next}.` : '•'
                if (list.ordered) list.next += 1
                itemStarted = false
            }
            blocks.push({ type: 'list-item', depth: lists.length, marker, content })
        } else if (heading) {
            blocks.push({ type: 'heading', level: heading, content })
        } else {
            blocks.push({ type: 'paragraph', content })
        }
    }
    const readBlock = (element: Element) => {
        switch (element.tagName) {
            case 'UL':
            case 'OL':
                lists.push({ ordered: element.tagName === 'OL', next: Number(element.getAttribute('start') ?? '1') || 1 })
                for (const item of element.children) {
                    itemStarted = true
                    readBlocks(item)
                }
                lists.pop()
                break
            case 'BLOCKQUOTE':
                readBlocks(element)
                break
            case 'PRE': {
                const code = element.textContent!.trimEnd()
                if (code) blocks.push({ type: 'paragraph', content: [{ type: 'code', text: code }] })
                break
            }
            default:
                pushInline([...element.childNodes], Number(/^H(\d)$/.exec(element.tagName)?.[1] ?? 0))
        }
    }
    // An item of a tight list holds its text directly, beside its blocks.
    const readBlocks = (parent: Element) => {
        let run: Node[] = []
        const flush = () => {
            pushInline(run)
            run = []
        }
        for (const node of parent.childNodes) {
            if (isBlock(node)) {
                flush()
                readBlock(node as Element)
            } else run.push(node)
        }
        flush()
    }
    readBlocks(new DOMParser().parseFromString(html, 'text/html').body)
    return blocks
}

function readInline(nodes: Node[]): ReleaseNoteInline[] {
    const tokens: ReleaseNoteInline[] = []
    let strong = 0
    let em = 0
    let link: { url: string; text: string } | null = null
    const push = (token: ReleaseNoteInline) => {
        const last = tokens.at(-1)
        if (last && last.type !== 'link' && last.type === token.type) last.text += token.text
        else tokens.push(token)
    }
    const text = (value: string) => {
        if (link) link.text += value
        else push({ type: strong ? 'strong' : em ? 'em' : 'text', text: value })
    }
    const readNode = (node: Node) => {
        if (!(node instanceof Element)) {
            let value = node.textContent!
            // The renderer adds these newlines: one after a line break or a block and one before a block.
            const previous = node.previousSibling
            if (previous?.nodeName === 'BR' || isBlock(previous)) value = value.replace(/^\n/, '')
            if (isBlock(node.nextSibling)) value = value.replace(/\n$/, '')
            text(value)
            return
        }
        switch (node.tagName) {
            case 'BR':
                text(' ')
                break
            case 'CODE':
                if (link) link.text += node.textContent
                else push({ type: 'code', text: node.textContent! })
                break
            case 'IMG':
                text(node.getAttribute('alt')!)
                break
            case 'STRONG':
                strong += 1
                node.childNodes.forEach(readNode)
                strong -= 1
                break
            case 'EM':
                em += 1
                node.childNodes.forEach(readNode)
                em -= 1
                break
            case 'A': {
                const target = { url: node.getAttribute('href')!, text: '' }
                link = target
                node.childNodes.forEach(readNode)
                link = null
                if (isSafeLink(target.url)) tokens.push({ type: 'link', ...target })
                else text(target.text)
                break
            }
        }
    }
    nodes.forEach(readNode)
    return tokens.filter(token => token.text)
}

function isSafeLink(value: string): boolean {
    try {
        const url = new URL(value)
        return url.protocol === 'https:' && !url.username && !url.password
    } catch {
        return false
    }
}

function truncateAtLineBoundary(value: string, maxBytes: number): string {
    if (new TextEncoder().encode(value).byteLength <= maxBytes) return value
    const lines = value.replace(/\r\n?/g, '\n').split('\n')
    let result = ''
    for (const line of lines) {
        const candidate = result ? `${result}\n${line}` : line
        if (new TextEncoder().encode(candidate).byteLength > maxBytes) break
        result = candidate
    }
    return result
}
