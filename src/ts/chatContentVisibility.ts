import { isDesktopWebKit, isIOS } from './platform'

// checkVisibility only reports skipping by an ancestor. A text-only auto box has no child to ask.
const skippedBoxes = new WeakMap<Element, boolean>()

function noteAutoVisibility(this: Element, event: Event): void {
    // WebKit can report the forced layout as visible, then silently skip the box on release.
    // Chromium may send its only visible event during this same measurement.
    if (this.hasAttribute('data-chat-measure-auto') && (isDesktopWebKit || isIOS())) return
    skippedBoxes.set(this, (event as ContentVisibilityAutoStateChangeEvent).skipped)
}

function afterSubtree(walker: TreeWalker): Element | null {
    let next = walker.nextSibling()
    while (!next && walker.parentNode()) next = walker.nextSibling()
    return next as Element | null
}

/** Read all rows before writing so a width change doesn't flush styles between rows. */
export function measureAutoContent(rows: Iterable<HTMLElement>): void {
    const targets: Element[] = []
    for (const row of rows) {
        if (row.dataset.chatHeightPending) continue
        const walker = row.ownerDocument.createTreeWalker(row, NodeFilter.SHOW_ELEMENT)
        let node = walker.nextNode() as Element | null
        while (node) {
            // Reading computed styles below these boxes forces the browser to style hidden content.
            const parent = node.parentElement
            if (parent?.localName === 'details' && !parent.hasAttribute('open') &&
                (node.localName !== 'summary' || node !== parent.querySelector(':scope > summary'))) {
                node = afterSubtree(walker)
                continue
            }
            const style = getComputedStyle(node)
            if (style.display === 'none') {
                node = afterSubtree(walker)
                continue
            }
            // Images keep their authored containment for size reservations.
            if (node.localName !== 'img' && !node.hasAttribute('hidden') && style.contentVisibility === 'auto')
                targets.push(node)
            node = walker.nextNode() as Element | null
        }
    }
    for (const node of targets) {
        // WebKit can omit the initial skipped event for a box already outside the viewport.
        if (!node.firstElementChild && !skippedBoxes.has(node)) {
            skippedBoxes.set(node, true)
            node.addEventListener('contentvisibilityautostatechange', noteAutoVisibility)
        }
        node.setAttribute('data-chat-measure-auto', '')
    }
}

export function finishContentMeasurement(row: HTMLElement): void {
    delete row.dataset.chatMeasuringContent
    for (const node of row.querySelectorAll('[data-chat-measure-auto]')) node.removeAttribute('data-chat-measure-auto')
}

/**
 * Whether the browser currently skips some of `root`'s content because of
 * `content-visibility: auto`. A height measured in that state is not the
 * content's height.
 */
export function hasSkippedAutoContent(root: Element): boolean {
    if (typeof root.checkVisibility !== 'function') return false
    const walker = root.ownerDocument.createTreeWalker(root, NodeFilter.SHOW_ELEMENT)
    let node = walker.nextNode() as Element | null
    while (node) {
        if (skippedBoxes.get(node) && node.checkVisibility() && getComputedStyle(node).contentVisibility === 'auto') return true
        if (!node.checkVisibility({ contentVisibilityAuto: true })) {
            if (node.checkVisibility()) return true
            // display: contents has no box of its own, but its children do.
            if (getComputedStyle(node).display === 'contents') {
                node = walker.nextNode() as Element | null
                continue
            }
            // Hidden for another reason (display: none, a closed details element,
            // content-visibility: hidden): nothing below it can be skipped content.
            node = afterSubtree(walker)
            continue
        }
        node = walker.nextNode() as Element | null
    }
    return false
}
