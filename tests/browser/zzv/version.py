# version.py <version> : puts the product files of that version in place. The committed files are "head".
import subprocess,sys,shutil
v=sys.argv[1]; C='src/lib/ChatScreens/Chats.svelte'; V='src/ts/chatContentVisibility.ts'; S='src/styles.css'
subprocess.check_call(['git','checkout','-q','--',C,V,S])
def change(path,*pairs):
    s=open(path,encoding='utf8',newline='').read().replace('\r\n','\n')
    for a,b in pairs:
        assert s.count(a)==1,(path,a,s.count(a)); s=s.replace(a,b)
    open(path,'w',encoding='utf8',newline='\n').write(s)
if v=='base':
    for p in (C,V,S): shutil.copyfile('tests/browser/zzv/base/'+p.split('/')[-1]+'.txt',p)
elif v=='head': pass
elif v=='nowalk': change(V,("    const targets: Element[] = []\n","    const targets: Element[] = []\n    if (targets) return\n"))
elif v=='skip': # leaves out what is not rendered
    change(V,("""        for (let node = walker.nextNode() as Element | null; node; node = walker.nextNode() as Element | null) {
""","""        const over = () => { let next = walker.nextSibling(); while (!next && walker.parentNode()) next = walker.nextSibling(); return next as Element | null }
        for (let node = walker.nextNode() as Element | null; node;) {
            const style = getComputedStyle(node)
            if (style.display === 'none' || (node.parentElement?.localName === 'details' && !(node.parentElement as HTMLDetailsElement).open && node.localName !== 'summary')) { node = over(); continue }
"""),("""                targets.push(node)
        }
""","""                targets.push(node)
            node = walker.nextNode() as Element | null
        }
"""),("getComputedStyle(node).contentVisibility === 'auto')\n                targets","style.contentVisibility === 'auto')\n                targets"))
elif v=='noabove': change(C,("(isReserved || aboveReader) && scrollPosition()","isReserved && scrollPosition()"))
elif v=='nopendingskip': change(C,(" || element.dataset.chatHeightPending === 'true') continue\n            const key",") continue\n            const key"))
elif v=='nomeasure': change(C,("        if (reserved) measureAutoContent([element])\n",""))
elif v=='nowidth': change(C,("                    measureAutoContent(remeasuredRows)\n",""))
elif v=='nohidden': change(S,("  content-visibility: hidden !important;\n",""))
elif v=='nomarkrule': change(S,(",\n.chat-message-container [data-chat-measure-auto]:not([hidden], img) {"," {"))
elif v=='nonot': change(S,('[data-chat-measuring-content="true"]:not([data-chat-height-pending])','[data-chat-measuring-content="true"]'))
elif v=='noskippedbox': change(V,("        if (skippedBoxes.has(node) && node.checkVisibility() && getComputedStyle(node).contentVisibility === 'auto') return true\n",""))
elif v=='nofinish': change(V,("    for (const node of row.querySelectorAll('[data-chat-measure-auto]')) node.removeAttribute('data-chat-measure-auto')\n",""))
elif v=='noskipadd': change(V,("            skippedBoxes.add(node)\n            node.add","            node.add"))
elif v=='once': change(V,("if (!node.firstElementChild) {","if (!node.firstElementChild && !watchedBoxes.has(node)) {\n            watchedBoxes.add(node)"),("const skippedBoxes = new WeakSet<Element>()\n","const skippedBoxes = new WeakSet<Element>()\nconst watchedBoxes = new WeakSet<Element>()\n"))
elif v=='always': change(C,("        if (reserved) measureAutoContent([element])\n","        if (reserved || element.dataset.chatMeasuringContent === 'true') measureAutoContent([element])\n"))
elif v=='fixed': # the corrections that the review suggests, together
    # Only a row that was drawn again has new nodes; the other caller of clearQueuedRowHeight runs for every row of a reconcile.
    change(C,("        if (reserved) measureAutoContent([element])\n","        if (reserved || (drawn && element.dataset.chatMeasuringContent === 'true')) measureAutoContent([element])\n"),
        ("    function clearQueuedRowHeight(element: HTMLElement, place?: ChatViewportAnchor | null): void {","    function clearQueuedRowHeight(element: HTMLElement, place?: ChatViewportAnchor | null, drawn = false): void {"),
        ("for (const element of elements) clearQueuedRowHeight(element, anchor)\n","for (const element of elements) clearQueuedRowHeight(element, anchor, true)\n"))
    change(V,("const skippedBoxes = new WeakSet<Element>()\n","const skippedBoxes = new WeakSet<Element>()\nconst watchedBoxes = new WeakSet<Element>()\n"),
        ("if (!node.firstElementChild) {","if (!node.firstElementChild && !watchedBoxes.has(node)) {\n            watchedBoxes.add(node)"),
        ("""        for (let node = walker.nextNode() as Element | null; node; node = walker.nextNode() as Element | null) {
""","""        const over = () => { let next = walker.nextSibling(); while (!next && walker.parentNode()) next = walker.nextSibling(); return next as Element | null }
        for (let node = walker.nextNode() as Element | null; node;) {
            const style = getComputedStyle(node)
            if (node.firstElementChild && (style.display === 'none' ||
                (node.parentElement?.localName === 'details' && !(node.parentElement as HTMLDetailsElement).open && node.localName !== 'summary'))) { node = over(); continue }
"""),("""                targets.push(node)
        }
""","""                targets.push(node)
            node = walker.nextNode() as Element | null
        }
"""),("getComputedStyle(node).contentVisibility === 'auto')\n                targets","style.contentVisibility === 'auto')\n                targets"))
    change(S,("""@supports not (content-visibility: hidden) {
  .chat-message-container[data-chat-height-pending="true"] > * {
    display: none !important;
  }
}

""",""))
elif v=='held': # rows that a key or the scrollbar holds are laid out as before
    change(C,("            if (shouldHoldRowRelease(element)) heldRowReleases.add(key)\n","            if (shouldHoldRowRelease(element)) {\n                heldRowReleases.add(key)\n                element.dataset.chatReleaseHeld = 'true'\n            }\n"),
        ("        delete element.dataset.chatHeightPending\n        if (liveCover","        delete element.dataset.chatHeightPending\n        delete element.dataset.chatReleaseHeld\n        if (liveCover"))
    change(S,("""  /* Keep the reservation, but defer styling and laying out the message until release. */
  content-visibility: hidden !important;
  visibility: hidden;
  overflow-anchor: none;
}
""","""  visibility: hidden;
  overflow-anchor: none;
}

.chat-message-container[data-chat-height-pending="true"]:not([data-chat-release-held]) {
  content-visibility: hidden !important;
}
"""))
elif v=='supportsnot': # what iOS below 18 sees, in any engine
    change(S,("  content-visibility: hidden !important;\n",""),("@supports not (content-visibility: hidden) {","@supports (display: block) {"))
elif v in ('clip','clip2'): # the corrections, and a waiting row is hidden by something that its elements do not inherit
    import subprocess; subprocess.run([sys.executable,__file__,'fixed'],check=True)
    change(S,("""  /* Keep the reservation, but defer styling and laying out the message until release. */
  content-visibility: hidden !important;
  visibility: hidden;
  overflow-anchor: none;
""","""  /* Not inherited, so the release does not style every element again. */
  clip-path: inset(100%);
  overflow-anchor: none;
"""))
    if v=='clip2': change(C,(" || element.dataset.chatHeightPending === 'true') continue\n            const key",") continue\n            const key"))
else: raise SystemExit('no version '+v)
