import assert from "node:assert/strict";
import { browserFixture } from "./fixtures/extension-browser.mjs";

// Every browser download that stays in the browser leaves a countable reason,
// and the pickup state survives a background-worker restart.
const kept = f => f.saved.pickupStats?.kept ?? {};

for (const family of ["chromium", "firefox"]) {
  for (const kind of ["http", "blob"]) {
    const waiting = await browserFixture(family, { autoAdopt: true });
    if (kind === "blob") waiting.item.url = waiting.item.finalUrl = "blob:https://files.test/waiting";
    waiting.item.bytesReceived = 0;
    waiting.item.totalBytes = -1;
    waiting.create();
    await waiting.settle();
    const search = waiting.api.downloads.search;
    let misses = 0;
    waiting.api.downloads.search = async query => {
      if (misses++ === 0) throw Error("Transient download lookup failure");
      if (misses === 2) return [];
      return search(query);
    };
    await waiting.tick();
    await waiting.tick();
    waiting.item.bytesReceived = 1024;
    waiting.item.totalBytes = 8192;
    await waiting.tick();
    assert.ok(waiting.stages.size || waiting.browserDeliveries.size, family + " retries a temporary " + kind + " lookup failure");
  }
  for (const [code, setup] of [
    ["AUTOMATIC_OFF", f => { f.saved.automaticDownloads = false; }],
    ["EXCLUDED_SITE", f => { f.saved.captureRules = { excludedHosts: ["files.test"] }; }],
    ["EXCLUDED_TYPE", f => { f.saved.captureRules = { excludedExtensions: ["zip"] }; }],
    ["BELOW_MINIMUM", f => { f.saved.captureRules = { minimumBytes: 16384 }; }],
    ["UNKNOWN_SIZE", f => { f.saved.captureRules = { minimumBytes: 1 }; f.item.totalBytes = -1; }],
    ["NOT_HTTP", f => { f.faults.noBrowserDelivery = true; f.item.url = f.item.finalUrl = "blob:https://files.test/generated"; }],
    ["PAUSED_IN_BROWSER", f => { f.item.paused = true; }],
    ["ENDED_IN_BROWSER", f => { f.faults.noBrowserDelivery = true; f.item.state = "complete"; }],
    ["UNSUPPORTED_METHOD", f => { f.faults.noBrowserDelivery = true; f.events.get("before")({ requestId: "form", url: f.item.url, tabId: 1, incognito: false, method: "POST" }); }],
    ["STAGE_REJECTED", f => { f.faults.noBrowserDelivery = true; f.item.url = f.item.finalUrl = "https://files.test/reject.zip"; }],
    // The app refuses a capture whose prompt would exceed the waiting-prompt caps.
    ["PROMPTS_FULL", f => { f.faults.native = request => request.method === "addDownloads"
      ? { accepted: 0, ids: [], errors: [{ index: 0, code: "PROMPTS_FULL", message: "Too many files are waiting for confirmation." }] } : undefined; }],
    ["TRANSPORT", f => { f.faults.offline = true; }],
  ]) {
    const f = await browserFixture(family);
    setup(f);
    await new Promise(setImmediate);
    f.create(); f.create(); await f.settle();
    if (family === "chromium") f.events.get("filename")({ ...f.item }, () => {});
    await f.settle();
    assert.deepEqual(kept(f), { [code]: 1 }, `${family} ${code}: one reason per download, never double-counted`);
    assert.equal(f.saved.pickupStats.recent[0].code, code);
    assert.equal(f.saved.pickupStats.accepted, 0);
    assert.ok(!JSON.stringify(f.saved.pickupStats).includes("files.test"), "Pickup stats hold no URLs");
    const state = await f.send({ type: "recoveryState" });
    assert.deepEqual({ ...state.result.pickup.kept }, { [code]: 1 },"The companion can show why the file stayed in the browser");
  }

  // When desktop supports browserDeliveredHandoff, non-replayable downloads are
  // adopted via syncBrowserDownload instead of being left silently in the browser,
  // while exclusions, PAUSED_IN_BROWSER, PROMPTS_FULL, and TRANSPORT still stay in browser.
  for (const [label, setup] of [
    ["NOT_HTTP", f => { f.item.url = f.item.finalUrl = "blob:https://files.test/generated"; }],
    ["ENDED_IN_BROWSER", f => { f.item.state = "complete"; }],
    ["UNSUPPORTED_METHOD", f => { f.events.get("before")({ requestId: "form", url: f.item.url, tabId: 1, incognito: false, method: "POST" }); }],
    ["STAGE_REJECTED", f => { f.item.url = f.item.finalUrl = "https://files.test/reject.zip"; }],
  ]) {
    const f = await browserFixture(family, { autoAdopt: true });
    setup(f);
    await new Promise(setImmediate);
    f.create();
    if (family === "chromium") f.events.get("filename")({ ...f.item }, () => {});
    await f.settle();
    if (f.item.state === "in_progress") {
      f.item.state = "complete";
      await f.tick();
    }
    assert.equal(f.browserDeliveries.size, 1, `${family} ${label}: non-replayable download is adopted via syncBrowserDownload`);
    assert.deepEqual(kept(f), {}, `${family} ${label}: adopted download is not recorded as dropped`);
    assert.equal(f.saved.pickupStats.accepted, 1);
  }

  // A prompt beyond the app's caps is refused before the browser pauses its
  // download and before any verification request.
  const full = await browserFixture(family);
  full.faults.native = request => request.method === "reservePrompt" ? { room: false } : undefined;
  full.create(); await full.settle();
  if (family === "chromium") full.events.get("filename")({ ...full.item }, () => {});
  await full.settle();
  assert.deepEqual(full.saved.pickupStats.kept, { PROMPTS_FULL: 1 });
  assert.deepEqual(full.actions, [], `${family}: the browser download is never paused`);
  assert.deepEqual(full.calls.map(call => call.method), ["reservePrompt"], `${family}: no verification request`);

  if (family === "firefox") {
    const quick = await browserFixture(family);
    let connections = 0;
    quick.api.runtime.connectNative = host => {
      connections++;
      let receive;
      return {
        onMessage: { addListener(listener) { receive = listener; } },
        onDisconnect: { addListener() {} },
        postMessage(message) { void quick.api.runtime.sendNativeMessage(host, message).then(receive); },
        disconnect() {},
      };
    };
    assert.equal((await quick.send({ type: "ping" })).ok, true);
    quick.item.bytesReceived = 0;
    quick.item.url = quick.item.finalUrl = "https://files.test/file.zip?signature=fixture";
    quick.create();
    await new Promise(setImmediate);
    const reserved = quick.calls.find(call => call.method === "reservePrompt");
    assert.ok(reserved, "Firefox checks prompt capacity before its first positive byte report");
    assert.deepEqual(reserved.params.items, [{ url: "https://files.test" }], "Preflight needs only the origin");
    assert.deepEqual(quick.actions, [], "An early reservation cannot pause or cancel the browser");
    assert.ok(quick.saved.pendingHandoffs[reserved.params.handoffId], "The abort record is durable before first bytes");
    assert.equal((await quick.send({ type: "recoveryState" })).result.handoffs.length, 0, "Live preparation is not an abandoned handoff");
    assert.equal((await quick.send({ type: "returnToBrowser", id: reserved.params.handoffId })).ok, false);
    quick.item.bytesReceived = 1024;
    quick.events.get("changed")({ id: quick.item.id, totalBytes: { current: quick.item.totalBytes } });
    await new Promise(setImmediate);
    await quick.settle();
    const staged = quick.calls.find(call => call.method === "addDownloads");
    assert.equal(staged?.id, reserved.params.handoffId, "Use that reservation when the actual download is verified");
    assert.equal(quick.calls.filter(call => call.method === "reservePrompt").length, 1);
    assert.equal(connections, 1, "The capacity check reuses the native helper opened by ping");
    const optedOut = await browserFixture(family);
    optedOut.saved.automaticDownloads = false;
    optedOut.item.bytesReceived = 0;
    optedOut.create();
    await new Promise(setImmediate);
    assert.deepEqual(optedOut.calls, [], "Automatic pickup off cannot reserve a prompt before bytes arrive");

    const ended = await browserFixture(family, { noBrowserDelivery: true });
    ended.api.downloads.pause = async () => {
      ended.item.state = "complete";
      throw Error("Download cannot be paused in state complete");
    };
    ended.create();
    await ended.settle();
    assert.deepEqual(kept(ended), { ENDED_IN_BROWSER: 1 });
    assert.equal(ended.stages.size, 0, "A completed browser file is never downloaded again");
    assert.deepEqual(ended.actions, [], "The completed browser file and history are kept");

    const endedAdopted = await browserFixture(family, { autoAdopt: true });
    endedAdopted.api.downloads.pause = async () => {
      endedAdopted.item.state = "complete";
      throw Error("Download cannot be paused in state complete");
    };
    endedAdopted.create();
    await endedAdopted.settle();
    assert.equal(endedAdopted.stages.size, 0, "A completed Firefox download adopts without re-fetching HTTP");
    assert.equal(endedAdopted.browserDeliveries.size, 1);
    assert.equal([...endedAdopted.browserDeliveries.values()][0].adopted, true);
  }

  // Attempts and acceptances make the pickup rate measurable.
  const counted = await browserFixture(family, { noBrowserDelivery: true });
  const fresh = { ...counted.item };
  counted.create(); await counted.settle();
  counted.create({ ...fresh, id: 43, url: "https://files.test/reject.zip", finalUrl: "https://files.test/reject.zip" });
  await counted.settle();
  assert.equal(counted.saved.pickupStats.attempted, 2);
  assert.equal(counted.saved.pickupStats.accepted, 1);
  assert.deepEqual(counted.saved.pickupStats.kept, { STAGE_REJECTED: 1 });
  await counted.boot();
  counted.create({ ...fresh, id: 44, url: "https://files.test/third.zip", finalUrl: "https://files.test/third.zip" });
  await counted.settle();
  assert.equal(counted.saved.pickupStats.attempted, 3, "Counts survive a worker restart");
  assert.equal(counted.saved.pickupStats.accepted, 2);

  // Private-window downloads are never recorded in ordinary storage.
  const hidden = await browserFixture(family);
  Object.assign(hidden.item, { incognito: true, url: "blob:https://files.test/private", finalUrl: "blob:https://files.test/private" });
  hidden.create(); await hidden.settle();
  assert.equal(hidden.saved.pickupStats, undefined);

  // A download still waiting for its first bytes resumes that wait after a restart.
  const waiting = await browserFixture(family);
  waiting.item.bytesReceived = 0;
  waiting.create(); await waiting.settle();
  assert.equal(waiting.stages.size, 0);
  waiting.timers.length = 0; // The worker's timers die with it.
  await waiting.boot();
  await waiting.settle();
  waiting.item.bytesReceived = 1; // Byte progress has no change event: only the poll can see it.
  for (let i = 0; i < 10 && !waiting.stages.size; i++) await waiting.tick();
  await waiting.settle();
  assert.equal([...waiting.stages.values()][0]?.committed, true, `${family}: the restarted worker must still take the waiting download`);
  assert.deepEqual(waiting.actions, ["pause", "cancel", "erase"]);

  // A download returned to the browser is never taken again after a restart.
  const returned = await browserFixture(family, { offline: true });
  returned.create(); await returned.settle();
  assert.deepEqual(returned.actions, ["pause", "resume"]);
  returned.faults.offline = false;
  await returned.boot(); await returned.settle();
  returned.events.get("changed")({ id: returned.item.id, paused: { current: false } });
  if (family === "chromium") {
    let released = 0;
    returned.events.get("filename")({ ...returned.item }, () => released++);
    assert.equal(released, 1, "A processed download's filename is released at once");
  }
  for (let i = 0; i < 5; i++) await new Promise(setImmediate);
  await returned.settle();
  assert.deepEqual(returned.actions, ["pause", "resume"], "Restart must not capture a file already left in the browser");

  // The event that wakes a worker can arrive before its pickup state is restored.
  if (family === "chromium") {
    const woken = await browserFixture(family, { offline: true });
    woken.create(); await woken.settle();
    woken.faults.offline = false;
    const session = woken.api.storage.session, get = session.get;
    let restore;
    session.get = key => key === "pickupState" ? new Promise(done => { restore = () => done(get.call(session, key)); }) : get.call(session, key);
    await woken.boot();
    let released = 0;
    woken.events.get("filename")({ ...woken.item }, () => released++);
    for (let i = 0; i < 5; i++) await new Promise(setImmediate);
    assert.equal(woken.evaluate("activeActions"), 1, "A decision waiting for the restore blocks an extension reload");
    restore();
    for (let i = 0; i < 5; i++) await new Promise(setImmediate);
    await woken.settle();
    assert.equal(released, 1, "The held filename is released once the state shows the file was processed");
    assert.deepEqual(woken.actions, ["pause", "resume"], "A woken worker must restore pickup state before deciding");
  }

  if (family === "firefox") {
    const direct = await browserFixture(family);
    direct.item.byExtensionId = direct.api.runtime.id;
    direct.create();
    await direct.settle();
    assert.equal(direct.stages.size, 1, "Our own Firefox HTTP batches must reach the handoff");
  }

  // A download started by another extension is left alone immediately without polling for 5 minutes.
  const otherExt = await browserFixture(family);
  otherExt.item.byExtensionId = "other-extension";
  otherExt.item.bytesReceived = 0;
  otherExt.create(); await otherExt.settle();
  assert.deepEqual(kept(otherExt), { OTHER_EXTENSION: 1 });
  assert.equal(otherExt.timers.length, 0, "Another extension's download must not start a poll timer");

  // A wait that never sees data ends with a reason instead of polling forever.
  const stalled = await browserFixture(family);
  stalled.item.bytesReceived = 0;
  stalled.create(); await stalled.settle();
  stalled.evaluate(`eligibility.get(${stalled.item.id}).started -= 6 * 60 * 1000`);
  await stalled.tick();
  assert.deepEqual(kept(stalled), { NO_DATA: 1 });
  assert.equal(stalled.timers.length, 0, "An expired wait stops polling");
  assert.equal(stalled.evaluate("eligibility.size"), 0);

  // Historical downloads replayed on startup/reload are ignored without inflating pickup stats.
  const historyReplay = await browserFixture(family);
  const oldStart = new Date(Date.now() - 60_000).toISOString();
  historyReplay.create({ ...historyReplay.item, id: 901, state: "complete", startTime: oldStart });
  historyReplay.create({ ...historyReplay.item, id: 902, state: "complete", startTime: oldStart, url: "blob:https://files.test/old", finalUrl: "blob:https://files.test/old" });
  await historyReplay.settle();
  assert.deepEqual(kept(historyReplay), {}, "Historical onCreated replays must not be counted in pickupStats.kept");

  // Own-extension downloads (e.g., Export diagnostics blob:) are ignored silently.
  const selfExport = await browserFixture(family);
  const selfUrl = `blob:${selfExport.api.runtime.getURL("")}diag-1`;
  Object.assign(selfExport.item, { url: selfUrl, finalUrl: selfUrl, filename: "diagnostics.json", byExtensionId: selfExport.api.runtime.id });
  selfExport.create();
  await selfExport.settle();
  assert.equal(selfExport.browserDeliveries.size, 0, "Own extension export must never call syncBrowserDownload");
  assert.equal(selfExport.saved.pickupStats?.attempted ?? 0, 0, "Own extension export must not increment pickupStats.attempted");

  if (family === "chromium") {
    // When Chrome/Brave "Ask where to save" (Save As) is open (empty filename past 200ms),
    // do not pop a duplicate Fetchrail prompt; adopt in-place once the user picks a destination.
    const saveAs = await browserFixture(family);
    Object.assign(saveAs.item, {
      url: "https://wetransfer.com/download/reject.zip",
      finalUrl: "https://wetransfer.com/download/reject.zip",
      filename: "",
    });
    saveAs.create();
    saveAs.events.get("filename")({ ...saveAs.item }, () => {});
    for (let i = 0; i < 15; i++) await new Promise(setImmediate);
    await saveAs.tick();
    assert.equal(saveAs.browserDeliveries.size, 0, "Do not send syncBrowserDownload before user finishes Save As");
    assert.equal(saveAs.evaluate("pendingSaveAsWaits.size"), 1, "Open Save As waits for user destination");
    saveAs.item.filename = "C:\\Users\\test\\Picked\\kit.zip";
    saveAs.events.get("changed")({ id: saveAs.item.id, filename: { current: saveAs.item.filename } });
    await saveAs.settle();
    const delivery = [...saveAs.browserDeliveries.values()][0];
    assert.ok(delivery, "Picking a file in Save As adopts via syncBrowserDownload");
    assert.equal(delivery.autoStart, true);
    assert.equal(delivery.directory, "C:\\Users\\test\\Picked");
    assert.equal(delivery.suggestedFileName, "kit.zip");

    // Cancelling the browser Save As dialog cleans up silently with zero syncBrowserDownload calls.
    const cancelledSaveAs = await browserFixture(family);
    Object.assign(cancelledSaveAs.item, {
      url: "https://wetransfer.com/download/reject.zip",
      finalUrl: "https://wetransfer.com/download/reject.zip",
      filename: "",
    });
    cancelledSaveAs.create();
    cancelledSaveAs.events.get("filename")({ ...cancelledSaveAs.item }, () => {});
    for (let i = 0; i < 15; i++) await new Promise(setImmediate);
    await cancelledSaveAs.tick();
    assert.equal(cancelledSaveAs.browserDeliveries.size, 0);
    cancelledSaveAs.item.state = "interrupted";
    cancelledSaveAs.item.error = "USER_CANCELED";
    cancelledSaveAs.events.get("changed")({ id: cancelledSaveAs.item.id, state: { current: "interrupted" } });
    await cancelledSaveAs.settle();
    assert.equal(cancelledSaveAs.browserDeliveries.size, 0);
    assert.equal(cancelledSaveAs.evaluate("pendingSaveAsWaits.size"), 0);
  }

  console.log(`PASS ${family}: explainable pickup reasons, pickup counts and restart-safe pickup state`);
}
