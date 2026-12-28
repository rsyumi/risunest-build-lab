import {chromium} from '@playwright/test';
import fs from 'node:fs/promises';
import strictAssert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {REALM_BLOCKED_URL_PATTERNS} from '../../scripts/realmBlocklist.mjs';
import crypto from 'node:crypto';
import {fixtureSets,caseText,sourceDigests} from './fixtures/cases.mjs';
import {measureCases} from './fixtures/measure-cases.mjs';
import {hostSnapshots,hostCases,hostClock,hostViewport,hostProfiles,hostZoneRange,captureLocalTime,hostOracleSources} from './fixtures/host-cases.mjs';
const toUnits=s=>Array.from({length:s.length},(_,i)=>s.charCodeAt(i));
const fromUnits=a=>a===undefined?undefined:typeof a==="string"?a:Array.from({length:Math.ceil(a.length/8192)},(_,i)=>String.fromCharCode(...a.slice(i*8192,(i+1)*8192))).join('');
// generate, fixtures or measure; only measure runs the native timer.
const [url,out,mode='fixtures',binary]=process.argv.slice(2);
if(!['127.0.0.1','localhost'].includes(new URL(url).hostname))throw Error('Loopback required');
const utf16Sha256=units=>{const b=Buffer.alloc(units.length*2);units.forEach((u,i)=>b.writeUInt16LE(u,i*2));return crypto.createHash('sha256').update(b).digest('hex')};
const fixtureUrl=set=>new URL('./fixtures/'+set+'.json',import.meta.url);
const hostFixtureUrl=new URL('./fixtures/host.json',import.meta.url);
// A fixture expectation: the text, or a hash of it for table cases, with the RNG draws and state.
const expectation=(item,r)=>{
 if(r.error)return{error:r.error};
 const one=x=>item.hash?{outputSha256:utf16Sha256(x.units),outputUnits:x.units.length,draws:x.draws,rngState:x.rngState}:{output:fromUnits(x.units),draws:x.draws,rngState:x.rngState};
 return r.steps?{steps:r.steps.map(one)}:one(r);
};
const browser=await chromium.launch({headless:true});
try{
// A page of the app with the oracle helpers installed; the host pages differ in time zone and default locale.
const openPage=async options=>{
const page=await browser.newPage({viewport:hostViewport,...options});
await page.route('**/*',r=>['127.0.0.1','localhost'].includes(new URL(r.request().url()).hostname)?r.continue():r.abort());
const cdp=await page.context().newCDPSession(page);await cdp.send('Network.enable');await cdp.send('Network.setBlockedURLs',{urls:REALM_BLOCKED_URL_PATTERNS});
await page.goto(url);await page.waitForFunction(()=>window.__streamingSmoke?.marker==='synthetic-v1');
await page.evaluate(async()=>{
 const {risuChatParser}=await import('/src/ts/parser/parser.svelte.ts');
 const {createCbsHistoryAccess,cbsHistorySearchKey}=await import('/src/ts/cbsHistoryAccess.ts');
 const {DBState,selectedCharID,CurrentTriggerIdStore}=await import('/src/ts/stores.svelte.ts');
 const {normalizeDatabaseDefaults}=await import('/src/ts/storage/database.svelte.ts');
 const chatVar=await import('/src/ts/parser/chatVar.svelte.ts');
 const {attachHistoryWindow,getHistoryWindowStart}=await import('/src/ts/process/historyWindowIndex.ts');
 const {getModules,getModuleLorebooks}=await import('/src/ts/process/modules.ts');
 const {getModelInfo}=await import('/src/ts/model/modellist.ts');
 const {appVer}=await import('/src/ts/appVersion.ts');
 const {isTauri}=await import('/src/ts/platform.ts');
 // Date with now() and the argument-free constructor fixed at `ms`: the clock boundary of the oracle.
 const RealDate=Date;
 const fixedDate=ms=>class extends RealDate{constructor(...a){if(a.length)super(...a);else super(ms)}static now(){return ms}};
 const current=store=>{let value;store.subscribe(v=>{value=v})();return value};
 const encode=s=>Array.from({length:s.length},(_,i)=>s.charCodeAt(i));
 const decode=u=>typeof u==='string'?u:Array.from({length:Math.ceil(u.length/8192)},(_,i)=>String.fromCharCode(...u.slice(i*8192,(i+1)*8192))).join('');
 window.__rustCbsFixture=(item,context)=>{
  const old=Math.random;
  const run=(text,seed)=>{
   const values={...context.variables,...(item.patch??{})};let draws=0;
   Math.random=()=>{draws++;return((seed=(Math.imul(seed,1664525)+1013904223)>>>0)/4294967296)};globalThis.Date=fixedDate(context.clock);
   const output=risuChatParser(text,{chatID:context.index,userName:context.user,runVar:true,getChatVar:k=>values[k]??'null',setChatVar:(k,v)=>{values[k]=v},globalChatVariables:{...context.globals},
    functions:new Map(Object.entries(context.functions).map(([k,v])=>[k,{data:v,arg:[]}])),visualize:item.visualize??false});
   return{units:encode(output),draws,rngState:seed};
  };
  try{
   const seed=item.seed??context.seed;
   if(!item.steps)return run(decode(item.units),seed);
   let text=decode(item.units),state=seed;const steps=[];
   for(const [search,replacement]of item.steps){text=text.split(search).join(replacement);const r=run(text,state);steps.push(r);text=decode(r.units);state=r.rngState}
   return{steps};
  }catch(error){return{error:String(error)}}finally{Math.random=old;globalThis.Date=RealDate}
 };
 // The database the snapshot describes as the selected state, with its history window on the chat the parser reads.
 const install=snapshot=>{
  DBState.db=normalizeDatabaseDefaults(structuredClone(snapshot.database));selectedCharID.set(snapshot.selected);CurrentTriggerIdStore.set(snapshot.triggerId);
  if(snapshot.windowStart!==undefined){
   const chat=()=>{const character=DBState.db.characters[snapshot.selected];return character.chats[character.chatPage]};
   attachHistoryWindow(chat(),snapshot.windowStart);
   if(getHistoryWindowStart(chat())!==snapshot.windowStart)throw Error('The history window is not on the chat the parser reads');
  }
 };
 const historyAccess=h=>createCbsHistoryAccess({length:h.length,rows:new Map(h.rows??[]),...(h.complete?{complete:h.complete}:{}),
  ...(h.searches?{searches:new Map(h.searches.map(([role,before,count,rows])=>[cbsHistorySearchKey(role,before,count),rows]))}:{})});
 // One host case: the snapshot is installed, each step is one risuChatParser call whose setChatVar calls are
 // recorded and applied, and Math.random replays the tape.
 window.__rustCbsHost=({snapshot,steps,tape,clock,consistantChar,tokenizeAccurate})=>{
  const old={db:DBState.db,selected:current(selectedCharID),trigger:current(CurrentTriggerIdStore),random:Math.random};
  let consumed=0;const results=[];
  try{
   install(snapshot);
   Math.random=()=>{if(consumed>=tape.length)throw Error('tape exhausted');return tape[consumed++]};
   globalThis.Date=fixedDate(clock);
   for(const step of steps){
    for(const [key,value]of step.apply??[])chatVar.setChatVar(key,value);
    const character=DBState.db.characters[current(selectedCharID)];
    const chat=character?.chats[character.chatPage];
    for(const edit of step.edits??[]){
     if(edit.kind==='setData'){const row=chat.message.at(edit.index);if(row)row.data=edit.data}
     else if(edit.kind==='cut')chat.message=chat.message.slice(edit.start,edit.end);
     else if(edit.kind==='append')chat.message.push({role:edit.role,data:edit.data,chatId:edit.chatId});
     else if(edit.kind==='note')chat.note=edit.data;
     else throw Error('Unknown synthetic view edit');
    }
    const effects=[];
    const scoped=step.scope?new Map(Object.entries(step.scope.variables??{})):null;
    const previousTrigger=current(CurrentTriggerIdStore);
    if(scoped)CurrentTriggerIdStore.set(step.scope.triggerId??null);
    try{
     const output=risuChatParser(step.text,{chatID:step.chatIndex??-1,runVar:step.runVar??false,rmVar:step.rmVar??false,visualize:step.visualize??false,role:step.role,
      cbsConditions:{firstmsg:step.firstmsg,chatRole:step.chatRole},consistantChar,tokenizeAccurate,
      currentTime:step.currentTime,triggerId:scoped?step.scope.triggerId:step.triggerId,
      historyAccess:step.history?historyAccess(structuredClone(step.history)):undefined,
      getChatVar:scoped?(key=>scoped.get(String(key))??'null'):undefined,
      setChatVar:(key,value)=>{if(scoped)scoped.set(String(key),value);else chatVar.setChatVar(key,value);effects.push([String(key),value===undefined?null:value])}});
     results.push({output,effects});
    }catch(error){results.push({error:error.name});break}
    finally{CurrentTriggerIdStore.set(previousTrigger)}
   }
  }finally{DBState.db=old.db;selectedCharID.set(old.selected);CurrentTriggerIdStore.set(old.trigger);Math.random=old.random;globalThis.Date=RealDate}
  return{steps:results,consumed};
 };
 // The output of one display-free parse of the selected chat and the milliseconds of each run.
 window.__rustCbsTime=({snapshot,text,runs})=>{
  const old={db:DBState.db,selected:current(selectedCharID),trigger:current(CurrentTriggerIdStore)};
  try{
   install(snapshot);const ms=[];let output;
   for(let run=0;run<runs;run++){const start=performance.now();output=risuChatParser(text,{chatID:-1});ms.push(performance.now()-start)}
   return{output,ms};
  }finally{DBState.db=old.db;selectedCharID.set(old.selected);CurrentTriggerIdStore.set(old.trigger)}
 };
 // What the snapshot's database fields read through product helpers, as JSON: the owner's reference for filling them.
 window.__rustCbsCapture=snapshot=>{
  const old={db:DBState.db,selected:current(selectedCharID),trigger:current(CurrentTriggerIdStore)};
  try{
   install(snapshot);
   const db=DBState.db,character=db.characters[snapshot.selected];
   return JSON.parse(JSON.stringify({
    modules:getModules().map(module=>({namespace:module.namespace,assets:module.assets})),moduleLorebooks:getModuleLorebooks(),modelInfo:getModelInfo(db.aiModel),language:db.language,
    character:character?{globalLore:character.globalLore,localLore:character.chats[character.chatPage].localLore,emotionImages:character.emotionImages,
     additionalAssets:character.additionalAssets,prebuiltAssetCommand:character.prebuiltAssetCommand,prebuiltAssetExclude:character.prebuiltAssetExclude}:null,
   }));
  }finally{DBState.db=old.db;selectedCharID.set(old.selected);CurrentTriggerIdStore.set(old.trigger)}
 };
 window.__rustCbsPlatform=()=>({tauri:isTauri,appVersion:appVer,language:navigator.language});
});
return page;
};
const page=await openPage({timezoneId:'UTC'});
const hostPages={};
for(const [name,{timeZone,locale}]of Object.entries(hostProfiles))hostPages[name]=await openPage({timezoneId:timeZone,locale});
const hostSnapshotsJson=JSON.parse(JSON.stringify(hostSnapshots));
// Each case runs on the page of its profile with Date fixed at its clock.
const hostOracle=async cases=>{
 const results=[];
 for(const c of cases)if(!hostPages[c.profile??'utc'])throw Error(`Unknown host profile ${c.profile}`);
 for(const [name,hostPage]of Object.entries(hostPages)){
  const selected=cases.map((c,index)=>({c,index})).filter(({c})=>(c.profile??'utc')===name);
  for(let i=0;i<selected.length;i+=32){
   const batch=selected.slice(i,i+32);
   const items=batch.map(({c})=>({snapshot:structuredClone(hostSnapshotsJson[c.snapshot]),steps:c.steps,tape:c.tape,clock:c.clock??hostClock,consistantChar:c.consistantChar,tokenizeAccurate:c.tokenizeAccurate}));
   const output=await hostPage.evaluate(items=>items.map(item=>window.__rustCbsHost(item)),items);
   batch.forEach(({index},k)=>{results[index]=output[k]});
  }
 }
 return results;
};
// Per profile, the platform values and the local time capture; per snapshot, the helper reads.
const hostEnvironments=async()=>{
 const environments={};
 for(const [name,hostPage]of Object.entries(hostPages))environments[name]={...await hostPage.evaluate(()=>window.__rustCbsPlatform()),localTime:await hostPage.evaluate(captureLocalTime,hostZoneRange)};
 return environments;
};
const hostCaptures=async()=>{
 const captures={};
 for(const name of Object.keys(hostSnapshotsJson))captures[name]=await hostPages.utc.evaluate(snapshot=>window.__rustCbsCapture(snapshot),structuredClone(hostSnapshotsJson[name]));
 return captures;
};
const oracleFixture=async(context,cases)=>{
 const results=[];let batch=[],size=0;
 const flush=async()=>{if(!batch.length)return;results.push(...await page.evaluate(({items,context})=>items.map(item=>window.__rustCbsFixture(item,context)),{items:batch,context}));batch=[];size=0};
 for(const item of cases){const text=caseText(item);batch.push({patch:item.patch,seed:item.seed,visualize:item.visualize,steps:item.steps,units:toUnits(text)});size+=text.length;if(size>262144||batch.length>=256)await flush()}
 await flush();
 return results.map((r,i)=>expectation(cases[i],r));
};
// Replays the committed fixtures against the live parser. The crate tests replay them through the engine.
const replayFixtures=async()=>{
 const fixtureReport={},fixtureFailures=[];
 for(const set of Object.keys(fixtureSets)){
  const fixture=JSON.parse(await fs.readFile(fixtureUrl(set),'utf8'));
  strictAssert.deepEqual(fixture.context,fixtureSets[set].context,set+' context');
  strictAssert.deepEqual(fixture.cases.map(({expected,...item})=>item),JSON.parse(JSON.stringify(fixtureSets[set].cases)),set+' cases changed; run the generate mode');
  const live=await oracleFixture(fixture.context,fixture.cases);
  const counts={cases:fixture.cases.length,drift:0,caseTableDrift:0};
  for(const [i,item]of fixture.cases.entries()){
   try{strictAssert.deepEqual(live[i],item.expected)}catch{
    // The exhaustive browser table hashes can change with an engine's Unicode tables.
    if(item.expand&&live[i].draws===item.expected.draws&&live[i].rngState===item.expected.rngState)counts.caseTableDrift++;
    else{counts.drift++;fixtureFailures.push({set,id:item.id,kind:'drift',expected:item.expected,live:live[i]})}
   }
  }
  fixtureReport[set]=counts;
 }
 const host=JSON.parse(await fs.readFile(hostFixtureUrl,'utf8'));
 strictAssert.deepEqual(host.snapshots,hostSnapshotsJson,'host snapshots changed; run the generate mode');
 strictAssert.deepEqual([host.profiles,host.zoneRange],JSON.parse(JSON.stringify([hostProfiles,hostZoneRange])),'host profiles changed; run the generate mode');
 strictAssert.deepEqual(host.cases.map(({expected,...item})=>item),JSON.parse(JSON.stringify(hostCases)),'host cases changed; run the generate mode');
 const hostLive=await hostOracle(host.cases);
 fixtureReport.host={cases:host.cases.length,drift:0};
 for(const [i,item]of host.cases.entries()){try{strictAssert.deepEqual(hostLive[i],item.expected)}catch{fixtureReport.host.drift++;fixtureFailures.push({set:'host',id:item.id,kind:'drift',expected:item.expected,live:hostLive[i]})}}
 for(const [id,recorded,live]of [['environments',host.environments,await hostEnvironments()],['captures',host.captures,await hostCaptures()]]){
  try{strictAssert.deepEqual(JSON.parse(JSON.stringify(live)),recorded)}catch{fixtureReport.host.drift++;fixtureFailures.push({set:'host',id,kind:'drift'})}
 }
 if(fixtureFailures.length){await fs.writeFile(out,JSON.stringify({fixtureReport,fixtureFailures},null,2));console.log(JSON.stringify({fixtureReport,fixtureFailures:fixtureFailures.slice(0,40)},null,2));throw Error('Fixture mismatch')}
 return fixtureReport;
};
if(mode==='generate'){
 const environment=await page.evaluate(()=>({locale:Intl.DateTimeFormat().resolvedOptions().locale,rootCase:'I'.toLocaleLowerCase()==='i'&&'i'.toLocaleUpperCase()==='I'&&'\u0130'.toLocaleLowerCase()==='i\u0307',
  timeZone:Intl.DateTimeFormat().resolvedOptions().timeZone,userAgent:navigator.userAgent,prototypes:Object.fromEntries([['object',Object.prototype],['array',Array.prototype],['string',String.prototype],['number',Number.prototype],['boolean',Boolean.prototype]].map(([k,v])=>[k,Object.getOwnPropertyNames(v).sort()]))}));
 if(!environment.rootCase)throw Error('The oracle needs a default locale with root case mapping');
 const summary={};
 for(const [set,{context,cases}]of Object.entries(fixtureSets)){
  const expected=await oracleFixture(context,cases);
  const header=JSON.stringify({schema:1,set,generator:'benchmarks/rust-cbs/run.mjs generate',sourceSha256:sourceDigests(),environment,context});
  await fs.writeFile(fixtureUrl(set),header.slice(0,-1)+',"cases":[\n'+cases.map((item,i)=>JSON.stringify({...item,expected:expected[i]})).join(',\n')+'\n]}\n');
  summary[set]={cases:cases.length,hashed:cases.filter(c=>c.hash).length,errors:expected.filter(e=>e.error).length};
 }
 const hostExpected=await hostOracle(hostCases);
 const environments=await hostEnvironments(),captures=await hostCaptures();
 const hostHeader=JSON.stringify({schema:1,set:'host',generator:'benchmarks/rust-cbs/run.mjs generate',sourceSha256:sourceDigests(hostOracleSources),environment,clock:hostClock,viewport:hostViewport,
  profiles:hostProfiles,zoneRange:hostZoneRange,environments,captures,snapshots:hostSnapshotsJson});
 await fs.writeFile(hostFixtureUrl,hostHeader.slice(0,-1)+',"cases":[\n'+hostCases.map((item,i)=>JSON.stringify({...item,expected:hostExpected[i]})).join(',\n')+'\n]}\n');
 const hostSteps=hostExpected.flatMap(e=>e.steps);
 summary.host={cases:hostCases.length,steps:hostSteps.length,errors:hostSteps.filter(e=>e.error).length,refusals:hostCases.flatMap(c=>c.steps).filter(s=>s.refusal).length,
  effects:hostSteps.reduce((n,e)=>n+(e.effects?.length??0),0),consumed:hostExpected.reduce((n,e)=>n+e.consumed,0),
  timeFormats:Object.fromEntries(Object.entries(environments).map(([name,e])=>[name,[e.localTime.timeFormat!==null,e.localTime.dateFormat!==null,e.localTime.zone.transitions.length]]))};
 await fs.writeFile(out,JSON.stringify({environment,summary},null,2));console.log(JSON.stringify({locale:environment.locale,summary},null,2));
}else if(mode==='fixtures'){
 const fixtureReport=await replayFixtures();
 await fs.writeFile(out,JSON.stringify({fixtureReport},null,2));console.log(JSON.stringify({fixtureReport},null,2));
}else if(mode==='measure'){
 const cases=measureCases();
 const run=spawnSync(binary,[],{input:JSON.stringify(cases),encoding:'utf8',maxBuffer:1<<28,windowsHide:true});
 if(run.status!==0)throw Error('The native timer failed: '+(run.error??run.stderr));
 const native=JSON.parse(run.stdout),median=ms=>[...ms].sort((a,b)=>a-b)[ms.length>>1],results=[];
 for(const [i,{id,text,runs,snapshot}]of cases.entries()){
  const product=await page.evaluate(item=>window.__rustCbsTime(item),{text,runs,snapshot});
  if(native[i].output!==product.output)throw Error('The outputs differ: '+id);
  results.push({id,inputUnits:text.length,outputUnits:product.output.length,productMs:median(product.ms),nativeMs:median(native[i].ms)});
 }
 await fs.writeFile(out,JSON.stringify({results},null,2));console.log(JSON.stringify(results,null,2));
}else throw Error('Unknown mode '+mode);
}finally{await browser.close()}
