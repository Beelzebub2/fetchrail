import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { browserFixture } from "./fixtures/extension-browser.mjs";

const source = await readFile(new URL("../browser-extension/src/firefox-attachments.js", import.meta.url), "utf8");
const nextTurn = () => new Promise(setImmediate);

async function setup(faults = {}) {
  const f = await browserFixture("firefox", faults);
  f.saved.useBrowserSession = true;
  await f.boot();
  let allowed = false, listener;
  const removal = f.events.get("permissionRemoved");
  f.api.permissions.contains = async ({ permissions }) => permissions ? allowed : true;
  f.api.permissions.onAdded = { addListener: fn => f.events.set("permissionAdded", fn) };
  f.api.webRequest.onHeadersReceived = {
    hasListener(fn) { return listener === fn; },
    addListener(fn, filter, options) {
      assert.deepEqual([...filter.types], ["main_frame", "sub_frame"]);
      assert.deepEqual([...options], ["blocking", "responseHeaders"]);
      listener = fn;
    },
    removeListener(fn) { if (fn === listener) listener = undefined; },
  };
  f.evaluate(source);
  await nextTurn();
  assert.equal(listener, undefined, "The blocking listener is off by default");
  const grant = async value => {
    allowed = value;
    if (!value) removal({ permissions: ["webRequestBlocking"] });
    f.events.get(value ? "permissionAdded" : "permissionRemoved")({ permissions: ["webRequestBlocking"] });
    await nextTurn();
    assert.equal(typeof listener, value ? "function" : "undefined");
  };
  await grant(true);
  const details = {
    requestId: "attachment", url: f.item.url, tabId: 1, method: "GET", statusCode: 200,
    responseHeaders: [
      { name: "Content-Disposition", value: 'attachment; filename="file.zip"' },
      { name: "Content-Type", value: "application/zip" },
      { name: "Content-Length", value: "262144" },
      { name: "ETag", value: '"fixture"' },
    ],
  };
  return {
    ...f, grant, details,
    observe(request = details) { f.events.get("headers")({ ...request, requestHeaders: [{ name: "Cookie", value: "fixture-session" }] }); },
    intercept(request = details) { return listener?.(request); },
    ended(error, request = details) { f.events.get(error ? "requestError" : "completed")({ ...request, error }); },
    count(method) { return f.calls.filter(call => call.method === method).length; },
  };
}

{
  const f = await setup();
  f.observe();
  assert.equal((await f.intercept()).cancel, true);
  const stage = f.calls.find(call => call.method === "addDownloads");
  assert.equal(stage.params.items[0].requestContext.cookie, "fixture-session");
  assert.equal(stage.params.items[0].expectedEtag, '"fixture"');
  assert.equal(f.count("commitHandoff"), 0);
  assert.equal(Object.values(f.saved.pendingHandoffs)[0].phase, "response-cancelling");
  f.ended("NS_ERROR_ABORT", { ...f.details, requestId: "another" });
  assert.equal(f.count("commitHandoff"), 0);
  f.ended("NS_ERROR_ABORT");
  f.ended("NS_ERROR_ABORT");
  await f.settle();
  assert.equal(f.count("commitHandoff"), 1);
  assert.equal(Object.keys(f.saved.pendingHandoffs).length, 0);
  assert.deepEqual(f.downloadActions, [], "The cancelled response has no download history entry to erase");
}

{
  const f = await setup();
  assert.equal((await f.intercept()).cancel, undefined, "Unobserved requests stay in Firefox");
  await f.settle();
  f.observe();
  assert.equal(await f.intercept({ ...f.details, responseHeaders: f.details.responseHeaders.slice(0, -1) }), undefined);
  assert.equal(f.count("addDownloads"), 0);
  assert.equal((await f.intercept()).cancel, true);
  f.ended(undefined);
  await f.settle();
  assert.equal(f.count("abortHandoff"), 1);
  assert.equal(f.count("commitHandoff"), 0);
}

for (const interruption of ["deadline", "permission removed", "automatic capture disabled"]) {
  let entered, resume;
  const staging = new Promise(resolve => { entered = resolve; });
  const suspended = new Promise(resolve => { resume = resolve; });
  const f = await setup({ async native(request) {
    if (request.method === "addDownloads") { entered(); await suspended; }
  } });
  f.observe();
  const decision = f.intercept();
  await staging;
  if (interruption === "deadline") {
    f.timers.find(timer => timer.ms === 3000).fn();
    assert.equal((await decision).cancel, undefined, "Firefox can proceed while native work is still pending");
  } else if (interruption === "permission removed") {
    await f.grant(false);
  } else {
    f.saved.automaticDownloads = false;
    f.events.get("storage")({ automaticDownloads: { newValue: false } }, "local");
  }
  resume();
  assert.equal((await decision).cancel, undefined, interruption);
  await f.settle();
  assert.equal(f.count("abortHandoff"), 1);
  assert.equal(f.count("commitHandoff"), 0);
}

for (const phase of ["response-staging", "response-cancelling", "response-cancelled"]) {
  const f = await setup();
  f.observe();
  assert.equal((await f.intercept()).cancel, true);
  const [handoff] = Object.values(f.saved.pendingHandoffs);
  handoff.phase = phase;
  await f.boot();
  await f.evaluate("recoverHandoffs()");
  assert.equal(f.count("commitHandoff"), phase === "response-cancelled" ? 1 : 0);
  assert.equal(f.count("abortHandoff"), phase === "response-staging" ? 1 : 0);
  assert.equal(Boolean(f.saved.pendingHandoffs[handoff.id]), phase === "response-cancelling");
  assert.deepEqual(f.downloadActions, []);
}

for (const [label, disposition, expectedName] of [
  ["RFC 6266 multi-parameter filename*", 'attachment; filename="fallback.bin"; filename*=UTF-8\'\'real%20archive.bin', "real archive.bin"],
  ["UTF-8 filename* with extra size parameter", "attachment; filename*=UTF-8''%E6%96%87%E6%A1%A3.pdf; size=4096", "文档.pdf"],
  ["escaped quoted filename", 'attachment; filename="report \\"final\\".pdf"; size=4096', 'report "final".pdf'],
]) {
  const f = await setup();
  const req = {
    ...f.details,
    requestId: `cd-${label}`,
    responseHeaders: [
      { name: "Content-Disposition", value: disposition },
      { name: "Content-Type", value: "application/octet-stream" },
      { name: "Content-Length", value: "4096" },
      { name: "ETag", value: '"rfc6266"' },
    ],
  };
  f.observe(req);
  assert.equal((await f.intercept(req)).cancel, true, label);
  const staged = f.calls.find(call => call.method === "addDownloads");
  assert.equal(staged.params.items[0].suggestedFileName, expectedName, label);
  f.ended("NS_ERROR_ABORT", req);
  await f.settle();
}

{
  const f = await setup();
  const inlineReq = {
    ...f.details,
    requestId: "cd-inline",
    responseHeaders: [
      { name: "Content-Disposition", value: 'inline; filename="preview.pdf"' },
      { name: "Content-Type", value: "application/pdf" },
      { name: "Content-Length", value: "4096" },
      { name: "ETag", value: '"inline"' },
    ],
  };
  f.observe(inlineReq);
  assert.equal(await f.intercept(inlineReq), undefined, "inline Content-Disposition must not trigger attachment pickup");
  assert.equal(f.count("addDownloads"), 0);
}

console.log("PASS Firefox small attachment permission, cancellation, fallback, and restart recovery");
