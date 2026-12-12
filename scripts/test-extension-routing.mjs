import assert from "node:assert/strict";
import { browserFixture } from "./fixtures/extension-browser.mjs";

{
  const faults = { permission: true };
  const f = await browserFixture("chromium", faults);
  assert.equal(f.api.webRequest, undefined, "Optional webRequest stays undefined before user grant");
  assert.equal(f.events.has("headers"), false, "Chromium has no webRequest observers before site access");
  assert.equal(f.webRequestRegistrations, 0, "Chromium must not call webRequest.addListener before optional permissions are granted");
  f.events.get("permissionAdded")({ permissions: ["storage"] });
  assert.equal(f.events.has("headers"), false, "An unrelated grant cannot enable observation");
  assert.equal(f.webRequestRegistrations, 0);

  faults.permission = false;
  f.events.get("permissionAdded")({ permissions: ["webRequest"], origins: ["http://*/*", "https://*/*"] });
  for (const event of ["before", "headers", "redirect", "response", "requestError"]) {
    assert.ok(f.events.has(event), `${event} is registered after the optional webRequest + host grant`);
  }
  f.events.delete("headers");
  // Simulate MV3 cold worker wake: permissions.contains does not resolve during startup.
  let resolveContains;
  f.api.permissions.contains = () => new Promise(r => { resolveContains = r; });
  await f.boot();
  assert.ok(f.events.has("headers"), "With optional webRequest granted, register synchronously on turn 1 before async permissions.contains resolves");
  resolveContains?.(true);
  f.api.permissions.contains = async () => !faults.permission;

  faults.permission = true;
  f.saved.useBrowserSession = true;
  f.events.get("storage")({ useBrowserSession: { newValue: true } }, "local");
  f.events.get("permissionRemoved")({ permissions: ["webRequest"] });
  for (const event of ["before", "headers", "redirect", "response", "requestError"]) {
    assert.equal(f.events.has(event), false, `${event} is detached when optional webRequest access is removed`);
  }
  await assert.rejects(() => f.evaluate("ensureSessionPermission()"), { code: "SESSION_PERMISSION_REQUIRED" });

  faults.permission = false;
  f.events.get("permissionAdded")({ permissions: ["webRequest"], origins: ["http://*/*", "https://*/*"] });
  assert.ok(f.events.has("headers"), "Re-granting site access attaches observers cleanly after removal");
}

for (const family of ["chromium", "firefox"]) {
  for (const [label, rules, overrides] of [
    ["exact website", { excludedHosts: ["files.test"] }, {}],
    ["subdomain", { excludedHosts: ["test"] }, {}],
    ["referring website", { excludedHosts: ["refer.test"] }, { referrer: "https://refer.test/downloads", url: "https://cdn.other.test/file.zip", finalUrl: "https://cdn.other.test/file.zip" }],
    ["file extension", { excludedExtensions: ["zip"] }, {}],
    ["minimum size", { minimumBytes: 16384 }, {}],
    ["unknown size", { minimumBytes: 1 }, { totalBytes: -1 }],
  ]) {
    const f = await browserFixture(family);
    f.saved.captureRules = rules;
    Object.assign(f.item, overrides);
    f.create(); await f.settle();
    assert.deepEqual(f.actions, [], `${label}: excluded downloads must stay in the browser`);
    assert.equal(f.item.paused, false);
    assert.equal(f.stages.size, 0);
    if (family === "chromium") {
      let released = 0;
      f.events.get("filename")({ ...f.item }, () => released++);
      assert.equal(released, 1, `${label}: the filename decision must be released`);
    }
  }
  const allowed = await browserFixture(family);
  allowed.saved.captureRules = { excludedHosts: ["other.test"], excludedExtensions: ["mp4"], minimumBytes: 4096 };
  allowed.create(); await allowed.settle();
  assert.deepEqual(allowed.actions, ["pause", "cancel", "erase"], "Rules must not prevent ordinary eligible downloads");
  for (const changes of [{ paused:true }, { danger:"dangerous" }, { state:"complete" }, { byExtensionId:"other" }, { url:"blob:local", finalUrl:"blob:local" }]) {
    const f=await browserFixture(family); Object.assign(f.item,changes); f.create(); await f.settle();
    assert.deepEqual(f.actions,[]); assert.equal(f.stages.size,0);
    if(family==="chromium") { let released=0;f.events.get("filename")({...f.item},()=>released++);assert.equal(released,1);assert.equal(f.stages.size,0); }
  }
  for (const incognito of [false,true]) {
    const f=await browserFixture(family); f.saved.useBrowserSession=true; f.item.incognito=incognito; await f.boot();
    f.events.get("headers")({ requestId:"one", url:f.item.url, tabId:1, incognito, method:"GET", frameId:3,
      requestHeaders:[{name:"cookie",value:"synthetic-session=1"},{name:"Cookie",value:"extra=2"},{name:"Origin",value:"https://files.test"},{name:"X-Unrelated",value:"never-forward"}] });
    await new Promise(setImmediate); f.create(); f.create(); await f.settle();
    assert.deepEqual(f.actions,["pause","cancel","erase"]);
    const request=f.calls.find(c=>c.method==="addDownloads");
    assert.deepEqual(request.params.items[0].requestContext,{cookie:"synthetic-session=1; extra=2",origin:"https://files.test"});
    assert.equal(f.stages.size,1); assert.ok(!JSON.stringify(f.saved).includes("synthetic-session"));
    if(incognito) assert.ok(!JSON.stringify(f.session).includes("files.test"));
  }
  // The before-redirect hop and the final GET may share one webRequest ID.
  // Replay only the final request's own credentials, even when it changes site.
  // Firefox download items have no finalUrl: they keep the URL the chain began at.
  for (const mode of ["finalHeaders", "originalItemUrl", "excludedDestination", "finalUnobserved"]) {
    const f = await browserFixture(family);
    f.saved.useBrowserSession = true; await f.boot();
    // An allowed site may redirect to one the user excluded from automatic capture.
    if (mode === "excludedDestination") f.saved.captureRules = { excludedHosts: ["other.test"] };
    const original = f.item.url, destination = "https://cdn.other.test/final.zip";
    const start = { requestId: "redirecting", url: original, tabId: 1, incognito: false, method: "GET" };
    f.events.get("headers")({ ...start, requestHeaders: [{ name: "Cookie", value: "source-session" }, { name: "Authorization", value: "source-authorization" }] });
    f.events.get("redirect")({ ...start, redirectUrl: destination, statusCode: 302 });
    if (mode !== "finalUnobserved") {
      if (mode === "finalHeaders") f.item.finalUrl = destination;
      // Firefox ends the paused channel, which removes the observation.
      else f.faults.afterPause = () => f.events.get("requestError")({ requestId: "redirecting", incognito: false });
      const final = { ...start, url: destination };
      f.events.get("before")(final);
      f.events.get("headers")({ ...final, requestHeaders: [{ name: "Cookie", value: "cdn-session" }] });
    }
    await new Promise(setImmediate);
    f.create();
    if (mode === "excludedDestination") {
      await f.settle();
      for (let i = 0; i < 5; i++) await new Promise(setImmediate);
      assert.deepEqual(f.actions, [], "A redirect to an excluded site never pauses the browser download");
      assert.equal(f.calls.some(call => call.method === "addDownloads"), false);
      assert.deepEqual({ ...f.saved.pickupStats.kept }, { EXCLUDED_SITE: 1 });
    } else if (mode !== "finalUnobserved") {
      await f.settle();
      assert.deepEqual(f.actions, ["pause", "cancel", "erase"]);
      const request = f.calls.find(call => call.method === "addDownloads").params.items[0];
      assert.equal(request.url, destination);
      assert.deepEqual(request.requestContext, { cookie: "cdn-session" });
    } else {
      // DownloadItem can still display the original URL if the redirect's last
      // request did not yield an observable final URL. With noBrowserDelivery,
      // the session failure stays in the browser with its reason code.
      const legacy = await browserFixture(family, { noBrowserDelivery: true });
      legacy.saved.useBrowserSession = true; await legacy.boot();
      const s = { requestId: "redirecting", url: original, tabId: 1, incognito: false, method: "GET" };
      legacy.events.get("headers")({ ...s, requestHeaders: [{ name: "Cookie", value: "source-session" }] });
      legacy.events.get("redirect")({ ...s, redirectUrl: destination, statusCode: 302 });
      await new Promise(setImmediate);
      legacy.create();
      for (let i = 0; i < 20; i++) await new Promise(setImmediate);
      await legacy.tick();
      assert.deepEqual(legacy.actions, []);
      assert.equal(legacy.stages.size, 0);
      assert.equal(legacy.saved.recentOutcomes[0].code, "SESSION_UNAVAILABLE");
    }
  }
  // A request first matched after the pause still answers to the exclusions.
  {
    const f = await browserFixture(family);
    f.saved.useBrowserSession = true; await f.boot();
    f.saved.captureRules = { excludedHosts: ["other.test"] };
    const chain = (requestId, destination) => {
      const start = { requestId, url: f.item.url, tabId: 1, incognito: false, method: "GET" };
      f.events.get("headers")({ ...start, requestHeaders: [{ name: "Cookie", value: "source-session" }] });
      f.events.get("redirect")({ ...start, redirectUrl: destination, statusCode: 302 });
      f.events.get("headers")({ ...start, url: destination, requestHeaders: [{ name: "Cookie", value: "destination-session" }] });
    };
    chain("first", "https://cdn.allowed.test/final.zip");
    f.faults.afterPause = () => {
      f.events.get("requestError")({ requestId: "first", incognito: false });
      chain("second", "https://cdn.other.test/final.zip");
    };
    await new Promise(setImmediate);
    f.create(); await f.settle();
    for (let i = 0; i < 5; i++) await new Promise(setImmediate);
    assert.deepEqual(f.actions, ["pause", "resume"], "An exclusion found after the pause returns the file to the browser");
    assert.equal(f.calls.some(call => call.method === "addDownloads"), false);
    assert.deepEqual({ ...f.saved.pickupStats.kept }, { EXCLUDED_SITE: 1 });
  }
  // Real Firefox can deliver the download before its private/container headers.
  for (const cookieStoreId of ["firefox-private", "firefox-container-1"]) {
    const late = await browserFixture(family);
    const incognito = cookieStoreId === "firefox-private";
    late.saved.useBrowserSession = true;
    Object.assign(late.item, { incognito, cookieStoreId });
    await late.boot(); late.create();
    for (let i = 0; i < 20; i++) await new Promise(setImmediate);
    assert.equal(late.stages.size, 0, "A download cannot capture without matching headers");
    const details = { requestId:"late", url:late.item.url, tabId:1, incognito, cookieStoreId, method:"GET" };
    late.events.get("before")(details);
    for (let i = 0; i < 20; i++) await new Promise(setImmediate);
    assert.equal(late.stages.size, 0, "A request without headers is not session evidence");
    late.events.get("headers")({ ...details, requestHeaders:[{name:"Cookie", value:"late-session"}] });
    await late.settle();
    assert.deepEqual(late.actions, ["pause", "cancel", "erase"]);
    assert.equal(late.calls.find(c=>c.method==="addDownloads").params.items[0].requestContext.cookie, "late-session");
    if (incognito) assert.ok(!JSON.stringify(late.session).includes("late-session"));
  }
  const missing = await browserFixture(family);
  missing.saved.useBrowserSession = true; await missing.boot(); missing.create();
  for (let i = 0; i < 20; i++) await new Promise(setImmediate);
  missing.events.get("headers")({requestId:"other-context", url:missing.item.url, tabId:1, incognito:true, method:"GET", requestHeaders:[{name:"Cookie",value:"wrong-session"}]});
  await new Promise(setImmediate);
  await missing.tick();
  assert.equal(missing.stages.size, 0, "Missing evidence cannot borrow a different private context");
  assert.deepEqual(missing.actions, [], "Evidence timeout preserves browser ownership");
  for(const mode of ["cancel","userCompleted","safetyChanged"]) {
    const f=await browserFixture(family);
    if(mode==="cancel") f.faults.cancel=true;
    else f.faults.afterStage=item=>{if(mode==="userCompleted"){item.state="complete";item.paused=false;}else item.danger="dangerous";};
    f.create();await f.settle();assert.equal([...f.stages.values()][0].state,"aborted");assert.equal(f.actions.includes("erase"),false);
    if(mode==="cancel")assert.equal(f.item.paused,false);
  }
  const stoppedChannel=await browserFixture(family);
  stoppedChannel.saved.useBrowserSession=true;await stoppedChannel.boot();
  stoppedChannel.events.get("headers")({requestId:"channel",url:stoppedChannel.item.url,tabId:1,incognito:false,method:"GET",requestHeaders:[{name:"Cookie",value:"channel-session"}]});
  await new Promise(setImmediate);
  stoppedChannel.faults.afterPause = () => {
    stoppedChannel.events.get("requestError")({ requestId: "channel", incognito: false });
    if (family === "firefox") stoppedChannel.events.get("before")({ requestId: "paused-channel", url: stoppedChannel.item.url,
      tabId: 1, incognito: false, method: "GET" });
  };
  stoppedChannel.create();await stoppedChannel.settle();
  assert.equal(stoppedChannel.calls.find(c=>c.method==="addDownloads").params.items[0].requestContext.cookie,"channel-session","Pausing must not discard the matched session context");
  const f=await browserFixture(family);f.saved.automaticDownloads=false;f.create();await f.settle();assert.equal(f.calls.length,0);
  if(family==="firefox") {
    const slow=await browserFixture(family);slow.item.bytesReceived=0;slow.create();await slow.settle();assert.equal(slow.actions.length,0);
    for(let i=0;i<12;i++)await slow.tick();slow.item.bytesReceived=1;await slow.tick();assert.equal([...slow.stages.values()][0].committed,true);
  }
  // Separate IDs must advance independently, even while the first native GET is slow.
  let releaseFirst;
  const firstBlocked=new Promise(resolve=>{releaseFirst=resolve;});
  const burst=await browserFixture(family,{native:async request=>{
    if(request.method==="addDownloads"&&request.params.items[0].url.endsWith("/0.zip"))await firstBlocked;
  }});
  const downloads=Array.from({length:3},(_,i)=>({...burst.item,id:100+i,url:`https://files.test/${i}.zip`,finalUrl:`https://files.test/${i}.zip`,
    filename:`C:\\Downloads\\${i}.zip`,bytesReceived:family==="chromium"?0:1}));
  const released=[];
  for(const item of downloads){
    burst.create(item);burst.create(item);
    if(family==="chromium")assert.equal(burst.events.get("filename")({...item},()=>released.push(item.id)),true);
  }
  for(let i=0;i<50;i++)await new Promise(setImmediate);
  assert.equal(burst.calls.filter(c=>c.method==="addDownloads").length,3,"All rapid clicks must reach verification without waiting for the first handoff or a progress poll");
  assert.equal([...burst.stages.values()].filter(stage=>stage.committed).length,2,"A slow first file must not block its siblings");
  if(family==="chromium")assert.deepEqual(released.sort(),[101,102],"Only the resolved filename decisions may be released");
  releaseFirst();await burst.settle();
  assert.equal([...burst.stages.values()].filter(stage=>stage.committed).length,3);
  if(family==="chromium")assert.deepEqual(released.sort(),[100,101,102]);
  assert.equal(new Set(burst.calls.filter(c=>c.method==="addDownloads").map(c=>c.id)).size,3);
  for(const item of downloads)assert.deepEqual(burst.downloadActions.filter(action=>action.id===item.id).map(action=>action.action),family==="chromium"?["cancel","erase"]:["pause","cancel","erase"]);
  let releaseStartup;
  const startup=new Promise(resolve=>{releaseStartup=resolve;});
  const cold=await browserFixture(family,{native:async request=>{if(request.method==="ping")await startup;}});
  for(let i=0;i<8;i++)cold.create({...cold.item,id:200+i,url:`https://files.test/cold-${i}.zip`,finalUrl:`https://files.test/cold-${i}.zip`});
  for(let i=0;i<50;i++)await new Promise(setImmediate);
  assert.equal([...cold.items.values()].filter(item=>item.id>=200&&item.paused).length,8,"All browser transfers must be held during a slow companion startup");
  assert.equal(Object.keys(cold.saved.pendingHandoffs).length,8,"Every held transfer needs its own durable intent");
  assert.equal(cold.calls.filter(call=>call.method==="ping").length,1,"Concurrent captures should wake the desktop app with one shared readiness probe");
  releaseStartup();await cold.settle();assert.equal(cold.stages.size,8);
  assert.ok([...cold.stages.values()].every(stage=>stage.committed));
  cold.create({...cold.item,id:208,url:"https://files.test/cold-again.zip",finalUrl:"https://files.test/cold-again.zip"});
  await cold.settle();
  assert.equal(cold.calls.filter(call=>call.method==="ping").length,2,"The next download should recheck readiness after a prior launch");
  let desktopAvailable = false;
  const reboot = await browserFixture(family,{native:async request=>{
    if(request.method==="ping"&&!desktopAvailable)throw Error("Desktop app unavailable");
  }});
  reboot.create();await reboot.settle();
  assert.equal(reboot.item.paused,false,"A failed cold start must return ownership to the browser");
  assert.equal(reboot.stages.size,0);
  desktopAvailable = true;
  reboot.create({...reboot.item,id:209,url:"https://files.test/after-restart.zip",finalUrl:"https://files.test/after-restart.zip"});
  await reboot.settle();
  assert.equal(reboot.calls.filter(call=>call.method==="ping").length,2,"A failed wakeup must not block a later attempt");
  assert.equal([...reboot.stages.values()].filter(stage=>stage.committed).length,1);
  const partial=await browserFixture(family);
  for(let i=0;i<3;i++) {
    const url=`https://files.test/${i===1?"reject":i}.zip`;
    partial.create({...partial.item,id:300+i,url,finalUrl:url});
  }
  await partial.settle();
  assert.equal([...partial.stages.values()].filter(stage=>stage.committed).length,2,"A rejected sibling cannot discard accepted files");
  assert.equal(partial.items.get(301).paused,false);
  assert.deepEqual(partial.downloadActions.filter(action=>action.id===301).map(action=>action.action),["pause","resume"]);
  if(family==="chromium") {
    for(const failure of ["offline","oldApp","permission","intent","automaticOff"]) {
      const fallback=await browserFixture(family,{[failure]:true});
      if(failure==="permission")fallback.saved.useBrowserSession=true;
      if(failure==="automaticOff")fallback.saved.automaticDownloads=false;
      await fallback.boot();fallback.item.bytesReceived=0;fallback.create();
      let releases=0;
      assert.equal(fallback.events.get("filename")({...fallback.item},()=>releases++),true);
      await fallback.settle();
      assert.equal(releases,1,`${failure} must release the browser filename decision exactly once`);
      assert.equal(fallback.item.paused,false);assert.equal(fallback.stages.size,0);
      assert.equal(fallback.actions.includes("cancel"),false);
    }
  }
  // Signed-in explicit downloads use a real tab on Chromium. Firefox reports the
  // session scope for its tabless downloads API requests.
  {
    const direct = await browserFixture(family);
    direct.saved.useBrowserSession = true;
    let nextId = 500;
    const emitDownload = ({ url, incognito = false, cookieStoreId, tabId = -1 }) => {
      const id = ++nextId;
      const created = { ...direct.item, id, url, finalUrl: url, incognito, cookieStoreId, startTime: new Date().toISOString() };
      direct.items.set(id, created);
      const req = { requestId: `direct-${id}`, url, tabId, method: "GET",
        ...(family === "firefox" ? { incognito, cookieStoreId } : {}) };
      direct.events.get("before")(req);
      direct.events.get("headers")({ ...req, requestHeaders: [{ name: "Cookie", value: "direct-session" }] });
      queueMicrotask(() => direct.create(created));
      return id;
    };
    if (family === "firefox") direct.api.downloads.download = async options => emitDownload(options);
    else {
      const update = direct.api.tabs.update;
      direct.api.tabs.update = async (id, options) => {
        const tab = await update(id, options);
        emitDownload({ url: options.url, incognito: tab.incognito, tabId: id });
        return tab;
      };
    }
    await direct.boot();
    direct.events.get("menu")({ menuItemId: "fetchrail.download", linkUrl: "https://files.test/context-menu.zip" }, direct.tabs.get(1));
    await direct.settle();
    for (let i = 0; i < 20; i++) await new Promise(setImmediate);
    await direct.settle();
    const sent = direct.calls.find(c => c.method === "addDownloads");
    assert.ok(sent, `${family}: context-menu download with browser session must reach addDownloads`);
    assert.equal(sent.params.items[0].url, "https://files.test/context-menu.zip");
    assert.deepEqual(sent.params.items[0].requestContext, { cookie: "direct-session" });
    assert.equal(direct.saved.browserBatch.status, "complete");
    const followup = { ...direct.item, id: 700, url: "https://files.test/next.zip", finalUrl: "https://files.test/next.zip", startTime: new Date().toISOString() };
    direct.events.get("headers")({ requestId: "after-direct", url: followup.url, tabId: 1, incognito: false,
      method: "GET", requestHeaders: [{ name: "Cookie", value: "next-session" }] });
    direct.create(followup);
    await direct.settle();
    const next = direct.calls.find(c => c.method === "addDownloads" && c.params.items[0].url === followup.url);
    assert.equal(next?.params.source, "clickMonitor", "A completed direct batch cannot claim a later website download");

  }

  // Short-lived target=_blank popup tabs can close before Chromium's async tabs.get resolves.
  for (const incognito of [false, true]) {
    const popup = await browserFixture(family);
    popup.saved.useBrowserSession = true;
    await popup.boot();
    popup.events.get("tabCreated")({ id: 9, windowId: incognito ? 2 : 1, incognito, ...(family === "firefox" && incognito ? { cookieStoreId: "firefox-private" } : {}) });
    popup.tabs.delete(9);
    popup.events.get("tabRemoved")(9, { windowId: incognito ? 2 : 1, isWindowClosing: false });
    const req = { requestId: "popup-dl", url: popup.item.url, tabId: 9, method: "GET",
      ...(family === "firefox" ? { incognito, ...(incognito ? { cookieStoreId: "firefox-private" } : {}) } : {}) };
    popup.events.get("before")(req);
    popup.events.get("headers")({ ...req, requestHeaders: [{ name: "Cookie", value: "popup-session" }] });
    await new Promise(setImmediate);
    Object.assign(popup.item, { incognito, ...(family === "firefox" && incognito ? { cookieStoreId: "firefox-private" } : {}) });
    popup.create(); await popup.settle();
    const sent = popup.calls.find(c => c.method === "addDownloads");
    assert.ok(sent, `${family} incognito=${incognito}: closed download popup tab must retain session observation`);
    assert.deepEqual(sent.params.items[0].requestContext, { cookie: "popup-session" });
    if (incognito) assert.ok(!JSON.stringify(popup.session).includes("popup-session"));
  }

  // Retrying the same download link in the same tab must not fail with cross-tab ambiguity,
  // while genuinely concurrent requests across different tabs still fail closed.
  {
    const retry = await browserFixture(family);
    retry.saved.useBrowserSession = true;
    retry.saved.automaticDownloads = false;
    await retry.boot();
    const sendTrace = (requestId, tabId, cookie) => {
      const req = { requestId, url: retry.item.url, tabId, incognito: false, method: "GET" };
      retry.events.get("headers")({ ...req, requestHeaders: [{ name: "Cookie", value: cookie }] });
      retry.events.get("response")({ ...req, statusCode: 200, responseHeaders: [{ name: "Content-Disposition", value: 'attachment; filename="file.zip"' }, { name: "Content-Type", value: "application/zip" }] });
    };
    sendTrace("attempt-1", 1, "cookie-1");
    await new Promise(setImmediate);
    retry.create({ ...retry.item, id: 601 }); await retry.settle();
    retry.events.get("response")({ requestId: "attempt-1", tabId: 1, incognito: false,
      url: retry.item.url, method: "GET", responseHeaders: [{ name: "Content-Disposition", value: "attachment" }] });
    await new Promise(setImmediate);
    assert.equal(retry.evaluate("recentRequests.size"), 0, "A late response cannot restore an already handled request");
    retry.saved.automaticDownloads = true;
    sendTrace("attempt-2", 1, "cookie-2");
    await new Promise(setImmediate);
    retry.create({ ...retry.item, id: 602, startTime: new Date().toISOString() }); await retry.settle();
    const sent = retry.calls.find(c => c.method === "addDownloads");
    assert.ok(sent, `${family}: retrying in the same tab must succeed`);
    assert.deepEqual(sent.params.items[0].requestContext, { cookie: "cookie-2" });

    // Two live transfers from the same tab can still use different authorization.
    // A previous completed pickup must not make us guess which live GET to replay.
    const ambig = await browserFixture(family, { noBrowserDelivery: true });
    ambig.saved.useBrowserSession = true;
    await ambig.boot();
    for (const [id, cookie] of [["parallel-a", "cookie-a"], ["parallel-b", "cookie-b"]]) {
      const req = { requestId: id, url: ambig.item.url, tabId: 1, incognito: false, method: "GET" };
      ambig.events.get("headers")({ ...req, requestHeaders: [{ name: "Cookie", value: cookie }] });
      ambig.events.get("response")({ ...req, statusCode: 200, responseHeaders: [{ name: "Content-Disposition", value: 'attachment; filename="file.zip"' }] });
    }
    await new Promise(setImmediate);
    ambig.create({ ...ambig.item, id: 603, startTime: new Date().toISOString() });
    await ambig.settle();
    assert.equal(ambig.calls.filter(c => c.method === "addDownloads").length, 0,
      "Ambiguous parallel requests in the same tab must not supply guessed session headers");
    assert.equal(ambig.saved.recentOutcomes.at(0).code, "AMBIGUOUS_SESSION");

    const crossTab = await browserFixture(family, { noBrowserDelivery: true });
    crossTab.saved.useBrowserSession = true;
    crossTab.tabs.set(2, { id: 2, windowId: 1, incognito: false, url: "https://files.test/other" });
    await crossTab.boot();
    for (const [id, tabId] of [["tab-a", 1], ["tab-b", 2]]) {
      const req = { requestId: id, url: crossTab.item.url, tabId, incognito: false, method: "GET" };
      crossTab.events.get("headers")({ ...req, requestHeaders: [{ name: "Cookie", value: id }] });
      crossTab.events.get("response")({ ...req, statusCode: 200, responseHeaders: [{ name: "Content-Disposition", value: 'attachment; filename="file.zip"' }] });
    }
    await new Promise(setImmediate);
    crossTab.create(); await crossTab.settle();
    assert.equal(crossTab.stages.size, 0, `${family}: concurrent attachments across different tabs remain ambiguous`);
    assert.equal(crossTab.saved.recentOutcomes[0].code, "AMBIGUOUS_SESSION");
  }

  // Accepted/enterprise-verified downloads can be captured; unaccepted warnings stay in the browser.
  for (const [danger, captured] of [["accepted", true], ["deepScannedSafe", true], ["allowlistedByPolicy", true], ["file", false], ["uncommon", false]]) {
    const d = await browserFixture(family);
    d.item.danger = danger;
    d.create(); await d.settle();
    assert.equal(d.stages.size, captured ? 1 : 0, `${family} danger=${danger}`);
  }

  if (family === "chromium") {
    // Real Chromium leaves search().filename empty while onDeterminingFilename holds suggest,
    // and can deliver onDeterminingFilename after onCreated already paused a fast body.
    let unblockVerify;
    const verifyGate = new Promise(resolve => { unblockVerify = resolve; });
    const chr = await browserFixture("chromium", {
      native: async req => { if (req.method === "addDownloads") await verifyGate; },
    });
    Object.assign(chr.item, { url: "https://files.test/opaque-id", finalUrl: "https://files.test/opaque-id", filename: "", bytesReceived: 1024, totalBytes: 0 });
    chr.create();
    for (let i = 0; i < 5; i++) await new Promise(setImmediate);
    assert.equal(chr.item.paused, false, "Chromium waits for onDeterminingFilename when onCreated has an empty filename");
    let suggested = 0;
    const held = chr.events.get("filename")({ ...chr.item, filename: "custom-anchor.pdf" }, () => suggested++);
    for (let i = 0; i < 15; i++) await new Promise(setImmediate);
    assert.equal(chr.item.paused, false, "Chromium holds completion via onDeterminingFilename without pausing the stream");
    assert.equal(held, true, "onDeterminingFilename holds completion while verification runs");
    assert.equal(suggested, 0, "suggest must not fire before verification completes");
    unblockVerify();
    await chr.settle();
    assert.equal(suggested, 1, "suggest must fire once routing finishes");
    const captured = chr.calls.find(c => c.method === "addDownloads").params.items[0];
    assert.equal(captured.expectedBytes, undefined, "A zero Chromium byte count is not evidence of a known-size file");
    assert.equal(captured.suggestedFileName, "custom-anchor.pdf",
      "Tentative filename from <a download> or Content-Disposition must survive empty search().filename");

    // Even if routing already started (non-empty initial name) and paused before onDeterminingFilename,
    // a late filename decision is still held and its extension exclusion still applies.
    let releasePing;
    const pingGate = new Promise(resolve => { releasePing = resolve; });
    const lateExt = await browserFixture("chromium", {
      native: async req => { if (req.method === "ping") await pingGate; },
    });
    lateExt.saved.captureRules = { excludedExtensions: ["pdf"] };
    Object.assign(lateExt.item, { url: "https://files.test/download?id=9", finalUrl: "https://files.test/download?id=9", filename: "download", bytesReceived: 512 });
    lateExt.create();
    for (let i = 0; i < 10; i++) await new Promise(setImmediate);
    assert.equal(lateExt.item.paused, true);
    let lateSuggested = 0;
    assert.equal(lateExt.events.get("filename")({ ...lateExt.item, paused: true, filename: "statement.pdf" }, () => lateSuggested++), true);
    assert.equal(lateSuggested, 0);
    releasePing();
    await lateExt.settle();
    assert.equal(lateExt.stages.size, 0, "Late filename must still enforce extension exclusions");
    assert.deepEqual(lateExt.saved.pickupStats.kept, { EXCLUDED_TYPE: 1 });
    assert.equal(lateSuggested, 1);

    const lateTorrent = await browserFixture("chromium");
    Object.assign(lateTorrent.item, { url: "https://files.test/download?id=77", finalUrl: "https://files.test/download?id=77", filename: "", mime: "application/octet-stream", bytesReceived: 0 });
    lateTorrent.create();
    lateTorrent.events.get("filename")({ ...lateTorrent.item, filename: "ubuntu.torrent" }, () => {});
    await lateTorrent.settle();
    assert.equal(lateTorrent.calls.some(c => c.method === "addTorrents"), true, "Opaque URL with .torrent filename in onDeterminingFilename must route to addTorrents");

    let ready;
    const readiness = new Promise(resolve => { ready = resolve; });
    const slowApp = await browserFixture("chromium", {
      native: async req => { if (req.method === "ping") await readiness; },
    });
    Object.assign(slowApp.item, { url: "https://files.test/opaque-torrent", finalUrl: "https://files.test/opaque-torrent", filename: "download", mime: "application/octet-stream" });
    slowApp.create();
    for (let i = 0; i < 10; i++) await new Promise(setImmediate);
    assert.equal(slowApp.item.paused, true);
    slowApp.events.get("filename")({ ...slowApp.item, filename: "distribution.torrent" }, () => {});
    ready();
    await slowApp.settle();
    assert.equal(slowApp.calls.some(c => c.method === "addTorrents"), true,
      "A torrent filename that arrives during app startup cannot be staged as an HTTP file");

    const unicodeName = await browserFixture("chromium");
    Object.assign(unicodeName.item, { url: "https://files.test/download?id=88", finalUrl: "https://files.test/download?id=88", filename: "", bytesReceived: 0 });
    unicodeName.create();
    unicodeName.events.get("filename")({ ...unicodeName.item, filename: String.fromCodePoint(0x1f680).repeat(100) + ".zip" }, () => {});
    await unicodeName.settle();
    const sentName = unicodeName.calls.find(c => c.method === "addDownloads").params.items[0].suggestedFileName;
    assert.ok(sentName.endsWith(".zip") && Buffer.byteLength(sentName, "utf8") <= 255, "Oversized UTF-8 browser filenames fit protocol bounds while keeping their extension");
    assert.equal(sentName.isWellFormed(), true, "Truncation must never split a Unicode code point");
  }

  // Layer 1 request-matching improvements: #fragment stripping, multi-hop redirects,
  // HEAD/OPTIONS preflight filtering, identical duplicate trace deduplication,
  // fromCache traces, and tabId < 0 Service Worker inference (strictly skipped when incognito tab open).
  {
    const frag = await browserFixture(family);
    frag.saved.useBrowserSession = true; await frag.boot();
    frag.events.get("headers")({ requestId: "frag-1", url: "https://files.test/report.zip#page=1", tabId: 1, incognito: false, method: "GET", requestHeaders: [{ name: "Cookie", value: "frag-cookie" }] });
    frag.events.get("headers")({ requestId: "frag-preflight", url: "https://files.test/report.zip", tabId: 1, incognito: false, method: "OPTIONS", requestHeaders: [{ name: "Origin", value: "https://files.test" }] });
    frag.events.get("headers")({ requestId: "frag-dup", url: "https://files.test/report.zip", tabId: 1, incognito: false, method: "GET", requestHeaders: [{ name: "Cookie", value: "frag-cookie" }] });
    await new Promise(setImmediate);
    frag.create({ ...frag.item, id: 801, url: "https://files.test/report.zip#dl", finalUrl: "https://files.test/report.zip#dl" });
    await frag.settle();
    assert.equal(frag.stages.size, 1, `${family}: fragment + preflight + identical duplicate must match cleanly`);

    const cached = await browserFixture(family);
    cached.saved.useBrowserSession = true; await cached.boot();
    cached.events.get("response")({ requestId: "cache-1", url: cached.item.url, tabId: 1, incognito: false, method: "GET", fromCache: true, statusCode: 200, responseHeaders: [{ name: "Content-Type", value: "application/zip" }] });
    await new Promise(setImmediate);
    cached.create({ ...cached.item, id: 802 });
    await cached.settle();
    assert.equal(cached.stages.size, 1, `${family}: cached response without onSendHeaders still matches`);

    if (family === "chromium") {
      const swObs = await browserFixture("chromium");
      swObs.saved.useBrowserSession = true; await swObs.boot();
      swObs.events.get("headers")({ requestId: "sw-req", url: swObs.item.url, tabId: -1, method: "GET", requestHeaders: [{ name: "Cookie", value: "sw-cookie" }] });
      await new Promise(setImmediate);
      assert.equal(swObs.evaluate("recentRequests.size"), 1, "tabId < 0 infers non-private when no incognito tab is open");
      swObs.tabs.set(99, { id: 99, windowId: 2, incognito: true, url: "https://private.test" });
      swObs.events.get("tabCreated")(swObs.tabs.get(99));
      swObs.events.get("headers")({ requestId: "sw-priv", url: "https://files.test/secret.zip", tabId: -1, method: "GET", requestHeaders: [{ name: "Cookie", value: "secret" }] });
      await new Promise(setImmediate);
      assert.equal(swObs.evaluate("recentRequests.size"), 1, "tabId < 0 drops observations whenever an incognito tab exists");
    }
  }

  // Layer 2 fallback on non-replayable HTTP downloads (Service Worker 404, 403 auth, encoded, POST, session unavailable)
  for (const [label, rejectionCode, setup, afterBoot] of [
    ["STAGE_HTTP_ERROR", "STAGE_HTTP_ERROR", () => {}, () => {}],
    ["STAGE_AUTH_REQUIRED", "STAGE_AUTH_REQUIRED", () => {}, () => {}],
    ["STAGE_ENCODED", "STAGE_ENCODED", () => {}, () => {}],
    ["SESSION_UNAVAILABLE", null, f => { f.saved.useBrowserSession = true; }, () => {}],
    ["UNSUPPORTED_METHOD", null, () => {}, f => { f.events.get("before")({ requestId: "post-dl", url: f.item.url, tabId: 1, incognito: false, method: "POST" }); }],
  ]) {
    const f = await browserFixture(family, {
      autoAdopt: true,
      native: rejectionCode ? (req => req.method === "addDownloads"
        ? { accepted: 0, ids: [], errors: [{ index: 0, code: rejectionCode, message: "Fallback to browser" }] }
        : undefined) : undefined,
    });
    setup(f);
    await f.boot();
    afterBoot(f);
    await new Promise(setImmediate);
    if (family === "chromium") {
      f.item.bytesReceived = 0;
      f.create();
      let released = 0;
      f.events.get("filename")({ ...f.item }, () => released++);
      for (let i = 0; i < 5; i++) await new Promise(setImmediate);
      if (label === "SESSION_UNAVAILABLE") await f.tick();
      await f.settle();
      assert.equal(released, 1, `${family} ${label}: filename decision released on fallback`);
      assert.equal(f.actions.includes("pause"), false, `${family} ${label}: Chromium stream never paused`);
    } else {
      f.create();
      for (let i = 0; i < 5; i++) await new Promise(setImmediate);
      if (label === "SESSION_UNAVAILABLE") await f.tick();
      await f.settle();
    }
    assert.equal(f.browserDeliveries.size, 1, `${family} ${label}: seamlessly adopted via syncBrowserDownload`);
    assert.equal(f.item.paused, false, `${family} ${label}: browser stream stays active for adoption`);
    f.item.state = "complete";
    f.events.get("changed")({ id: f.item.id, state: { current: "complete" } });
    await f.settle();
    assert.equal([...f.browserDeliveries.values()][0].adopted, true, `${family} ${label}: completes adoption on browser finish`);
    assert.equal(f.actions.includes("erase"), true);
  }

  console.log(`PASS ${family}: safety, user actions, scoped headers, readiness and duplicate events`);
}
