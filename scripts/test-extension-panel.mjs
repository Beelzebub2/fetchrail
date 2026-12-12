import assert from "node:assert/strict";
import { createServer } from "node:http";
import { readFile, mkdir } from "node:fs/promises";
import { resolve, extname, sep } from "node:path";
import { chromium } from "@playwright/test";

// Render the shipped panel with controlled IPC faults. This does not qualify native messaging.
const root=resolve("browser-extension/dist/chromium"), errors=[];
const server=createServer(async(req,res)=>{
  const path=resolve(root,"."+new URL(req.url,"http://fixture").pathname);
  if(!path.startsWith(root+sep)) return res.writeHead(403).end();
  try {res.setHeader("Content-Type",({".html":"text/html",".js":"text/javascript",".css":"text/css",".woff2":"font/woff2"})[extname(path)]??"application/octet-stream");res.end(await readFile(path));}catch{res.writeHead(404).end();}
});
await new Promise(done=>server.listen(0,"127.0.0.1",done));
const browser=await chromium.launch({headless:true,...(process.env.FETCHRAIL_CHROMIUM_EXECUTABLE?{executablePath:process.env.FETCHRAIL_CHROMIUM_EXECUTABLE}:{channel:process.platform==="win32"?"msedge":"chromium"})});
try {
  const page=await browser.newPage({viewport:{width:450,height:850}});page.on("pageerror",e=>errors.push(e.message));
  await page.addInitScript(()=>{
    const saved={connections:0,queue:"Default"};let listener;
    window.calls=[];window.committed=false;window.failSave=false;
    window.grantWebsiteAccess=true;window.permissionRequests=[];
    // Like Firefox's user-input handling, the gesture lasts for the synchronous
    // dispatch of the change event. Real input runs microtasks between listeners,
    // so a microtask cannot mark its end.
    let permissionGesture=false;
    document.addEventListener("change", event=>{ if(["browser-session","firefox-instant-toggle"].includes(event.target.id))permissionGesture=true; },true);
    window.addEventListener("change", ()=>{ permissionGesture=false; });
    document.addEventListener("click", event=>{ if(event.target.id==="enable-full-pickup")permissionGesture=true; },true);
    window.addEventListener("click", ()=>{ permissionGesture=false; });
    const tabs=[{id:1,title:"Fixture source",url:"https://fixture.test",incognito:false}];
    window.chrome={
      // Extension storage completes in a later task, never within the gesture.
      storage:{local:{async get(){await new Promise(resolve=>setTimeout(resolve));return {...saved};},async set(values){if(window.failSave)throw Error("Save failed");Object.assign(saved,values);listener?.(Object.fromEntries(Object.entries(values).map(([k,newValue])=>[k,{newValue}])),"local");}},onChanged:{addListener(fn){listener=fn;}}},
      permissions:{async contains({permissions}){return permissions?.includes("webRequestBlocking") ? !!window.hasBlockingAccess : !!window.hasWebsiteAccess;},async request(options){
        window.permissionRequests.push({options,permissionGesture});
        if(!permissionGesture)throw Error("Permission must be requested during the initiating gesture");
        if(options.permissions?.includes("webRequestBlocking")) return window.hasBlockingAccess=window.grantBlockingAccess;
        window.hasWebsiteAccess=window.grantWebsiteAccess;
        return window.grantWebsiteAccess;
      },async remove(){window.hasBlockingAccess=false;return true;}},
      tabs:{async query(){return tabs;},async get(){return tabs[0];},async getCurrent(){return {id:2};}},
      runtime:{getManifest:()=>({version:"0.8.2",optional_permissions:window.firefox?['webRequestBlocking']:["webRequest"]}),getURL:p=>location.origin+"/"+p,async sendMessage(m){
        window.calls.push(m);let result={};
        if(m.type==="ping")result={appVersion:"0.8.2",capabilities:["getDownloads"],connectionsPerDownload:4,maxConcurrentDownloads:3,minSegmentSizeMb:1,queues:[{name:"Default"}]};
        if(m.type==="sourceTabs")result=tabs;
        if(m.type==="recoveryState")result={handoffs:[],outcomes:[{id:"outcome",state:"browser",code:"STAGE_REJECTED",time:Date.now()}],pickup:{attempted:4,accepted:3,kept:{STAGE_REJECTED:1,AUTOMATIC_OFF:2},recent:[]}};
        if(m.type==="getDownloads")result={downloads:[{id:"staged",fileName:"waiting.zip",status:"paused",queue:"Default",downloadedBytes:0,totalBytes:1024,speedBps:0,connections:1,segments:[],handoffId:"receipt:0",handoffCommitted:window.committed}],total:1,overview:{currentSpeedBps:0,active:0,queued:0}};
        if(m.type==="getBrowserBatch")result=null;
        if(m.type==="collectLinks")result={items:[{url:"https://fixture.test/file",title:"File",kind:"file"}],warnings:[],source:tabs[0]};
        if(m.type==="addDownloads") {await new Promise(resolve=>window.finishAdd=resolve);result={accepted:1,rejected:0,pending:0,outcomes:[{id:m.items[0].id,state:"accepted"}]};}
        return {ok:true,result};
      }}
    };
  });
  await page.goto(`http://127.0.0.1:${server.address().port}/panel.html`);
  await page.getByText("waiting.zip",{exact:true}).waitFor();
  assert.equal(await page.locator("#version").textContent(), "Ext v0.8.2 · App v0.8.2");
  assert.equal(await page.locator('[data-action="resume"]').count(),0,"Provisional transfer has no Resume control");
  assert.equal(await page.locator('[data-action="cancel"]').count(),1);
  const promptCard = page.locator("#full-pickup-card");
  const enable = page.locator("#enable-full-pickup");
  await promptCard.waitFor();
  assert.match(await promptCard.textContent(), /all websites.*sign-in cookies/s);
  await page.setViewportSize({width:400,height:600});
  await page.locator("#automatic-downloads").click();
  await promptCard.waitFor({state:"hidden"});
  await page.locator("#automatic-downloads").click();
  await promptCard.waitFor();
  await page.evaluate(()=>window.grantWebsiteAccess=false);
  await enable.click();
  await page.getByText(/Website access declined/).waitFor();
  assert.equal(await page.locator("#browser-session").isChecked(),false);
  assert.equal(await promptCard.isVisible(),true);
  assert.equal(await enable.evaluate(button=>button===document.activeElement),true);
  await page.evaluate(()=>window.grantWebsiteAccess=true);
  await enable.click();
  await promptCard.waitFor({state:"hidden"});
  assert.equal(await page.locator("#browser-session").isChecked(),true);
  assert.deepEqual(await page.evaluate(()=>window.permissionRequests.splice(0)),Array.from({length:2},()=>({
    options:{permissions:["webRequest"],origins:["http://*/*","https://*/*"]},permissionGesture:true
  })));
  await page.evaluate(()=>chrome.storage.local.set({useBrowserSession:false}));
  await page.locator("#dismiss-full-pickup").click();
  await promptCard.waitFor({state:"hidden"});
  assert.equal(await page.evaluate(async ()=>(await chrome.storage.local.get("pickupDismissed")).pickupDismissed),true);
  assert.equal(await page.evaluate(()=>window.permissionRequests.length),0,"Not now must not request access");
  assert.equal(await page.locator("#browser-session").isChecked(),false);
  await page.setViewportSize({width:450,height:850});
  await page.locator("#urls").fill("https://fixture.test/first");await page.locator("#add").click();
  await page.waitForFunction(()=>!!window.finishAdd);
  await page.locator("#urls").fill("https://fixture.test/new-edit");
  assert.equal(await page.locator("#add").isDisabled(),true);
  await page.evaluate(()=>window.finishAdd());await page.waitForFunction(()=>!document.querySelector("#add").disabled);
  assert.equal(await page.locator("#urls").inputValue(),"https://fixture.test/new-edit","An accepted reply cannot erase newer edits");
  await page.evaluate(()=>window.committed=true);
  await page.locator('[data-action="resume"]').waitFor();
  await page.locator("#options-open").click();
  const sessionSwitch=page.locator("#browser-session");
  const fastSwitch=page.locator("#firefox-instant-toggle");
  assert.equal(await fastSwitch.isVisible(),false);
  await page.evaluate(()=>window.firefox=true);
  await page.evaluate(()=>window.grantWebsiteAccess=false);
  await sessionSwitch.click();
  await page.getByText("Website access was not granted. Fetchrail will not use your browser sign-in.").waitFor();
  assert.equal(await sessionSwitch.isChecked(),false,"A denied grant keeps sign-in forwarding off");
  await page.evaluate(()=>window.grantWebsiteAccess=true);
  await sessionSwitch.click();
  await page.waitForFunction(()=>document.querySelector("#browser-session").checked&&!document.querySelector("#browser-session").disabled);
  await fastSwitch.waitFor();
  assert.equal(await fastSwitch.isChecked(),false);
  await page.evaluate(()=>window.grantBlockingAccess=false);
  await fastSwitch.click();
  await page.waitForFunction(()=>!document.querySelector("#firefox-instant-toggle").checked&&!document.querySelector("#firefox-instant-toggle").disabled);
  await page.evaluate(()=>window.grantBlockingAccess=true);
  await fastSwitch.click();
  assert.equal(await fastSwitch.isChecked(),true);
  await fastSwitch.click();
  await page.waitForFunction(()=>!document.querySelector("#firefox-instant-toggle").checked&&!document.querySelector("#firefox-instant-toggle").disabled);
  assert.equal(await sessionSwitch.isChecked(),true);
  await sessionSwitch.click();
  await page.waitForFunction(()=>!document.querySelector("#browser-session").checked&&!document.querySelector("#browser-session").disabled);
  await page.evaluate(()=>window.failSave=true);
  await sessionSwitch.click();
  await page.getByText("Save failed").waitFor();
  assert.equal(await sessionSwitch.isChecked(),false,"A failed settings write keeps sign-in forwarding off");
  const prompt=await page.evaluate(()=>window.permissionRequests);
  assert.deepEqual(prompt.filter(entry=>entry.options.origins),Array.from({length:3},()=>({options:{origins:["http://*/*","https://*/*"]},permissionGesture:true})));
  assert.deepEqual(prompt.filter(entry=>entry.options.permissions),Array.from({length:2},()=>({options:{permissions:["webRequestBlocking"]},permissionGesture:true})));
  await page.locator("#sheet-done").click();
  await page.waitForTimeout(500);
  const history=page.getByRole("button",{name:"Capture history",exact:true});
  assert.equal(await page.locator("#capture-sheet").isVisible(),false);
  assert.equal(await page.getByRole("button",{name:"Export diagnostics"}).count(),0);
  await history.click();
  await page.getByRole("dialog",{name:"Capture history"}).waitFor();
  const recoveryText=await page.locator(".capture-recovery").textContent();
  assert.ok(recoveryText.includes("The app could not verify this file"));
  assert.ok(recoveryText.includes("took over 3 of 4 browser downloads it tried. Left in the browser: Catch browser downloads is off (2), The app could not verify this file (1)."),"Pickup reasons are readable");
  const [file]=await Promise.all([page.waitForEvent("download"),page.getByRole("button",{name:"Export diagnostics"}).click()]);
  assert.equal(file.suggestedFilename(),"fetchrail-browser-diagnostics.json");
  assert.equal(JSON.parse(await readFile(await file.path(),"utf8")).pickup.accepted,3);
  await page.keyboard.press("Escape");
  await page.locator("#capture-sheet").waitFor({state:"hidden"});
  assert.equal(await history.evaluate(el=>document.activeElement===el),true);
  // Revoked site access shows #browser-session unchecked, Chromium requests optional webRequest + origins together, and offline mode still exposes local recovery.
  const offlinePage=await browser.newPage({viewport:{width:450,height:850}});offlinePage.on("pageerror",e=>errors.push(e.message));
  await offlinePage.addInitScript(()=>{
    let returned=false, gesture=false;
    window.containsCalls=[];window.chromiumRequests=[];
    document.addEventListener("change", event=>{ if(event.target.id==="browser-session")gesture=true; },true);
    window.addEventListener("change", ()=>{ gesture=false; });
    window.chrome={
      storage:{local:{async get(){return {useBrowserSession:true,automaticDownloads:true};},async set(){}},onChanged:{addListener(){}}},
      permissions:{async contains(q){window.containsCalls.push(q);return false;},async request(q){window.chromiumRequests.push({q,gesture});return true;}},
      tabs:{async query(){return [{id:1,title:"Page",url:"https://fixture.test",incognito:false}];},async get(){return {id:1,incognito:false};},async getCurrent(){return {id:2};}},
      runtime:{getManifest:()=>({version:"0.9.3",optional_permissions:["webRequest"]}),getURL:p=>location.origin+"/"+p,async sendMessage(m){
        if(m.type==="ping")return {ok:false,error:"Fetchrail could not be reached"};
        if(m.type==="sourceTabs")return {ok:true,result:[]};
        if(m.type==="recoveryState")return {ok:true,result:{handoffs:returned?[]:[{id:"h1",phase:"intent",incognito:false}],outcomes:[{id:"o1",state:"browser",code:"AMBIGUOUS_SESSION",time:Date.now()}],pickup:{attempted:1,accepted:0,kept:{TRANSPORT:1},recent:[]}}};
        if(m.type==="returnToBrowser"){returned=true;return {ok:true,result:{}};}
        return {ok:true,result:{}};
      }}
    };
  });
  await offlinePage.goto(`http://127.0.0.1:${server.address().port}/panel.html`);
  await offlinePage.getByRole("heading",{name:"Can't reach Fetchrail"}).waitFor();
  assert.equal(await offlinePage.locator("#version").textContent(), "Ext v0.9.3 · App offline");
  await offlinePage.getByRole("button",{name:"Capture history, recovery needed"}).click();
  await offlinePage.getByText("Fetchrail could not be reached (1)").waitFor();
  await offlinePage.getByText("Several signed-in requests matched this download").waitFor();
  await offlinePage.getByRole("button",{name:"Return to browser"}).click();
  await offlinePage.waitForFunction(()=>![...document.querySelectorAll("button")].some(b=>b.textContent==="Return to browser"));
  await offlinePage.getByRole("button",{name:"Close history"}).click();
  await offlinePage.getByRole("button",{name:"Capture history",exact:true}).waitFor();
  await offlinePage.evaluate(()=>document.querySelector("#options-open").click());
  assert.equal(await offlinePage.locator("#browser-session").isChecked(),false,"Revoked website permission must uncheck Use my browser session");
  assert.deepEqual(await offlinePage.evaluate(()=>window.containsCalls),[{permissions:["webRequest"],origins:["http://*/*","https://*/*"]}],"Chromium checks optional webRequest + website origins on startup");
  await offlinePage.locator("#browser-session").click();
  await offlinePage.waitForFunction(()=>document.querySelector("#browser-session").checked&&!document.querySelector("#browser-session").disabled);
  assert.deepEqual(await offlinePage.evaluate(()=>window.chromiumRequests),[{q:{permissions:["webRequest"],origins:["http://*/*","https://*/*"]},gesture:true}],"Chromium requests optional webRequest + website origins synchronously during the click gesture");
  await offlinePage.close();

  assert.equal(errors.length,0,errors.join("\n"));
  await mkdir("artifacts/extension-browser",{recursive:true});await page.screenshot({path:"artifacts/extension-browser/panel.png"});
  console.log("PASS panel: site access grant, refusal and dismissal, provisional controls, commit refresh, concurrent input edits, shared busy state, failed session preference save and readable recovery");
} finally {await browser.close();await new Promise(done=>server.close(done));}
