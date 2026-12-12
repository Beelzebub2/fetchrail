// Installed only into a disposable qualification copy, never the shipped package.
const config = FETCHRAIL_BROWSER_FIXTURE;
const browserApi = globalThis.browser ?? globalThis.chrome;
const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
async function bounded(operation, label) {
  let timer;
  try {return await Promise.race([operation,new Promise((_,reject)=>{timer=setTimeout(()=>reject(Error(label+" timed out")),20000);})]);}
  finally {clearTimeout(timer);}
}
const send = async (type, params = {}) => {
  const response = await bounded(browserApi.runtime.sendMessage({ type, ...params }), type);
  if (!response?.ok) throw Error(response?.error ?? "Missing companion response");
  return response.result;
};
async function loaded(id) {
  for (let i = 0; i < 200; i++) { const tab = await browserApi.tabs.get(id); if (tab.status === "complete") return tab; await wait(50); }
  throw Error("Source page did not load");
}
async function run() {
  for (;;) {
    const response = await fetch(config.base + "/claim");
    const claim = await response.json();
    if (claim.stop) return;
    if (claim.ready) break;
    await wait(100);
  }
  const cases = [];
  let step = "configure";
  let tuple;
  const progressTimer = setInterval(()=>void fetch(config.base+"/progress",{method:"POST",body:JSON.stringify({step,cases})}),1000);
  try {
    await bounded(browserApi.storage.local.set({ useBrowserSession: true, automaticDownloads: true }), "Browser storage configuration");
    async function readTuple() {
      const companion = await send("ping");
      return { appVersion: companion.appVersion, extensionVersion: browserApi.runtime.getManifest().version, capabilities: companion.capabilities };
    }
    if (!config.coldBurst) {
      step = "ping";
      tuple = await readTuple();
    }
    step = "private access";
    const driverWindow = await browserApi.windows.getCurrent();
    if (config.generated || config.previewSvg) {
      if (config.family === "chromium" && config.ask) {
        for (let i = 0; i < 50 && !(await browserApi.scripting.getRegisteredContentScripts()).length; i++) await wait(50);
        if (!(await browserApi.scripting.getRegisteredContentScripts()).length) throw Error("No generated file listener after grant");
      }
      const fileName = config.previewSvg ? "preview.svg" : config.ask ? "generated.txt" : "generated.bin";
      step = config.formPost ? "form submission" : config.previewSvg ? "inline image" : "generated download";
      await browserApi.tabs.create({ url: config.base + (config.previewSvg ? "/preview" : "/generated"), windowId: driverWindow.id });
      let transfer;
      for (let i = 0; i < 300; i++) {
        transfer = (await send("getDownloads")).downloads.find(row => row.fileName === fileName);
        if (transfer) break;
        await wait(100);
      }
      if (!transfer) throw Error("No generated file reached the desktop");
      if (config.ask) {
        if (transfer.status !== "paused") throw Error("Expected Fetchrail to ask for a destination");
        for (let i = 0; !config.formPost && i < 50 && (await browserApi.downloads.search({})).length; i++) await wait(50);
        if (!config.formPost && (await browserApi.downloads.search({})).length) throw Error("Brave still owns the file while Fetchrail asks for a destination");
      }
      if (transfer.status === "paused") {
        step = "generated file confirmation";
        const confirmation = await fetch(config.base + "/confirm", { method: "POST", body: JSON.stringify([transfer.id]) });
        if (!confirmation.ok) throw Error(await confirmation.text());
      }
      step = "generated file completion";
      for (let i = 0; i < 300; i++) {
        const rows = (await send("getDownloads")).downloads.filter(row => row.fileName === fileName);
        const remaining = (await browserApi.downloads.search({})).filter(row => row.state !== "interrupted");
        const finished = config.cancelPrompt ? !rows.length || (rows.length === 1 && rows[0].status === "cancelled")
          : rows.length === 1 && rows[0].status === "completed";
        if (finished && !remaining.length) {
          cases.push({ name: config.previewSvg ? "preview" : "generated", state: "passed", id: transfer.id, action: config.cancelPrompt ? "cancel" : "save" });
          await fetch(config.base + "/report", { method: "POST", body: JSON.stringify({ ok: true, tuple, cases }) });
          return;
        }
        await wait(100);
      }
      throw Error("Expected one completed desktop file and no browser duplicate");
    }
    if (config.burst) {
      const login = await browserApi.tabs.create({url:config.base + "/login?session=normal",windowId:driverWindow.id});
      await loaded(login.id);
      step = "burst capture with confirmations pending";
      await Promise.all(Array.from({length:3},(_,i)=>browserApi.tabs.create({url:config.base + "/download-page?file=burst-" + i,windowId:driverWindow.id})));
      let captured;
      const captureDeadline=Date.now()+20000;
      while(Date.now()<captureDeadline) {
        const status=await send("getDownloads");
        captured=status.downloads.filter(row=>/^burst-\d\.bin$/.test(row.fileName)&&row.status!=="cancelled"&&row.handoffCommitted===true);
        if(captured.length===3)break;
        await wait(100);
      }
      if(captured.length!==3)throw Error("Only " + captured.length + "/3 rapid website downloads reached the app");
      if(captured.some(row=>row.status!=="paused"))throw Error("Website captures must await individual confirmation");
      step="burst finish";
      const confirmation=await fetch(config.base+"/confirm",{method:"POST",body:JSON.stringify(captured.map(row=>row.id))});
      if(!confirmation.ok)throw Error(await confirmation.text());
      const {promptCount}=await confirmation.json();
      for(let i=0;i<300;i++) {
        const status=await send("getDownloads");
        if(captured.every(row=>status.downloads.find(other=>other.id===row.id)?.status==="completed"))break;
        if(i===299)throw Error("Burst downloads did not finish");
        await wait(100);
      }
      if((await browserApi.downloads.search({})).some(item=>item.state==="complete"&&/burst-\d\.bin$/.test(item.filename)))throw Error("Burst created a completed browser duplicate");
      cases.push(...captured.map(row=>({name:row.fileName.slice(0,-4),state:"passed",id:row.id})));
      await fetch(config.base+"/report",{method:"POST",body:JSON.stringify({ok:true,tuple:tuple ?? await readTuple(),cases,promptCount})});
      return;
    }
    const privateAllowed = await browserApi.extension.isAllowedIncognitoAccess();
    if(!privateAllowed && !config.normalOnly)throw Error("Private-mode access is a required qualification prerequisite");
    const variants = [{ name: "normal", cookie: "normal" }, ...(!config.normalOnly ? [{ name: "private", cookie: "private", incognito: true }] : [])];
    if (config.family === "firefox") variants.push({ name: "container1", cookie: "container1", cookieStoreId: "firefox-container-1" }, { name: "container2", cookie: "container2", cookieStoreId: "firefox-container-2" });
    variants.push({ name: "direct", cookie: "normal" });
    for (const variant of variants) {
      step = variant.name + " login";
      let tab;
      const login = config.base + "/login?session=" + variant.cookie;
      if (variant.incognito) {
        const window = await browserApi.windows.create({ incognito: true, url: login });tab = window.tabs[0];
      } else tab = await browserApi.tabs.create({ url: login, windowId:driverWindow.id, ...(variant.cookieStoreId ? { cookieStoreId: variant.cookieStoreId } : {}) });
      tab = await loaded(tab.id);
      step = variant.name + " start batch";
      const direct = variant.name === "direct";
      const route = direct ? "/file.bin?file=direct" : "/download-page";
      const result = await send(direct ? "addDownloads" : "startBrowserBatch", {
        tabId: tab.id, items: [{ url: config.base + route }], startPaused: false,
      });
      let complete;
      step = variant.name + " transfer";
      for (let i = 0; i < 600; i++) {
        const status = await send("getDownloads");
        const batch = await send("getBrowserBatch", { tabId: tab.id, incognito: !!variant.incognito });
        const row = status.downloads.find(row => row.fileName === variant.name + ".bin");
        if (row?.status === "failed") throw Error(variant.name + ": " + row.error);
        if (row?.status === "completed" && batch?.status === "complete") { complete = row; break; }
        if (batch?.error) throw Error(variant.name + ": " + batch.error);
        await wait(100);
      }
      if (!complete) throw Error(variant.name + " did not transfer ownership and finish");
      const history = await browserApi.downloads.search({});
      if (history.some(item => item.state === "complete" && item.filename.endsWith(variant.name + ".bin"))) throw Error("Two completed owners for " + variant.name);
      const storage = await browserApi.storage.local.get(null);
      if (JSON.stringify(storage).includes("session=private")) throw Error("Private session data entered shared storage");
      cases.push({ name: variant.name, state: "passed", id: complete.id, batchId: result.id ?? result.batch?.id });
    }
    // A target=_blank link can lose its opener. The website pickup still owns
    // the file after the user confirms the automatic handoff in Fetchrail.
    step = "popup capture";
    const popupSource = await browserApi.tabs.create({ url: config.base + "/download-page?file=popup", windowId: driverWindow.id });
    if (config.family === "chromium") {
      await loaded(popupSource.id);
      const click = await fetch(config.base + "/click-popup", { method: "POST" });
      if (!click.ok) throw Error(await click.text());
    }
    let popup;
    for (let i = 0; i < 200; i++) {
      const status = await send("getDownloads");
      popup = status.downloads.find(row => row.fileName === "popup.bin" && row.handoffCommitted);
      if (popup) break;
      await wait(100);
    }
    if (popup?.status !== "paused") throw Error("The popup download did not reach the Fetchrail confirmation");
    step = "popup confirmation";
    const confirmation = await fetch(config.base + "/confirm", { method: "POST", body: JSON.stringify([popup.id]) });
    if (!confirmation.ok) throw Error(await confirmation.text());
    for (let i = 0; i < 300; i++) {
      const status = await send("getDownloads");
      if (status.downloads.find(row => row.id === popup.id)?.status === "completed") break;
      if (i === 299) throw Error("The popup download did not finish");
      await wait(100);
    }
    if ((await browserApi.downloads.search({})).some(item => item.state === "complete" && item.filename.endsWith("popup.bin"))) throw Error("Two completed owners for popup");
    cases.push({ name: "popup", state: "passed", id: popup.id });
    if(config.normalOnly)cases.push({name:"private",state:"not-run",reason:"Explicit normal-only qualification; private-mode support is not established by this run."});
    await fetch(config.base + "/report", { method: "POST", body: JSON.stringify({ ok: true, tuple, cases }) });
  } catch (error) {
    const recovery = await send("recoveryState", { incognito: true }).catch(() => ({}));
    const appDownloads = (await send("getDownloads").catch(()=>({downloads:[]}))).downloads.map(({id,fileName,status,handoffCommitted,error})=>({id,fileName,status,handoffCommitted,error}));
    const history = (await browserApi.downloads.search({}).catch(()=>[])).map(({id,state,paused,error,bytesReceived,byExtensionId,filename})=>({id,state,paused,error,bytesReceived,byExtensionId,...(config.burst && state === "complete" ? { filename } : {})}));
    const batch = await send("getBrowserBatch").catch(()=>null);
    await fetch(config.base + "/report", { method: "POST", body: JSON.stringify({ ok: false, error: error.message, name:error.name, step, cases, recovery, appDownloads, history, batch }) });
  } finally {clearInterval(progressTimer);}
}
void run();
