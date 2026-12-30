import subprocess, sys, re, os
CHATS='src/lib/ChatScreens/Chats.svelte'; CHAT='src/lib/ChatScreens/Chat.svelte'
def run(files, filt):
    cmd=['pnpm','exec','vitest','run',*files]+(['-t',filt] if filt else [])
    out=subprocess.run(cmd,capture_output=True,text=True,encoding='utf-8',errors='replace')
    text=re.sub(r'\x1b\[[0-9;]*m','',out.stdout+out.stderr)
    names=sorted({line.strip() for line in text.splitlines() if re.match(r'\s*(FAIL|×)\s',line)})
    summary=[line.strip() for line in text.splitlines() if re.match(r'\s*Tests\s',line)]
    return out.returncode,summary,names[:4]
T=['src/lib/ChatScreens/Chats.test.ts']; P=['src/lib/ChatScreens/Chat.capturePresentation.test.ts']
cases=[
 ('none, list',None,None,None,T),
 ('none, row',None,None,None,P),
 ('no hold for a changed pointer',CHATS,"(!refreshMountedDisplay || previousSignature?.reloadPointer !== renderSignature.reloadPointer) &&","!refreshMountedDisplay &&",T),
 ('hold while the reader scrolls',CHATS,"mountInstances.has(key) && !isAtListEnd() && !isScrolled()) expectLateHeights()","mountInstances.has(key) && !isAtListEnd()) expectLateHeights()",T),
 ('prepared layout reads not kept',CHAT,"            displayRow?.track('layout', prepared.reads)\n","",P),
 ('layout reads of the web not kept',CHAT,"        displayRow?.track('layout', reads)\n","",P),
 ('layout not evaluated again',CHAT,"        void displayRequest\n        return recordChat","        return recordChat",P),
 ('greeting draws only its text',CHAT,"                    displayRequest = {}\n                }\n                shown","                    updateDisplayedMessage()\n                }\n                shown",P),
 ('reads stay after the theme',CHAT,"        if (!gui && retainedLayout?.gui) displayRow?.track('layout', new DisplayReadRecord())\n","",P),
 ('older layout not shown',CHAT," || (native && !captureContext && hasCbsSyntax(html))","",P+T),
]
for name,path,old,new,files in cases:
    if path:
        source=open(path,encoding='utf-8',newline='').read(); s=source.replace('\r\n','\n')
        if s.count(old)!=1: print('BREAK',name,'| not applied',s.count(old)); continue
        open(path,'w',encoding='utf-8',newline='').write(s.replace(old,new))
    code,summary,names=run(files,None)
    if path: open(path,'w',encoding='utf-8',newline='').write(source)
    print('BREAK',name,'| exit',code,'|',summary,'|',names,flush=True)
