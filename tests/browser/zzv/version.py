# version.py <version> : puts the product files of that version in place. The committed files are "head".
import subprocess,sys,shutil
v=sys.argv[1]; C='src/lib/ChatScreens/Chats.svelte'; V='src/ts/chatContentVisibility.ts'; S='src/styles.css'
subprocess.check_call(['git','checkout','-q','--',C,V,S])
def change(path,*pairs):
    s=open(path,encoding='utf8',newline='').read().replace('\r\n','\n')
    for a,b in pairs:
        assert s.count(a)==1,(path,a,s.count(a)); s=s.replace(a,b)
    open(path,'w',encoding='utf8',newline='\n').write(s)
MARK="        measureAutoContent(elements.filter(row => row.dataset.chatMeasuringContent === 'true'))\n"
DIRECT="                if (!activeRowPreparations.has(key) && !(rowReleaseHold && heldRowReleases.has(key)))\n                    clearQueuedRowHeight(element)\n"
if v=='base':
    for p in (C,V,S): shutil.copyfile('tests/browser/zzv/base/'+p.split('/')[-1]+'.txt',p)
elif v=='head': pass
# the lines of the second version, each taken back
elif v=='noinert': change(C,("                element.inert = true\n",""))
elif v=='noinertclear': change(C,("            element.removeAttribute('inert')\n",""))
elif v=='noaria': change(C,("            element.setAttribute('aria-hidden', 'true')\n            element.dataset.chatMeasuring","            element.dataset.chatMeasuring"))
elif v=='noariaclear': change(C,("            element.removeAttribute('aria-hidden')\n",""))
elif v=='nocontrols': change(S,("[tabindex], [contenteditable]\n) {\n  visibility: hidden !important;\n}","[tabindex], [contenteditable]\n) {\n}"))
elif v=='noclip': change(S,("  clip-path: inset(100%);\n",""))
elif v=='cvhidden': change(S,("  clip-path: inset(100%);\n","  content-visibility: hidden !important;\n  visibility: hidden;\n"))
elif v=='nomeasure': change(C,(MARK,""))
elif v=='onlypending': change(C,("        for (const element of elements) clearQueuedRowHeight(element, anchor)\n","        const waited = elements.filter(row => row.dataset.chatHeightPending)\n        for (const element of elements) clearQueuedRowHeight(element, anchor)\n"),(MARK,"        measureAutoContent(waited)\n"))
elif v=='nowidth': change(C,("                    measureAutoContent(remeasuredRows)\n",""))
elif v=='noabove': change(C,("(isReserved || aboveReader) && scrollPosition()","isReserved && scrollPosition()"))
elif v=='pendingskip': change(C,("            if (element === liveCover?.stored) continue\n            const key","            if (element === liveCover?.stored || element.dataset.chatHeightPending === 'true') continue\n            const key"))
elif v=='nofirst': change(V,("if (!node.firstElementChild && !skippedBoxes.has(node)) {","if (!node.firstElementChild) {"))
elif v=='noignore': change(V,("    if (this.hasAttribute('data-chat-measure-auto')) return\n",""))
elif v=='nodisplay': change(V,("            if (style.display === 'none') {\n                node = afterSubtree(walker)\n                continue\n            }\n",""))
elif v=='nodetails': change(V,("            if (parent?.localName === 'details' &&","            if (!walker && parent?.localName === 'details' &&"))
elif v=='nosummary': change(V,("(node.localName !== 'summary' || node !== parent.querySelector(':scope > summary'))","node.localName !== 'summary'"))
elif v=='nomarkrule': change(S,(",\n.chat-message-container [data-chat-measure-auto]:not([hidden], img) {"," {"))
elif v=='nonot': change(S,('[data-chat-measuring-content="true"]:not([data-chat-height-pending])','[data-chat-measuring-content="true"]'))
elif v=='noskippedbox': change(V,("        if (skippedBoxes.get(node) && node.checkVisibility() && getComputedStyle(node).contentVisibility === 'auto') return true\n",""))
elif v=='nofinish': change(V,("    for (const node of row.querySelectorAll('[data-chat-measure-auto]')) node.removeAttribute('data-chat-measure-auto')\n",""))
elif v=='noskipadd': change(V,("            skippedBoxes.set(node, true)\n            node.add","            node.add"))
# a box in the view stays 'skipped' in Chromium: only WebKit reports what does not hold after the release
elif v=='fixa': change(V,("    if (this.hasAttribute('data-chat-measure-auto')) return\n","    if (isWebKit && this.hasAttribute('data-chat-measure-auto')) return\n"),("const skippedBoxes = new WeakMap<Element, boolean>()\n","const skippedBoxes = new WeakMap<Element, boolean>()\nconst isWebKit = /AppleWebKit\\/605\\./.test(navigator.userAgent)\n"))
# Chromium lets a clip of no size keep pictures from loading and observers from firing: a clip without an area whose box is the whole row
elif v=='diag': change(S,("  clip-path: inset(100%);\n","  clip-path: polygon(0 0, 100% 100%, 0 0);\n"))
elif v=='both': change(V,("    if (this.hasAttribute('data-chat-measure-auto')) return\n","    if (isWebKit && this.hasAttribute('data-chat-measure-auto')) return\n"),("const skippedBoxes = new WeakMap<Element, boolean>()\n","const skippedBoxes = new WeakMap<Element, boolean>()\nconst isWebKit = /AppleWebKit\\/605\\./.test(navigator.userAgent)\n")); change(S,("  clip-path: inset(100%);\n","  clip-path: polygon(0 0, 100% 100%, 0 0);\n"))
elif v=='far': change(S,("  clip-path: inset(100%);\n","  clip-path: polygon(0 0, 100% 100000px, 0 0);\n"))
elif v=='strip': change(S,("  clip-path: inset(100%);\n","  clip-path: inset(0 100% 0 0);\n"))
# is a waiting row ever let go by a reconcile, without a mark?
elif v=='direct': change(C,(DIRECT,"                if (!activeRowPreparations.has(key) && !(rowReleaseHold && heldRowReleases.has(key))) {\n                    if (element.dataset.chatHeightPending) throw new Error('ZZ let go by a reconcile')\n                    clearQueuedRowHeight(element)\n                }\n"))
elif v=='directcount': change(C,(DIRECT,"                if (!activeRowPreparations.has(key) && !(rowReleaseHold && heldRowReleases.has(key))) {\n                    const zz = (window as any).zzDirect ??= { all: 0, waiting: 0, measuring: 0 }\n                    zz.all++\n                    if (element.dataset.chatHeightPending) zz.waiting++\n                    else if (element.dataset.chatMeasuringContent && element.dataset.chatMountPending) zz.measuring++\n                    clearQueuedRowHeight(element)\n                }\n"))
else: raise SystemExit('no version '+v)
