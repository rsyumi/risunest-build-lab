import re
p='tests/browser/vite.config.ts'
s=open(p,encoding='utf8').read()
s,n=re.subn(r'input: \[.*?\],\n', "input: [resolve(import.meta.dirname, 'zzProbe.html'), resolve(import.meta.dirname, 'zzIos.html')],\n", s, count=1, flags=re.S)
assert n==1
assert s.count("'ChatPlaceRow.svelte'")==1
s=s.replace("'ChatPlaceRow.svelte'","'ZzRow.svelte'")
open('tests/browser/zz.vite.config.ts','w',encoding='utf8').write(s)
