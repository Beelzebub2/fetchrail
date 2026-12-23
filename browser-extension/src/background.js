const api = globalThis.browser ?? globalThis.chrome;
const isFirefox = !!api.runtime.getManifest().browser_specific_settings?.gecko;
const HOST_NAME = "com.rrmtools.braid";
const MENU_DOWNLOAD = "fetchrail.download";
const MENU_DOWNLOAD_ALL = "fetchrail.downloadAll";
const UPDATE_ALARM = "fetchrail.extensionUpdate";
const websiteOrigins = ["http://*/*", "https://*/*"];
let activeActions = 0;
let checkingUpdate = false;
const routingDownloads = new Set();
const activeResponseHandoffs = new Set();
const textEncoder = new TextEncoder();
const recentRequests = new Map();
const recentRequestSizes = new Map();
let recentRequestTotalBytes = 0;
let sessionRequestsStored = true;
function setRecentRequest(key, trace) {
  const previousSize = recentRequestSizes.get(key) ?? 0;
  const nextSize = utf8Bytes([key, trace]) + 1;
  recentRequests.delete(key);
  recentRequests.set(key, trace);
  recentRequestSizes.set(key, nextSize);
  recentRequestTotalBytes += nextSize - previousSize;
}
function deleteRecentRequest(key) {
  const previousSize = recentRequestSizes.get(key);
  if (previousSize !== undefined) {
    recentRequestSizes.delete(key);
    recentRequestTotalBytes = Math.max(0, recentRequestTotalBytes - previousSize);
  }
  recentRequests.delete(key);
}
function clearRecentRequests() {
  recentRequests.clear();
  recentRequestSizes.clear();
  recentRequestTotalBytes = 0;
}
const consumedRequests = new Set();
const requestWaiters = new Set();
const tabContexts = new Map();
let useBrowserSession = false;
let captureSessionGeneration = 0;
let capturePolicyGeneration = 0;
let captureInitializationError;
function rememberTab(tab) {
  if (!tab || tab.id == null || tab.id < 0) return;
  tabContexts.delete(tab.id);
  tabContexts.set(tab.id, { incognito: !!tab.incognito, cookieStoreId: tab.cookieStoreId });
  if (tabContexts.size > 500) tabContexts.delete(tabContexts.keys().next().value);
}
const captureReady = Promise.all([
  api.storage.local.get("pendingPrivateHandoffs").then(saved => { for (const handoff of Object.values(saved.pendingPrivateHandoffs ?? {})) privateHandoffs.set(handoff.id, handoff); }),
  api.storage.local.get("recentOutcomes").then(saved => { recentOutcomes = saved.recentOutcomes ?? []; }),
  api.storage.local.get("useBrowserSession").then((saved) => { useBrowserSession = saved.useBrowserSession === true; }),
  api.storage.session?.get("recentRequests"),
  api.storage.local.get("pickupStats").then(saved => { if (saved.pickupStats?.kept) pickupStats = saved.pickupStats; }),
  api.tabs?.query?.({}).then(tabs => { for (const tab of tabs ?? []) rememberTab(tab); }).catch(() => {}),
]).then(async ([, , , saved]) => {
  if (!useBrowserSession) { await api.storage.session?.remove("recentRequests").catch(() => {}); sessionRequestsStored = false; return; }
  for (const [key, trace] of saved?.recentRequests ?? []) {
    if (!trace.incognito && !trace.completedAt && Date.now() - trace.time < 30 * 60 * 1000) setRecentRequest(key, trace);
  }
}).catch(error => { captureInitializationError = error; });
api.storage.onChanged?.addListener((changes, area) => {
  if (area === "local" && (changes.automaticDownloads || changes.captureRules || changes.browserBatch || changes.privateBatchState)) {
    capturePolicyGeneration++;
  }
  if (area === "local" && (changes.useBrowserSession || changes.automaticDownloads)) updateBlobRegistration();
  if (area === "local" && changes.useBrowserSession) {
    captureSessionGeneration++;
    useBrowserSession = changes.useBrowserSession.newValue === true;
    if (!useBrowserSession) {
      clearRecentRequests();
      saveRequests();
    }
  }
});

function stripHash(url) {
  if (!url) return "";
  try { const parsed = new URL(url); parsed.hash = ""; return parsed.href; } catch { return url; }
}
function requestKey(details, url = details.url) {
  return JSON.stringify([!!details.incognito, details.cookieStoreId ?? "", details.requestId ?? `tab:${details.tabId}:${url}`]);
}
function matchingRequest(item) {
  const url = stripHash(item.finalUrl || item.url);
  const rawUrl = stripHash(item.url);
  const matches = [...recentRequests.values()].filter(trace => Date.now() - trace.time < (trace.attachment ? 30 : 5) * 60 * 1000
    && trace.incognito === !!item.incognito && trace.cookieStoreId === item.cookieStoreId
    && (stripHash(trace.url) === url || stripHash(trace.originalUrl) === url
      || (rawUrl && (stripHash(trace.url) === rawUrl || stripHash(trace.originalUrl) === rawUrl))
      || trace.redirectUrls?.some(hop => hop === url || (rawUrl && hop === rawUrl)))
    && (item.tabId == null || item.tabId < 0 || trace.tabId === item.tabId)
    && (!item.startTime || !trace.responseTime || Math.abs(Date.parse(item.startTime) - trace.responseTime) < 5 * 60 * 1000));
  let pool = useBrowserSession && matches.some(trace => trace.headersObserved || trace.fromCache)
    ? matches.filter(trace => trace.headersObserved || trace.fromCache) : matches;
  if (pool.some(trace => trace.method === "GET")) pool = pool.filter(trace => trace.method !== "HEAD" && trace.method !== "OPTIONS");
  // A response attachment is stronger evidence than unrelated XHR traffic.
  const attachments = pool.filter(trace => trace.attachment);
  // Chromium reports <a download> as "other" even when the response is inline.
  // Limit this case to one observed download alongside its own image previews.
  const candidates = attachments.length ? attachments : pool.filter(trace =>
    trace.type === "other" && trace.headersObserved && trace.responseTime
    && trace.mime?.startsWith("image/") && trace.mime.split(";")[0] === item.mime?.split(";")[0]);
  if (candidates.length === 1) {
    const file = candidates[0];
    const otherResource = trace => {
      if (trace === file) return true;
      if (!trace.responseTime) return false;
      if (file.attachment && trace.mime && item.mime && trace.mime.split(";")[0] !== item.mime.split(";")[0]) return true;
      // A displayed image and an explicit attachment can share a URL and MIME.
      // Never choose between accounts, tabs or concurrent attachment requests.
      return trace.type === "image" && trace.method === "GET" && file.type !== "image" && file.method === "GET"
        && trace.tabId === file.tabId && file.tabId >= 0 && trace.url === file.url
        && trace.context?.cookie === file.context?.cookie
        && trace.context?.authorization === file.context?.authorization;
    };
    if (pool.every(otherResource)) return file;
  }
  if (pool.length > 1) {
    const signature = trace => `${stripHash(trace.url)}|${trace.method}|${JSON.stringify(trace.context ?? {})}`;
    const first = signature(pool[0]);
    if (pool.every(trace => signature(trace) === first)) {
      return pool.reduce((latest, trace) => trace.time >= latest.time ? trace : latest);
    }
    throw nativeError("AMBIGUOUS_SESSION", "Several browser requests match this download. Finish it in the browser, or retry from one signed-in tab.");
  }
  return pool[0];
}
function consumeRequest(trace) {
  if (!trace) return;
  const key = requestKey(trace);
  deleteRecentRequest(key);
  // A response or redirect can arrive after this download has been handled.
  consumedRequests.add(key);
  if (consumedRequests.size > 500) consumedRequests.delete(consumedRequests.values().next().value);
  saveRequests();
}

async function observedDownloadRequest(item) {
  if (!useBrowserSession) return matchingRequest(item);
  const observed = () => {
    const trace = matchingRequest(item);
    return trace && (trace.headersObserved || (trace.fromCache && trace.responseTime && trace.method === "GET")) ? trace : null;
  };
  if (observed()) return observed();
  // Download events can precede webRequest delivery. Wake on matching headers,
  // retaining the browser as owner if permission or evidence never arrives.
  await new Promise((resolve, reject) => {
    const finish = error => { clearTimeout(timer); requestWaiters.delete(check); error ? reject(error) : resolve(); };
    const check = () => { try { if (observed()) finish(); } catch (error) { finish(error); } };
    const timer = setTimeout(() => finish(), 1000);
    requestWaiters.add(check);
    check();
  });
  return observed();
}

let savingRequests = false;
let requestStorage = Promise.resolve();
function saveRequests() {
  if (savingRequests) return;
  savingRequests = true;
  queueMicrotask(() => {
    savingRequests = false;
    requestStorage = requestStorage.then(async () => {
      // Optional page access can also be granted for a batch while session
      // support is off. Keep observations in memory for that case only.
      if (!useBrowserSession) {
        if (sessionRequestsStored) {
          await api.storage.session?.remove("recentRequests");
          sessionRequestsStored = false;
        }
        return;
      }
      sessionRequestsStored = true;
      await api.storage.session?.set({ recentRequests: [...recentRequests].filter(([, trace]) => !trace.incognito) });
    }).catch(() => {});
  });
}
async function ensureSessionPermission() {
  if (!useBrowserSession) return;
  const required = isFirefox ? { origins: websiteOrigins } : { permissions: ["webRequest"], origins: websiteOrigins };
  if ((!isFirefox && !api.webRequest) || !api.permissions?.contains || !await api.permissions.contains(required)) {
    clearRecentRequests(); saveRequests();
    throw nativeError("SESSION_PERMISSION_REQUIRED", "Session access is missing or was revoked. Enable browser session access in the companion, then retry. This download stays in the browser.");
  }
}
async function ensureCaptureSession(expected) {
  await ensureSessionPermission();
  if (captureSessionGeneration !== expected) throw nativeError("SESSION_CHANGED", "Browser session access changed during this download. Finish the file in the browser.");
}
api.permissions?.onRemoved?.addListener((removed) => {
  updateBlobRegistration();
  const removedWebRequest = removed?.permissions?.includes("webRequest");
  if (removed && !removed.origins?.length && !removedWebRequest) return;
  if (!isFirefox && (!removed || removedWebRequest || includesWebsiteAccess(removed.origins))) stopRequestObservers?.();
  captureSessionGeneration++;
  clearRecentRequests(); saveRequests();
  if (useBrowserSession) void setBadge("!", "Fetchrail: browser session access changed. Regrant access in the companion before capturing private downloads.");
});
function rememberRequest(details) {
  if (details.tabId < 0 && details.incognito == null) return;
  const now = Date.now(), key = requestKey(details), previous = recentRequests.get(key);
  if (consumedRequests.has(key)) return;
  const sameUrl = previous?.url === details.url;
  if (details.redirectUrl) {
    // A redirect cannot authorize replay with the prior hop's credentials. Keep
    // only where the chain began: Firefox download items report that URL.
    const redirectUrls = Array.isArray(previous?.redirectUrls) ? [...previous.redirectUrls] : [];
    for (const hop of [stripHash(details.url), stripHash(details.redirectUrl)]) {
      if (hop && !redirectUrls.includes(hop) && redirectUrls.length < 16) redirectUrls.push(hop);
    }
    setRecentRequest(key, { incognito: !!details.incognito, cookieStoreId: details.cookieStoreId, tabId: details.tabId,
      requestId: details.requestId, time: now, redirectFrom: previous?.originalUrl ?? details.url, redirectUrls });
    saveRequests();
    return;
  }
  const context = useBrowserSession && previous?.url === details.url && !details.requestHeaders ? { ...previous.context } : {};
  if (useBrowserSession && details.requestHeaders) {
    let cookieOverflow = false;
    for (const header of details.requestHeaders) {
      const name = { origin: "origin", cookie: "cookie", authorization: "authorization", referer: "referer", "user-agent": "userAgent" }[header.name.toLowerCase()];
      if (!name || !header.value || /[\x00-\x1f\x7f]/.test(header.value)) continue;
      if (name === "cookie") {
        if (cookieOverflow) continue;
        const combined = context.cookie ? `${context.cookie}; ${header.value}` : header.value;
        if (utf8Bytes(combined) <= 16384) context.cookie = combined;
        else { delete context.cookie; cookieOverflow = true; }
      } else if (utf8Bytes(header.value) <= 16384) {
        context[name] = header.value;
      }
    }
  }
  for (const [id, trace] of recentRequests) if (now - trace.time > (trace.attachment ? 30 : 5) * 60 * 1000) deleteRecentRequest(id);
  deleteRecentRequest(key);
  const trace = { ...(sameUrl ? previous : {}), incognito: !!details.incognito, cookieStoreId: details.cookieStoreId, tabId: details.tabId,
    frameId: details.frameId, documentId: details.documentId, type: details.type, requestId: details.requestId,
    url: details.url, originalUrl: sameUrl ? previous.originalUrl : previous?.redirectFrom ?? previous?.originalUrl ?? previous?.url,
    redirectUrls: previous?.redirectUrls ?? [],
    method: details.method, context, time: now,
    fromCache: Boolean(details.fromCache || (sameUrl && previous?.fromCache)),
    headersObserved: useBrowserSession && (!!details.requestHeaders || (previous?.url === details.url && previous.headersObserved === true)) };
  if (details.responseHeaders) {
    const headers = Object.fromEntries(details.responseHeaders.map(h => [h.name.toLowerCase(), h.value ?? ""]));
    trace.attachment = /attachment/i.test(headers["content-disposition"] ?? "");
    trace.mime = headers["content-type"]; trace.etag = headers.etag; trace.responseTime = details.timeStamp ?? now;
  }
  setRecentRequest(key, trace);
  // Evict background traffic before response attachments and active batch candidates.
  while (recentRequests.size > 500 || recentRequestTotalBytes > 512000) {
    let expendableKey;
    for (const [id, r] of recentRequests) {
      if (!r.attachment) { expendableKey = id; break; }
    }
    if (expendableKey === undefined) expendableKey = recentRequests.keys().next().value;
    if (expendableKey === undefined) break;
    deleteRecentRequest(expendableKey);
  }
  saveRequests();
  for (const check of requestWaiters) check();
}
let observingRequests = Promise.resolve();
function queueRequest(details) {
  observingRequests = observingRequests.then(() => observeRequest(details)).catch(() => {});
}
async function observeRequest(details) {
  await captureReady;
  if (details.incognito == null) {
    if (details.tabId < 0) {
      // Service Worker or closed-popup requests omit tabId; only infer non-private when
      // at least one known tab exists and none are private.
      if (!tabContexts.size || [...tabContexts.values()].some(t => t.incognito)) return;
      details = { ...details, incognito: false };
    } else {
      // Chromium webRequest omits the private-window flag. Cache it before a
      // short-lived popup can close and prevent an asynchronous tabs.get.
      const tab = tabContexts.get(details.tabId) ?? await api.tabs.get(details.tabId).then(found => (rememberTab(found), found), () => null);
      const previous = [...recentRequests.values()].find(t => t.requestId === details.requestId && t.tabId === details.tabId);
      if (!tab && !previous) return; // Never persist an observation with unknown privacy scope.
      details = { ...details, incognito: tab?.incognito ?? previous.incognito, cookieStoreId: details.cookieStoreId ?? tab?.cookieStoreId ?? previous?.cookieStoreId };
    }
  }
  rememberRequest(details);
}
function observeRequestStart(details) {
  queueRequest(details);
  if (isFirefox && details.method === "GET" && (details.type === "main_frame" || details.type === "sub_frame")) {
    void warmFirefoxPromptPort().catch(() => {});
  }
}
function forgetFailedRequest(details) {
  const key = requestKey(details);
  const trace = recentRequests.get(key);
  if (trace && !trace.attachment) { deleteRecentRequest(key); saveRequests(); }
}
let stopRequestObservers;
function registerRequestObservers() {
  const request = api.webRequest;
  if (!request || stopRequestObservers) return;
  const filter = { urls: websiteOrigins };
  const observers = [
    [request.onSendHeaders ?? request.onBeforeSendHeaders, queueRequest, isFirefox ? ["requestHeaders"] : ["requestHeaders", "extraHeaders"]],
    [request.onBeforeRequest, observeRequestStart],
    [request.onBeforeRedirect, queueRequest],
    [request.onResponseStarted, queueRequest, ["responseHeaders"]],
    [request.onErrorOccurred, forgetFailedRequest],
  ];
  for (const [event, listener, options] of observers) {
    if (options) event?.addListener(listener, filter, options);
    else event?.addListener(listener, filter);
  }
  stopRequestObservers = () => {
    for (const [event, listener] of observers) event?.removeListener(listener);
    stopRequestObservers = undefined;
  };
}
function includesWebsiteAccess(origins) {
  return origins?.some(origin => origin === "<all_urls>" || /^(https?|\*):\/\//.test(origin)) ?? false;
}
// Register synchronously on worker startup so Chromium MV3 delivers the
// webRequest event that wakes an idle service worker. Website access
// remains optional and Chrome restricts which events it delivers.
registerRequestObservers();
if (!isFirefox) {
  api.permissions?.onAdded?.addListener(({ origins, permissions }) => {
    if (includesWebsiteAccess(origins) || permissions?.includes("webRequest")) {
      updateBlobRegistration();
      stopRequestObservers?.();
      registerRequestObservers();
    }
  });
}

let epochPromise;
function browserEpoch() {
  return epochPromise ??= (async () => {
    const saved = await api.storage.session?.get("browserEpoch");
    if (saved?.browserEpoch) return saved.browserEpoch;
    const epoch = crypto.randomUUID();
    await api.storage.session?.set({ browserEpoch: epoch });
    return epoch;
  })();
}
let batchOperations = Promise.resolve();
let privateBatch = null;
let privateBatchPort = null;
async function loadBatch(incognito = false) {
  let batch = incognito ? privateBatch : (await api.storage.local.get("browserBatch")).browserBatch;
  if (incognito && !batch) {
    const saved = (await api.storage.local.get("privateBatchState")).privateBatchState;
    if (saved && !["complete", "stopped"].includes(saved.status)) batch = { ...saved, incognito: true, lost: true, status: "lost", tabIds: [], options: {}, error: "Private page links were cleared when the background process stopped. Recover pending transfers below, then stop this batch and submit the remaining links again." };
  }
  if (batch?.epoch && batch.epoch !== await browserEpoch() && batch.status === "waiting") {
    batch.tabId = null; batch.tabIds = []; batch.status = "browser";
    batch.error = "Browser restarted. Reopen this item in the intended window before continuing.";
  }
  return batch;
}
async function saveBatch(batch) {
  if (batch.incognito) {
    privateBatch = structuredClone(batch);
    await api.storage.local.set({ privateBatchState: { id: batch.id, incognito: true, status: batch.status, index: batch.index, accepted: batch.accepted, skipped: batch.skipped, lost: !!batch.lost,
      items: batch.items.map(item => ({ id: item.id, ...(item.receipt ? { receipt: item.receipt } : {}) })) } });
    updatePrivatePort();
  }
  else await api.storage.local.set({ browserBatch: batch });
}
let privateReconnects = 0, privateReconnectTimer;
function updatePrivatePort() {
  if (isFirefox || !api.runtime.connectNative) return;
  const active = privateHandoffs.size || (privateBatch && ["waiting", "capturing", "recovery"].includes(privateBatch.status));
  if (!active) {
    const port = privateBatchPort; privateBatchPort = null; port?.disconnect();
    clearTimeout(privateReconnectTimer); privateReconnects = 0; return;
  }
  if (privateBatchPort || privateReconnectTimer) return;
  const port = api.runtime.connectNative(HOST_NAME); privateBatchPort = port;
  port.onDisconnect.addListener(() => {
    if (privateBatchPort !== port) return;
    privateBatchPort = null;
    if (privateReconnects++ < 3) privateReconnectTimer = setTimeout(() => { privateReconnectTimer = null; updatePrivatePort(); void recoverHandoffs(); }, Math.min(30000, 1000 * 2 ** privateReconnects));
    else { recoveryNotice = "Fetchrail: private capture connection needs recovery. Open the companion to retry."; void setBadge("!", recoveryNotice); }
  });
}
async function batchForTab(tabId) {
  return privateBatch?.tabIds.includes(tabId) || privateBatch?.tabId === tabId ? privateBatch : loadBatch();
}
function changeBatch(action) {
  const result = batchOperations.then(action);
  batchOperations = result.catch(() => {});
  return result;
}

async function openBatchPage(batch) {
  batch.epoch = await browserEpoch();
  if (batch.index >= batch.items.length) {
    batch.status = "complete";
    batch.tabIds = [];
  } else if (batch.lost) {
    batch.status = "lost";
    await saveBatch(batch);
    return batch;
  } else {
    batch.status = "waiting";
    batch.attempt = (batch.attempt ?? 0) + 1;
    batch.attemptStartedAt = Date.now();
    delete batch.browserDownloadId;
    batch.error = null;
    batch.followSteps = 0;
    batch.direct = isFirefox && batch.direct;
    if (batch.direct) {
      let release; directStart = new Promise(resolve => { release = resolve; });
      try {
        await saveBatch(batch);
        batch.browserDownloadId = await api.downloads.download({ url: batch.items[batch.index].url,
          ...(isFirefox ? { incognito: batch.incognito, ...(batch.cookieStoreId ? { cookieStoreId: batch.cookieStoreId } : {}) } : {}) });
        await saveBatch(batch);
        const [download] = await api.downloads.search({ id: batch.browserDownloadId });
        if (download) queueMicrotask(() => considerDownload(download));
      } finally { release(); directStart = null; }
      return batch;
    }
    if (batch.tabId == null) {
      const tab = await api.tabs.create({ url: "about:blank", active: true, ...(batch.windowId != null ? { windowId: batch.windowId } : {}), ...(isFirefox && batch.cookieStoreId ? { cookieStoreId: batch.cookieStoreId } : {}) });
      if (!!tab.incognito !== !!batch.incognito || (batch.cookieStoreId && tab.cookieStoreId !== batch.cookieStoreId)) throw new Error("The signed-in browser window is no longer available. Open the companion in that window and retry.");
      batch.tabId = tab.id;
    }
    batch.tabIds = [batch.tabId];
    await saveBatch(batch);
    try { await api.tabs.update(batch.tabId, { url: batch.items[batch.index].url, active: true }); }
    catch (error) { batch.status = "browser"; batch.error = "Could not open this page. Reopen it to continue. " + error.message; await saveBatch(batch); throw error; }
  }
  await saveBatch(batch);
  return batch;
}

async function followDownloadButtons(tabId) {
  await api.scripting.executeScript({
    target: { tabId },
    func: () => {
      if (globalThis.fetchrailButtonFollower) return;
      const seen = new Set();
      let clicks = 0;
      let lastClick = 0;
      let checking = false;
      const tick = async () => {
        if (checking || clicks >= 20 || Date.now() - lastClick < 2500) return;
        // Leave login, CAPTCHA and ambiguous buttons to the person using the page.
        if (document.querySelector('iframe[src*="recaptcha"], iframe[src*="hcaptcha"], iframe[src*="challenges.cloudflare.com"]')) return;
        const candidates = [...document.querySelectorAll('a[href], button, input[type="submit"], input[type="button"], [role="button"]')].filter((element) => {
          const text = (element.textContent || element.value || element.getAttribute("aria-label") || "").trim().replace(/\s+/g, " ");
          return /^(download( now| file| link)?|free download|slow download|generate download link|create download link|get download link|continue to download|download \([\d.]+\s*(kb|mb|gb)\))$/i.test(text)
            && !element.disabled && element.getAttribute("aria-disabled") !== "true" && element.getClientRects().length > 0;
        });
        if (candidates.length !== 1) return;
        const element = candidates[0];
        const signature = location.href + "|" + (element.href || element.form?.action || "") + "|" + (element.id || "") + "|" + (element.textContent || element.value || "");
        if (seen.has(signature)) return;
        seen.add(signature);
        lastClick = Date.now();
        checking = true;
        try {
          const response = await (globalThis.browser ?? globalThis.chrome).runtime.sendMessage({ type: "downloadStep" });
          if (response?.click) { clicks++; element.click(); }
          else globalThis.fetchrailButtonFollower?.();
        } catch { globalThis.fetchrailButtonFollower?.(); }
        finally { checking = false; }
      };
      const observer = new MutationObserver(tick);
      observer.observe(document.documentElement, { childList: true, subtree: true, attributes: true });
      const timer = setInterval(tick, 1000);
      globalThis.fetchrailButtonFollower = () => { clearInterval(timer); observer.disconnect(); delete globalThis.fetchrailButtonFollower; };
      tick();
    },
  });
}

async function stopFollowingButtons(tabIds) {
  if (!api.scripting) return;
  await Promise.all(tabIds.map((tabId) => api.scripting.executeScript({ target: { tabId }, func: () => globalThis.fetchrailButtonFollower?.() }).catch(() => {})));
}

api.tabs?.onUpdated?.addListener((tabId, change, tab) => {
  rememberTab(tab);
  if (change.status !== "complete") return;
  void changeBatch(async () => {
    const batch = await batchForTab(tabId);
    if (batch?.status === "waiting" && batch.followButtons && batch.tabIds.includes(tabId)) {
      await followDownloadButtons(tabId).catch(async (error) => {
        batch.error = "Follow the download buttons manually on this page. " + error.message;
        await saveBatch(batch);
      });
    }
  });
});

async function startBrowserBatch(items, options, followButtons = false, sourceTab = null, direct = false, identity = {}) {
  if (!Array.isArray(items) || !items.length || items.length > 1000) throw new Error("Choose between 1 and 1,000 download pages.");
  const unique = new Map();
  for (const item of items) {
    const url = new URL(item.url);
    if (!["http:", "https:"].includes(url.protocol)) throw new Error("Only HTTP and HTTPS pages are supported.");
    const itemOptions = {};
    for (const name of ["directory", "queue", "scheduledFor", "startPaused", "connections", "speedLimitBps", "expectedSha256"]) {
      if (item.options?.[name] != null) itemOptions[name] = item.options[name];
    }
    unique.set(url.href, { id: item.id ?? crypto.randomUUID(), url: url.href, ...(Object.keys(itemOptions).length ? { options: itemOptions } : {}) });
  }
  await nativeRequest("ping");
  return changeBatch(async () => {
    const browserBatch = await loadBatch(!!sourceTab?.incognito);
    if (browserBatch && !["complete", "stopped"].includes(browserBatch.status)) throw new Error("Finish or stop the current browser batch first.");
    const batch = { direct, ...identity, id: identity.batchId ?? crypto.randomUUID(), items: [...unique.values()], options, followButtons, incognito: !!sourceTab?.incognito,
      cookieStoreId: sourceTab?.cookieStoreId, sourceFrameId: sourceTab?.frameId, epoch: await browserEpoch(), windowId: sourceTab?.windowId, index: 0, accepted: 0, skipped: 0, tabId: null, tabIds: [] };
    await saveBatch({ ...batch, status: "preparing" });
    if (batch.desktopRequestId) try { await nativeRequest("finishBrowserRequest", { downloadId: batch.desktopRequestId, consumerId: batch.consumerId, batchId: batch.id, completed: true }); }
    catch (error) { batch.status = "binding"; batch.error = "Desktop acknowledgement needs retry. " + error.message; await saveBatch(batch); return batch; }
    try { return await openBatchPage(batch); }
    catch (error) { batch.status = "browser"; batch.error = error.message; await saveBatch(batch); throw error; }
  });
}

async function batchControl(action, incognito = false) {
  return changeBatch(async () => {
    const batch = await loadBatch(incognito);
    if (!batch || !["waiting", "capturing", "recovery", "browser", "binding", "lost"].includes(batch.status)) throw new Error("There is no active browser batch.");
    if (batch.status === "lost" && action !== "stop") throw new Error(batch.error);
    if (batch.status === "binding") {
      if (action !== "retry") throw new Error("Retry the desktop acknowledgement before changing this batch.");
      await nativeRequest("finishBrowserRequest", { downloadId: batch.desktopRequestId, consumerId: batch.consumerId, batchId: batch.id, completed: true });
      return openBatchPage(batch);
    }
    if (["capturing", "recovery"].includes(batch.status)) throw new Error("Wait for the current download handoff to finish.");
    await stopFollowingButtons(batch.tabIds);
    if (action === "stop") { batch.status = "stopped"; batch.tabIds = []; }
    else if (action === "skip") { batch.items[batch.index].receipt = { state: "skipped" }; batch.index++; batch.skipped++; await saveBatch(batch); return openBatchPage(batch); }
    else if (action === "retry") { batch.tabId = null; return openBatchPage(batch); }
    else throw new Error("Unknown browser batch action.");
    await saveBatch(batch);
    return batch;
  });
}

api.tabs?.onCreated?.addListener((tab) => {
  rememberTab(tab);
  if (tab.openerTabId == null) return;
  void changeBatch(async () => {
    const batch = await loadBatch(!!tab.incognito);
    if (batch?.status === "waiting" && batch.tabIds.includes(tab.openerTabId) && tab.cookieStoreId === batch.cookieStoreId && !!tab.incognito === !!batch.incognito) {
      batch.tabIds.push(tab.id);
      await saveBatch(batch);
    }
  });
});
api.tabs?.onRemoved?.addListener((tabId, info) => {
  // Keep response evidence when a short-lived download popup closes.
  for (const trace of recentRequests.values()) if (trace.tabId === tabId) trace.tabClosed = true;
  saveRequests();
  void changeBatch(async () => {
    const batch = await batchForTab(tabId);
    if (batch?.incognito && info?.isWindowClosing && info.windowId === batch.windowId) {
      await saveBatch({ ...batch, status: "stopped", tabIds: [] });
      privateBatch = null;
      return;
    }
    if (batch) { batch.tabIds = batch.tabIds.filter(id => id !== tabId); await saveBatch(batch); }
    if (batch?.status === "waiting" && batch.tabId === tabId) {
      batch.tabId = null;
      batch.error = "The download page was closed. Reopen it or skip this item.";
      await saveBatch(batch);
    }
  });
});

async function panelIsOpen() {
  if (api.runtime.getContexts) {
    return (await api.runtime.getContexts({ contextTypes: ["POPUP", "TAB"] })).length > 0;
  }
  if (isFirefox && api.extension?.getViews) {
    return api.extension.getViews().some((view) => view.location.href.startsWith(api.runtime.getURL("panel.html")));
  }
  return true; // Keep drafts safe on browsers that cannot report their open extension pages.
}

async function checkForExtensionUpdate() {
  if (checkingUpdate || activeActions) return;
  checkingUpdate = true;
  try {
    const response = await fetch(api.runtime.getURL("build-info.json"), { cache: "no-store" });
    if (!response.ok) return;
    const { build } = await response.json();
    if (!/^[a-f0-9]{64}$/.test(build) || build === FETCHRAIL_BUILD) return;
    const attempt = `${FETCHRAIL_BUILD}>${build}`;
    if ((await api.storage.local.get("fetchrailReloadAttempt")).fetchrailReloadAttempt === attempt) return;
    if (await panelIsOpen() || await batchIsActive() || activeActions) return;
    await api.storage.local.set({ fetchrailReloadAttempt: attempt });
    if (activeActions || await panelIsOpen() || await batchIsActive() || activeActions) {
      await api.storage.local.remove("fetchrailReloadAttempt");
      return;
    }
    api.runtime.reload();
  } catch { /* An incomplete folder update is retried on the next alarm. */ }
  finally { checkingUpdate = false; }
}

async function batchIsActive() {
  return [privateBatch, await loadBatch()].some(batch => batch && !["stopped", "complete"].includes(batch.status))
    || privateHandoffs.size > 0 || Object.keys((await api.storage.local.get("pendingHandoffs")).pendingHandoffs ?? {}).length > 0;
}

// Local file checks never launch Fetchrail or contact an update server.
void api.alarms.create(UPDATE_ALARM, { periodInMinutes: 1 });
api.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === UPDATE_ALARM) void checkForExtensionUpdate();
});

function nativeError(code, message) { return Object.assign(new Error(message), { code }); }
function utf8Bytes(value) { return textEncoder.encode(typeof value === "string" ? value : JSON.stringify(value)).length; }
// Reuse one short-lived native helper across both Chromium and Firefox so bursts
// and prompt checks avoid spawning a new host process on every call.
let nativePort;
function openNativePort() {
  const port = api.runtime.connectNative(HOST_NAME);
  const channel = { port, pending: new Map(), idleTimer: null };
  port.onMessage.addListener(response => {
    const waiter = channel.pending.get(response?.id);
    if (!waiter) return;
    channel.pending.delete(response.id);
    waiter.resolve(response);
  });
  port.onDisconnect.addListener(() => {
    clearTimeout(channel.idleTimer);
    if (nativePort === channel) nativePort = null;
    const error = nativeError("TRANSPORT", port.error?.message ?? api.runtime.lastError?.message ?? "The native connection closed.");
    for (const waiter of channel.pending.values()) waiter.reject(error);
    channel.pending.clear();
  });
  return channel;
}
function closeNativePortWhenIdle(channel) {
  if (nativePort !== channel || channel.pending.size) return;
  clearTimeout(channel.idleTimer);
  channel.idleTimer = setTimeout(() => {
    nativePort = null;
    channel.port.disconnect();
  }, 10_000);
}
async function warmFirefoxPromptPort() {
  await captureReady;
  if (nativePort || !api.runtime.connectNative || !useBrowserSession || captureInitializationError) return;
  const { automaticDownloads } = await api.storage.local.get("automaticDownloads");
  if (automaticDownloads === false || !useBrowserSession || nativePort) return;
  // Send no request while warming up. Only the native helper starts here.
  nativePort = openNativePort();
  closeNativePortWhenIdle(nativePort);
}
function sendOneShotNative(message) {
  if (isFirefox) return api.runtime.sendNativeMessage(HOST_NAME, message);
  return new Promise((resolve, reject) => {
    api.runtime.sendNativeMessage(HOST_NAME, message, result => {
      const error = api.runtime.lastError;
      if (error) reject(nativeError("TRANSPORT", error.message)); else resolve(result);
    });
  });
}
async function sendPooledNative(message, signal, idempotent) {
  let channel;
  try {
    channel = nativePort ??= openNativePort();
    clearTimeout(channel.idleTimer);
    return await new Promise((resolve, reject) => {
      channel.pending.set(message.id, { resolve, reject });
      signal?.addEventListener("abort", () => reject(signal.reason), { once: true });
      channel.port.postMessage(message);
    });
  } catch (error) {
    // Only idempotent calls may retry directly; mutating calls recover via receipts.
    if (signal?.aborted || !idempotent) throw error;
    return sendOneShotNative(message);
  } finally {
    if (channel) {
      channel.pending.delete(message.id);
      closeNativePortWhenIdle(channel);
    }
  }
}

async function nativeRequest(method, params = {}, id = crypto.randomUUID()) {
  const message = { v: 1, id, method, params };
  if (utf8Bytes(message) > 512 * 1024) throw nativeError("REQUEST_TOO_LARGE", "Split this selection into smaller groups.");
  let response;
  try {
    const idempotent = ["ping", "reservePrompt", "getDownloads", "getHandoff"].includes(method)
      || (method === "syncBrowserDownload" && params?.phase === "status");
    const pooled = Boolean(api.runtime.connectNative);
    const lifetime = pooled && isFirefox && (method === "ping" || method === "reservePrompt") ? new AbortController() : null;
    const call = pooled ? sendPooledNative(message, lifetime?.signal, idempotent) : sendOneShotNative(message);
    let timer;
    try { response = await Promise.race([call, new Promise((_, reject) => { timer = setTimeout(() => reject(nativeError("TRANSPORT_TIMEOUT", "The app did not reply. Open the companion to recover this transfer.")), 40000); })]); }
    finally { clearTimeout(timer); lifetime?.abort(); }
  } catch (error) { throw nativeError(error.code ?? "TRANSPORT", error.message); }
  if (!response || response.v !== 1 || response.id !== id || typeof response.ok !== "boolean"
    || utf8Bytes(response) > 256 * 1024) throw nativeError("INVALID_RESPONSE", "The desktop app returned an invalid native response. Update the app and companion together.");
  if (!response.ok) throw nativeError(response.error?.code ?? "NATIVE_ERROR", response.error?.message ?? "The desktop app rejected this request.");
  const result = response.result;
  if (!result || typeof result !== "object" || Array.isArray(result)) throw nativeError("INVALID_RESPONSE", "Missing native result.");
  const valid = method === "ping" ? Array.isArray(result.capabilities)
    : ["getHandoff", "abortHandoff"].includes(method) ? Array.isArray(result.ids) && ["unknown", "pending", "rejected", "staged", "committed", "aborted"].includes(result.state)
    : ["addDownloads", "addTorrents"].includes(method) ? Number.isInteger(result.accepted) && Array.isArray(result.ids) && Array.isArray(result.errors)
    : method === "getDownloads" ? result.overview && Array.isArray(result.downloads) : true;
  if (!valid) throw nativeError("INVALID_RESPONSE", "The desktop app returned an invalid " + method + " result.");
  if (method === "ping" && Array.isArray(result.capabilities)) {
    cachedCapabilities.clear();
    for (const cap of result.capabilities) cachedCapabilities.add(cap);
  }
  if (method === "getDownloads") await setBadge(result.overview.active ? String(result.overview.active) : "", "Fetchrail Download Companion");
  return result;
}
const cachedCapabilities = new Set();
let readinessProbe = null;
async function requireCapabilities(capabilities) {
  // Each native message starts a new host process. One shared probe lets a burst
  // of intercepted downloads wake the closed desktop app just once, while every
  // browser transfer stays independently paused until its handoff is resolved.
  if (!readinessProbe) {
    readinessProbe = nativeRequest("ping").finally(() => { readinessProbe = null; });
  }
  const app = await readinessProbe;
  checkCapabilities(app, capabilities);
  return app;
}
function checkCapabilities(app, capabilities) {
  const missing = capabilities.filter(capability => !app.capabilities.includes(capability));
  if (missing.length) throw nativeError("UPGRADE_REQUIRED", "Update Fetchrail before using browser capture (missing " + missing.join(", ") + "). The file will stay in the browser.");
}
let recoveryNotice = "";
let recentOutcomes = [];
async function recordOutcome(handoff, state, code) {
  recentOutcomes = [{ id: handoff?.id ?? crypto.randomUUID(), browserId: handoff?.browserId, state, code, ...(handoff?.deliveryReason ? { reason: handoff.deliveryReason } : {}), time: Date.now(), private: !!handoff?.incognito }, ...recentOutcomes.filter(o => o.id !== handoff?.id)].slice(0, 40);
  // No URLs, headers, filenames, or private-window records enter ordinary storage.
  await api.storage.local.set({ recentOutcomes: recentOutcomes.filter(o => !o.private) }).catch(() => {});
}
// Counts only (no URLs or names), so the pickup rate is measurable and every
// download left in the browser has a reason.
let pickupStats = { since: Date.now(), attempted: 0, accepted: 0, kept: {}, recent: [] };
async function notePickup(item, code) {
  if (item?.incognito) return; // Private-window activity never enters ordinary storage.
  await captureReady;
  if (code === "ATTEMPTED") pickupStats.attempted++;
  else if (code === "ACCEPTED") pickupStats.accepted++;
  else {
    if (!/^[A-Z_]{1,40}$/.test(code)) code = "OTHER";
    pickupStats.kept[code] = (pickupStats.kept[code] ?? 0) + 1;
    pickupStats.recent = [{ code, time: Date.now() }, ...pickupStats.recent].slice(0, 10);
  }
  await api.storage.local.set({ pickupStats }).catch(() => {});
}

async function setBadge(text, title) {
  if (text !== "!" && !recoveryNotice && recentOutcomes.some(o => ["browser", "rejected", "recovery"].includes(o.state))) recoveryNotice = "Fetchrail: review recent capture outcomes in the companion.";
  if (text !== "!" && recoveryNotice) { text = "!"; title = recoveryNotice; }
  try {
  await api.action.setBadgeBackgroundColor({ color: text === "!" ? "#c7263c" : "#b4480a" });
  await api.action.setBadgeText({ text });
  await api.action.setTitle({ title });
  } catch { /* Feedback must not turn an accepted download into a reported failure. */ }
}

async function addItems(source, items, options = {}, incognito = false) {
  if (!Array.isArray(items) || !items.length || items.length > 1000) throw new Error("Choose between 1 and 1,000 downloads.");
  const outcomes = [], ids = [], errors = [];
  await requireCapabilities(["addDownloads", "getHandoff", "commitHandoff", "abortHandoff", "handoffReceipts"]);
  const seen = new Map();
  for (const [index, input] of items.entries()) {
    const id = input.id ?? crypto.randomUUID();
    let handoff, canonical;
    try {
      const url = new URL(input.url); url.hash = "";
      if (!["http:", "https:", "magnet:"].includes(url.protocol) || utf8Bytes(url.href) > 8192) throw nativeError("INVALID_URL", "Use an HTTP or HTTPS URL of at most 8192 bytes.");
      if (input.suggestedFileName && (utf8Bytes(input.suggestedFileName) > 255 || /[\x00-\x1f\x7f]/.test(input.suggestedFileName))) throw nativeError("INVALID_NAME", "The filename is invalid or exceeds 255 bytes.");
      const torrent = url.protocol === "magnet:" || /\.torrent$/i.test(url.pathname);
      if (torrent) await requireCapabilities(["torrentOfferReceipts"]);
      canonical = url.href;
      const prior = seen.get(canonical);
      if (prior) {
        outcomes.push({ id, index, state: prior.state === "accepted" ? "duplicate" : "pending", originalUrl: input.url, duplicateOf: prior.id });
        if (prior.state !== "accepted") errors.push({ index, id, pending: true, message: "The matching submission needs recovery." });
        continue;
      }
      handoff = { id, incognito, source, autoStart: !options.startPaused, phase: "manual", stageStarted: true };
      await saveHandoff(handoff);
      seen.set(canonical, { id, state: "pending" });
      let result;
      try { result = await nativeRequest(torrent ? "addTorrents" : "addDownloads", { ...options, source, items: [{ url: url.href, ...(input.suggestedFileName ? { suggestedFileName: input.suggestedFileName } : {}) }], handoffProtocol: 2 }, id); }
      catch (error) {
        if (["BAD_REQUEST", "HANDOFF_REJECTED", "UNSUPPORTED_OPTION", "TORRENT_HANDOFF_FAILED"].includes(error.code)) throw error;
        const receipt = await nativeRequest("getHandoff", { handoffId: id });
        if (!["staged", "committed"].includes(receipt.state)) throw error;
        result = { accepted: receipt.ids.length, ids: receipt.ids, errors: [] };
      }
      if (result.accepted !== 1 || result.ids.length !== 1) {
        await abortHandoff(handoff); await saveHandoff(handoff, true);
        throw nativeError("ADD_REJECTED", result.errors[0]?.message ?? "The app rejected this item.");
      }
      await nativeRequest("commitHandoff", { handoffId: id, autoStart: handoff.autoStart, source: "browserBatch" });
      // A later lost cleanup reply cannot invalidate an accepted item.
      ids.push(...result.ids);
      outcomes.push({ id, index, state: "accepted", originalUrl: input.url, ids: result.ids });
      seen.set(canonical, { id, state: "accepted" });
      await recordOutcome(handoff, "accepted", "COMMITTED");
      await saveHandoff(handoff, true).catch(() => {});
    } catch (error) {
      const pending = handoff && !["ADD_REJECTED", "BAD_REQUEST", "HANDOFF_REJECTED", "UNSUPPORTED_OPTION", "TORRENT_HANDOFF_FAILED"].includes(error.code);
      if (!pending) seen.delete(canonical);
      if (handoff && !pending) await saveHandoff(handoff, true).catch(() => {});
      errors.push({ index, id, url: input.url, message: error.message, code: error.code, pending: !!pending });
      outcomes.push({ id, index, originalUrl: input.url, state: pending ? "pending" : "rejected", code: error.code });
      if (pending) recoveryNotice = "Fetchrail: a manual submission needs recovery. Retry recovery before resubmitting.";
    }
  }
  await setBadge(errors.length ? "!" : String(ids.length), "Fetchrail: " + ids.length + " downloads accepted");
  return { accepted: ids.length, rejected: errors.filter(e => !e.pending).length, pending: errors.filter(e => e.pending).length, errors, outcomes, ids };
}
let directStart;
async function addBrowserItems(source, items, options, tab) {
  await captureReady;
  if (!useBrowserSession) return addItems(source, items, options, !!tab?.incognito);
  if (items.some(item => /^magnet:/i.test(item.url))) {
    items = items.map(item => ({ ...item, id: item.id ?? crypto.randomUUID() }));
    const native = await addItems(source, items.filter(item => /^magnet:/i.test(item.url)), options, !!tab?.incognito);
    const remaining = items.filter(item => !/^magnet:/i.test(item.url));
    if (!remaining.length) return native;
    let browser;
    try { browser = await addBrowserItems(source, remaining, options, tab); }
    catch (error) { browser = { accepted: 0, pending: 0, rejected: remaining.length, ids: [], errors: remaining.map(item => ({ id:item.id, message:error.message, code:error.code })), outcomes:remaining.map(item => ({ id:item.id, originalUrl:item.url, state:"rejected" })) }; }
    return { ...browser, accepted:native.accepted+browser.accepted, rejected:native.rejected+browser.rejected, pending:native.pending+browser.pending,
      ids:[...native.ids,...browser.ids], errors:[...native.errors,...browser.errors], outcomes:[...native.outcomes,...browser.outcomes].map(outcome=>({...outcome,index:items.findIndex(item=>item.id===outcome.id)})).sort((a,b)=>a.index-b.index) };
  }
  await ensureSessionPermission();
  // Chromium's downloads.download runs outside webRequest. Use a tab in the chosen
  // window so we can observe the real headers and keep the download in that session.
  const direct = isFirefox && Boolean(api.downloads.download);
  if (!direct && (!api.tabs?.create || !api.tabs?.update)) throw nativeError("DIRECT_UNAVAILABLE", "Could not open the download in the signed-in window. Open the link in the browser.");
  const batch = await startBrowserBatch(items, options, false, tab, direct);
  return { accepted: 0, rejected: 0, pending: items.length, errors: [], outcomes: items.map((item, index) => ({ id: item.id, index, state: "pending", originalUrl: item.url })), ids: [], browserPending: true, batch };
}

async function sourceTab(message) {
  if (message.tabId != null) return api.tabs.get(message.tabId);
  return (await api.tabs?.query?.({ active: true, currentWindow: true }))?.[0] ?? null;
}

function browserHttpUrl(item) {
  const url = item?.finalUrl || item?.url;
  if (!/^https?:\/\//i.test(url) || (item?.url && !/^https?:\/\//i.test(item.url))) return null;
  return url;
}
const SAFE_DANGER_STATES = new Set(["", "safe", "accepted", "deepScannedSafe", "allowlistedByPolicy"]);
function safeActiveBrowserDownload(item) {
  const active = item?.state === "in_progress" || (isFirefox && item?.state === "interrupted"
    && item.paused && item.canResume && (!item.error || item.error === "USER_CANCELED"));
  return active && SAFE_DANGER_STATES.has(item.danger ?? "")
    && (!item.byExtensionId || item.byExtensionId === api.runtime.id);
}
function safeBrowserDownload(item) {
  return safeActiveBrowserDownload(item) && !!browserHttpUrl(item);
}

// Automatic capture exclusions never pause or cancel a browser-owned file.
// Manually selected downloads and page batches intentionally bypass them.
// Returns the matching rule's reason code, or "" when no rule applies.
// observedUrl is the request a capture would replay: Firefox items keep only
// the URL a redirect chain began at.
function captureExclusion(item, rules, observedUrl) {
  if (!rules || typeof rules !== "object") return "";
  const sites = [item.finalUrl || item.url, item.url, item.referrer, observedUrl].flatMap(value => {
    try {
      const parsed = new URL(value);
      const url = parsed.protocol === "blob:" ? new URL(parsed.origin) : parsed;
      return /^https?:$/.test(url.protocol) ? [url.hostname.toLowerCase()] : [];
    }
    catch { return []; }
  });
  const hosts = Array.isArray(rules.excludedHosts) ? rules.excludedHosts : [];
  for (const rawHost of hosts.slice(0, 200)) {
    if (typeof rawHost !== "string" || !/^[a-z0-9.-]{1,253}$/i.test(rawHost)) continue;
    const host = rawHost.toLowerCase();
    if (sites.some(site => site === host || site.endsWith("." + host))) return "EXCLUDED_SITE";
  }
  const file = (typeof item.filename === "string" && item.filename.split(/[\\/]/).pop()) ||
    (() => { try { return new URL(item.finalUrl || item.url).pathname.split("/").pop(); } catch { return ""; } })();
  const extension = /\.([a-z0-9]{1,16})$/i.exec(file ?? "")?.[1]?.toLowerCase();
  if (extension && Array.isArray(rules.excludedExtensions) && rules.excludedExtensions
    .slice(0, 200).some(value => typeof value === "string" && value.toLowerCase().replace(/^\./, "") === extension)) return "EXCLUDED_TYPE";
  if (Number.isSafeInteger(rules.minimumBytes) && rules.minimumBytes > 0) {
    // Unknown-size files stay in the browser rather than being handed off
    // before the user's minimum-size rule can be evaluated.
    if (!Number.isSafeInteger(item.totalBytes) || item.totalBytes < 0) return "UNKNOWN_SIZE";
    if (item.totalBytes < rules.minimumBytes) return "BELOW_MINIMUM";
  }
  return "";
}
function browserDownloadReady(item) {
  // Byte progress has no onChanged event. Chromium's filename decision holds
  // completion and supplies <a download>/header names while onCreated's filename is "".
  if (!isFirefox && api.downloads?.onDeterminingFilename) {
    return filenameDecisions.has(item.id) || (item.bytesReceived > 0 && Boolean(knownFilename(item)));
  }
  return item.bytesReceived > 0;
}
function knownFilename(item) {
  return tentativeFilenames.get(item?.id) || item?.filename || "";
}
function cancelledBrowserDownload(item) {
  // Chromium can retain paused=true on a terminal USER_CANCELED item.
  return item?.state === "interrupted" && (item.error === "USER_CANCELED" || (!item.error && !item.paused));
}

async function abortHandoff(handoff) {
  if (!handoff.stageStarted) return { state: "aborted", ids: [] };
  const result = await nativeRequest("abortHandoff", { handoffId: handoff.id });
  if (!["aborted", "rejected"].includes(result.state)) throw nativeError("OWNERSHIP_UNKNOWN", "The app could not confirm that the staged transfer was stopped.");
  return result;
}
async function finishHandoff(handoff) {
  // Ownership is irrevocable before any fallible cleanup or batch navigation.
  handoff.phase = "committed";
  await saveHandoff(handoff);
  await recordOutcome(handoff, "accepted", "COMMITTED");
  await changeBatch(async () => {
    const batch = await loadBatch(handoff.incognito);
    if (!batch || batch.id !== handoff.batchId) return;
    const item = batch.items[batch.index];
    if (item?.id !== handoff.itemId || batch.attempt !== handoff.attempt) return;
    item.receipt = { handoffId: handoff.id, state: "accepted" };
    batch.accepted++; batch.index++; batch.status = "advancing";
    // Receipt and index advance atomically, before removing the handoff ticket.
    await saveBatch(batch);
    await openBatchPage(batch);
  });
  if (handoff.browserId != null) await api.downloads.erase({ id: handoff.browserId }).catch(() => {});
  await saveHandoff(handoff, true);
}
function cleanSuggestedName(raw) {
  const name = typeof raw === "string" ? raw.split(/[\\/]/).pop().trim() : "";
  if (!name || /[\x00-\x1f\x7f]/.test(name)) return "";
  if (utf8Bytes(name) <= 255) return name;
  const dot = name.lastIndexOf(".");
  const ext = dot > 0 && utf8Bytes(name.slice(dot)) <= 32 ? name.slice(dot) : "";
  const stem = ext ? name.slice(0, dot) : name;
  let shortened = "", remaining = 255 - utf8Bytes(ext);
  for (const character of stem) {
    remaining -= utf8Bytes(character);
    if (remaining < 0) break;
    shortened += character;
  }
  return (shortened + ext).trim();
}
function isTorrentDownload(item) {
  return /\.torrent$/i.test(new URL(item.finalUrl || item.url).pathname) || /(?:x-)?bittorrent/i.test(item.mime ?? "") || /\.torrent$/i.test(knownFilename(item));
}
function reserveBrowserPrompt(id, origin) {
  // The app only needs the origin to check its prompt budget.
  return nativeRequest("reservePrompt", { handoffId: id, items: [{ url: origin }] }).catch(() => null);
}

async function readPickupInputs(item) {
  const [batch, saved] = await Promise.all([
    loadBatch(!!item.incognito),
    api.storage.local.get(["automaticDownloads", "captureRules", "pendingHandoffs"]),
  ]);
  return { batch, ...saved };
}

function browserHandoffIntent(item, id, batch) {
  return { id, browserId: item.id, browserStartTime: item.startTime,
    requiresBrowserSession: useBrowserSession, incognito: !!item.incognito, cookieStoreId: item.cookieStoreId,
    source: batch ? "browserBatch" : "clickMonitor", autoStart: !!batch && !batch.options?.startPaused,
    batchId: batch?.id, itemId: batch?.items[batch.index]?.id, attempt: batch?.attempt, phase: "intent", stageStarted: false };
}

async function clearUnusedPrompt(prompt) {
  const prepared = await prompt?.preparation;
  if (prepared) await saveHandoff(prepared.intent, true);
}

async function prepareFirefoxPrompt(item, id, inputs) {
  await captureReady;
  const generation = captureSessionGeneration;
  if (captureInitializationError || item.byExtensionId || isTorrentDownload(item)) return null;
  const saved = await inputs;
  if (!saved) return null;
  const { batch, automaticDownloads, captureRules, pendingHandoffs } = saved;
  if (batch?.status === "waiting" || automaticDownloads === false || captureExclusion(item, captureRules)) return null;
  await ensureCaptureSession(generation);
  const trace = matchingRequest(item);
  if (trace && trace.method !== "GET") return null;
  const origin = new URL(trace?.url ?? browserHttpUrl(item)).origin;
  const previous = [...Object.values(pendingHandoffs ?? {}), ...privateHandoffs.values()]
    .find(h => h.browserId === item.id && h.browserStartTime === item.startTime);
  if (previous) {
    if (!previous.preparing || previous.stageStarted) return null;
    // A worker can restart while the original browser download is still running.
    await saveHandoff(previous, true);
  }
  const intent = { ...browserHandoffIntent(item, id), preparing: true };
  const started = Date.now(), place = reserveBrowserPrompt(id, origin);
  await saveHandoff(intent);
  return { intent, origin, started, place };
}

const BROWSER_DELIVERY_FALLBACK_CODES = new Set([
  "STAGE_HTTP_ERROR", "STAGE_AUTH_REQUIRED", "STAGE_HTML_PAGE", "STAGE_ENCODED",
  "STAGE_MISMATCH", "STAGE_UNVERIFIABLE", "STAGE_TIMEOUT", "STAGE_REJECTED",
  "SESSION_UNAVAILABLE", "AMBIGUOUS_SESSION",
  "UNSUPPORTED_METHOD", "ENDED_IN_BROWSER",
]);
const STREAM_CHUNK_BYTES = 240 * 1024; // Multiple of 3; ~320 KB base64 safely within 512 KB native limit.
const activeBrowserDeliveries = new Map();
const awaitingDestination = new Set();
const activeStreamRelays = new Map();

function bytesToBase64(bytes) {
  let binary = "";
  for (let offset = 0; offset < bytes.length; offset += 0x8000) {
    binary += String.fromCharCode(...bytes.subarray(offset, offset + 0x8000));
  }
  return btoa(binary);
}

function openNativeStreamSender() {
  if (!api.runtime?.connectNative) {
    return {
      send: (method, params, id) => nativeRequest(method, params, id),
      close: () => {},
    };
  }
  const port = api.runtime.connectNative(HOST_NAME);
  const pending = new Map();
  let closedError = null;
  port.onMessage.addListener(response => {
    const waiter = pending.get(response?.id);
    if (!waiter) return;
    pending.delete(response.id);
    if (!response || response.v !== 1 || typeof response.ok !== "boolean") {
      waiter.reject(nativeError("INVALID_RESPONSE", "Invalid desktop response during stream capture."));
      return;
    }
    if (!response.ok) {
      waiter.reject(nativeError(response.error?.code ?? "NATIVE_ERROR", response.error?.message ?? "Desktop rejected stream capture."));
      return;
    }
    waiter.resolve(response.result);
  });
  port.onDisconnect.addListener(() => {
    closedError = nativeError("TRANSPORT", port.error?.message ?? "Native stream connection closed.");
    for (const waiter of pending.values()) waiter.reject(closedError);
    pending.clear();
  });
  return {
    send(method, params = {}, id = crypto.randomUUID()) {
      if (closedError) return Promise.reject(closedError);
      const message = { v: 1, id, method, params };
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          pending.delete(id);
          reject(nativeError("TRANSPORT_TIMEOUT", "Desktop stream request timed out."));
        }, 40000);
        pending.set(id, {
          resolve(value) { clearTimeout(timer); resolve(value); },
          reject(error) { clearTimeout(timer); reject(error); },
        });
        try {
          port.postMessage(message);
        } catch (error) {
          clearTimeout(timer);
          pending.delete(id);
          reject(nativeError("TRANSPORT", error.message));
        }
      });
    },
    close() {
      for (const waiter of pending.values()) waiter.reject(nativeError("ABORTED", "Stream closed."));
      pending.clear();
      try { port.disconnect(); } catch {}
    },
  };
}

function isOwnExtensionExport(item) {
  const ownOrigin = api.runtime.getURL("");
  // Firefox starts explicit HTTP batches through downloads.download, with our own ID.
  return Boolean((item?.byExtensionId === api.runtime.id && !browserHttpUrl(item))
    || (item?.url && (item.url.startsWith(ownOrigin) || item.url.startsWith("blob:" + ownOrigin))));
}

async function confirmBrowserCancellation(item) {
  await api.downloads.cancel(item.id);
  const [latest] = await api.downloads.search({ id: item.id });
  if (!latest || latest.startTime !== item.startTime || !cancelledBrowserDownload(latest)) {
    throw Error("Browser cancellation was not confirmed.");
  }
}

function decodeDataUrlBytes(rawUrl) {
  if (!rawUrl || typeof rawUrl !== "string" || !rawUrl.startsWith("data:")) return null;
  const comma = rawUrl.indexOf(",");
  if (comma < 0) return null;
  const meta = rawUrl.slice(5, comma);
  const payload = rawUrl.slice(comma + 1);
  if (payload.length > 32 * 1024 * 1024) return null;
  const mime = meta.split(";")[0]?.trim() || "application/octet-stream";
  const isBase64 = /(?:^|;)base64(?:$|;)/i.test(meta);
  if (isBase64) {
    const bin = atob(payload.replace(/\s+/g, ""));
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    return { mime, bytes };
  }
  const text = decodeURIComponent(payload);
  return { mime, bytes: new TextEncoder().encode(text) };
}

async function tryDirectDataUrlCapture(item, batch = null, options = {}, countAttempt = false) {
  const rawUrl = item?.finalUrl || item?.url;
  const decoded = decodeDataUrlBytes(rawUrl);
  if (!decoded) return false;
  let app;
  try {
    app = await requireCapabilities([]);
  } catch {
    return false;
  }
  if (!app?.capabilities?.includes("browserStreamCapture")) return false;
  if (countAttempt) void notePickup(item, "ATTEMPTED");
  const sender = openNativeStreamSender();
  const handoffId = crypto.randomUUID();
  const suggested = cleanSuggestedName(knownFilename(item) || item.filename);
  const source = batch ? "browserBatch" : "clickMonitor";
  const autoStart = !!batch && !batch.options?.startPaused;
  let cancelledBrowser = false;
  try {
    let reply = await sender.send("syncBrowserDownload", {
      handoffId,
      phase: "streamBegin",
      source,
      autoStart,
      url: deliveryDisplayUrl(item),
      ...(suggested ? { suggestedFileName: suggested } : {}),
      ...(decoded.bytes.length > 0 ? { totalBytes: decoded.bytes.length } : {}),
      mime: decoded.mime,
      reason: "NOT_HTTP",
      ...(options.directory ? { directory: options.directory } : {}),
      ...(options.queue ? { queue: options.queue } : {}),
      ...(options.connections != null ? { connections: options.connections } : {}),
      ...(options.speedLimitBps != null ? { speedLimitBps: options.speedLimitBps } : {}),
    });
    if (reply.control === "cancel" || reply.status === "cancelled") {
      await api.downloads.cancel(item.id).catch(() => {});
      return true;
    }
    await confirmBrowserCancellation(item);
    await api.downloads.erase({ id: item.id }).catch(() => {});
    cancelledBrowser = true;
    releaseFilename(item.id);
    if (batch) await changeBatch(async () => { batch.status = "capturing"; batch.browserDownloadId = item.id; await saveBatch(batch); await stopFollowingButtons(batch.tabIds); });
    for (let offset = 0, seq = 0; offset < decoded.bytes.length; offset += STREAM_CHUNK_BYTES, seq++) {
      const slice = decoded.bytes.subarray(offset, offset + STREAM_CHUNK_BYTES);
      reply = await sender.send("syncBrowserDownload", {
        handoffId,
        phase: "streamChunk",
        chunkSeq: seq,
        chunkBase64: bytesToBase64(slice),
        totalBytes: decoded.bytes.length,
      });
      if (reply.control === "cancel" || reply.status === "cancelled") {
        await sender.send("syncBrowserDownload", { handoffId, phase: "streamAbort", error: "USER_CANCELED" }).catch(() => {});
        return true;
      }
    }
    await sender.send("syncBrowserDownload", { handoffId, phase: "streamFinish", totalBytes: decoded.bytes.length });
    void notePickup(item, "ACCEPTED");
    return true;
  } catch (error) {
    await sender.send("syncBrowserDownload", { handoffId, phase: "streamAbort", error: error?.message ?? "Data capture failed" }).catch(() => {});
    return cancelledBrowser;
  } finally {
    sender.close();
  }
}

const clickedBlobs = new Map();
const blobScriptId = "fetchrail-blob-click";
let registration = Promise.resolve();
function updateBlobRegistration() {
  if (isFirefox || !api.scripting?.getRegisteredContentScripts) return;
  registration = registration.then(async () => {
    await captureReady;
    const enabled = useBrowserSession && (await api.storage.local.get("automaticDownloads")).automaticDownloads !== false
      && await api.permissions.contains({ origins: websiteOrigins, permissions: ["webRequest"] });
    const ids = [blobScriptId];
    const installed = (await api.scripting.getRegisteredContentScripts({ ids })).length > 0;
    if (enabled && !installed) await api.scripting.registerContentScripts([{
      id: blobScriptId, matches: websiteOrigins, js: ["blob-click.js"], runAt: "document_start", world: "ISOLATED",
    }]);
    if (!enabled) {
      clickedBlobs.clear();
      if (installed) await api.scripting.unregisterContentScripts({ ids });
    }
  }).catch(() => { /* An on-demand read remains available without the click listener. */ });
}
updateBlobRegistration();



// Read only the requested blob, in an isolated context on its originating site.
// A revoked URL or an ambiguous tab falls back to the browser's own file.
async function blobSourceTab(item, rawUrl) {
  const origin = new URL(rawUrl).origin;
  if (!/^https?:\/\//.test(origin)) return null;
  const matches = tab => tab && tab.id >= 0 && !!tab.incognito === !!item.incognito
    && (!item.cookieStoreId || item.cookieStoreId === tab.cookieStoreId)
    && tab.url && new URL(tab.url).origin === origin;
  if (Number.isInteger(item.tabId) && item.tabId >= 0) {
    const tab = await api.tabs.get(item.tabId).catch(() => null);
    return matches(tab) ? tab.id : null;
  }
  const clicked = clickedBlobs.get(rawUrl);
  if (clicked && Date.now() - clicked.time < 10000 && clicked.incognito === !!item.incognito) {
    const tab = await api.tabs.get(clicked.id).catch(() => null);
    if (matches(tab)) return tab.id;
  }
  const tabs = (await api.tabs.query({ url: websiteOrigins })).filter(matches);
  return tabs.length === 1 ? tabs[0].id : null;
}

if (api.runtime?.onConnect) {
  api.runtime.onConnect.addListener(port => {
    if (port.name !== "fetchrail-stream") return;
    if (port.sender?.id !== api.runtime.id || !port.sender?.tab) {
      try { port.disconnect(); } catch {}
      return;
    }
    let relay = null;
    port.onMessage.addListener(msg => {
      if (!relay) {
        const entry = typeof msg?.channelId === "string" ? activeStreamRelays.get(msg.channelId) : null;
        if (!entry || port.sender.frameId !== 0 || entry.tabId !== port.sender.tab.id || !!port.sender.tab.incognito !== entry.incognito) {
          try { port.disconnect(); } catch {}
          return;
        }
        relay = entry;
        relay.attachPort(port);
        return;
      }
      relay.onMessage(msg);
    });
    port.onDisconnect.addListener(() => relay?.onDisconnect());
  });
}

async function tryBlobStreamCapture(item, rawUrl, reason) {
  if (!useBrowserSession) return "BLOB_ACCESS_OFF";
  if (!api.scripting?.executeScript || !api.runtime?.connectNative || !api.runtime?.onConnect) return "BLOB_UNSUPPORTED";
  const generation = captureSessionGeneration;
  await ensureCaptureSession(generation);
  const app = await requireCapabilities([]);
  if (!app?.capabilities?.includes("browserStreamCapture")) return "BLOB_UNSUPPORTED";
  const tabId = await blobSourceTab(item, rawUrl);
  if (tabId == null) return "BLOB_SOURCE_UNKNOWN";
  await ensureCaptureSession(generation);
  const scriptTarget = { tabId };
  const channelId = crypto.randomUUID();
  const handoffId = crypto.randomUUID();
  const suggestedInitial = cleanSuggestedName(knownFilename(item) || item.filename);
  return new Promise(resolveReady => {
    let settledReady = false;
    let port = null;
    let sender = null;
    let cancelledBrowser = false;
    let seq = 0;
    let pumpQueue = Promise.resolve();
    let aborted = false;
    const headTimer = setTimeout(() => failBeforeHead("BLOB_TIMEOUT"), 15000);

    const finishRelay = () => {
      clearTimeout(headTimer);
      activeStreamRelays.delete(channelId);
      try { port?.disconnect(); } catch {}
      sender?.close();
    };
    const failBeforeHead = code => {
      if (!settledReady) {
        settledReady = true;
        finishRelay();
        resolveReady(code);
      }
    };
    const enqueue = fn => { pumpQueue = pumpQueue.then(fn, fn); };

    activeStreamRelays.set(channelId, {
      tabId,
      incognito: !!item.incognito,
      attachPort(p) { port = p; },
      onDisconnect() {
        if (!settledReady) failBeforeHead("BLOB_DISCONNECTED");
        else if (!aborted) {
          aborted = true;
          enqueue(async () => {
            await sender?.send("syncBrowserDownload", { handoffId, phase: "streamAbort", error: "Browser tab closed during capture." }).catch(() => {});
            finishRelay();
          });
        }
      },
      onMessage(msg) {
        if (msg.type === "head") {
          clearTimeout(headTimer);
          enqueue(async () => {
            if (aborted) return;
            try {
              sender = openNativeStreamSender();
              await ensureCaptureSession(generation);
              const suggested = suggestedInitial || cleanSuggestedName(msg.fileName || "");
              let reply = await sender.send("syncBrowserDownload", {
                handoffId,
                phase: "streamBegin",
                source: "clickMonitor",
                autoStart: false,
                url: deliveryDisplayUrl(item),
                ...(suggested ? { suggestedFileName: suggested } : {}),
                ...(msg.totalBytes > 0 ? { totalBytes: msg.totalBytes } : {}),
                ...(msg.mime ? { mime: msg.mime } : {}),
                ...(reason ? { reason } : {}),
              });
              if (reply.control === "cancel" || reply.status === "cancelled") {
                await api.downloads.cancel(item.id).catch(() => {});
                aborted = true;
                try { port?.postMessage({ type: "abort" }); } catch {}
                if (!settledReady) { settledReady = true; resolveReady(true); }
                finishRelay();
                return;
              }
              if (msg.chunkBase64) {
                reply = await sender.send("syncBrowserDownload", {
                  handoffId,
                  phase: "streamChunk",
                  chunkSeq: seq++,
                  chunkBase64: msg.chunkBase64,
                  ...(msg.totalBytes > 0 ? { totalBytes: msg.totalBytes } : {}),
                  speedBps: 0,
                });
                if (reply.control === "cancel" || reply.status === "cancelled") {
                  await api.downloads.cancel(item.id).catch(() => {});
                  aborted = true;
                  try { port?.postMessage({ type: "abort" }); } catch {}
                  await sender.send("syncBrowserDownload", { handoffId, phase: "streamAbort", error: "USER_CANCELED" }).catch(() => {});
                  if (!settledReady) { settledReady = true; resolveReady(true); }
                  finishRelay();
                  return;
                }
              }
              await ensureCaptureSession(generation);
              await confirmBrowserCancellation(item);
              await api.downloads.erase({ id: item.id }).catch(() => {});
              cancelledBrowser = true;
              releaseFilename(item.id);
              void notePickup(item, "ATTEMPTED");
              settledReady = true;
              resolveReady(true);
              for (let i = 0; i < 4; i++) port?.postMessage({ type: "next" });
            } catch {
              aborted = true;
              try { port?.postMessage({ type: "abort" }); } catch {}
              if (cancelledBrowser) {
                await sender?.send("syncBrowserDownload", { handoffId, phase: "streamAbort", error: "Stream handoff failed." }).catch(() => {});
                if (!settledReady) { settledReady = true; resolveReady(true); }
              } else {
                await sender?.send("syncBrowserDownload", { handoffId, phase: "streamAbort", error: "Browser kept the download." }).catch(() => {});
                failBeforeHead("BLOB_HANDOFF_FAILED");
              }
              finishRelay();
            }
          });
        } else if (msg.type === "chunk") {
          enqueue(async () => {
            if (aborted || !sender) return;
            try {
              const reply = await sender.send("syncBrowserDownload", {
                handoffId,
                phase: "streamChunk",
                chunkSeq: seq++,
                chunkBase64: msg.chunkBase64,
                ...(msg.totalBytes > 0 ? { totalBytes: msg.totalBytes } : {}),
                ...(msg.speedBps != null ? { speedBps: msg.speedBps } : {}),
              });
              if (reply.control === "cancel" || reply.status === "cancelled") {
                aborted = true;
                try { port?.postMessage({ type: "abort" }); } catch {}
                await sender.send("syncBrowserDownload", { handoffId, phase: "streamAbort", error: "USER_CANCELED" }).catch(() => {});
                finishRelay();
                return;
              }
              port?.postMessage({ type: "next" });
            } catch {
              aborted = true;
              try { port?.postMessage({ type: "abort" }); } catch {}
              await sender.send("syncBrowserDownload", { handoffId, phase: "streamAbort", error: "Stream chunk failed." }).catch(() => {});
              finishRelay();
            }
          });
        } else if (msg.type === "done") {
          enqueue(async () => {
            if (aborted) return;
            aborted = true;
            try {
              if (sender) {
                await sender.send("syncBrowserDownload", { handoffId, phase: "streamFinish" });
                void notePickup(item, "ACCEPTED");
              }
            } finally {
              finishRelay();
            }
          });
        } else if (msg.type === "error") {
          if (!settledReady) {
            aborted = true;
            failBeforeHead("BLOB_READ_FAILED");
          } else if (!aborted) {
            aborted = true;
            enqueue(async () => {
              await sender?.send("syncBrowserDownload", { handoffId, phase: "streamAbort", error: msg.message || "Browser stream read failed." }).catch(() => {});
              finishRelay();
            });
          }
        }
      },
    });

    void (async () => {
      try {
        await api.scripting.executeScript({
          target: scriptTarget,
          world: "ISOLATED",
          args: [channelId, rawUrl, item.mime || "", STREAM_CHUNK_BYTES],
          func: async (id, fetchUrl, expectedMime, chunkSize) => {
            const port = chrome.runtime.connect({ name: "fetchrail-stream" });
            port.postMessage({ channelId: id });
            const ac = new AbortController();
            let waiting = null;
            let credits = 0;
            let done = false;
            const finishCtrl = abortedFlag => {
              if (abortedFlag) {
                done = true;
                ac.abort();
                const resume = waiting;
                waiting = null;
                resume?.(false);
                return;
              }
              credits++;
              if (waiting) {
                credits--;
                const resume = waiting;
                waiting = null;
                resume(true);
              }
            };
            port.onMessage.addListener(msg => {
              if (msg?.type === "abort") finishCtrl(true);
              else if (msg?.type === "next") finishCtrl(false);
            });
            port.onDisconnect.addListener(() => finishCtrl(true));
            const emit = payload => { try { port.postMessage(payload); } catch { done = true; } };
            const waitNext = () => {
              if (done) return Promise.resolve(false);
              if (credits > 0) { credits--; return Promise.resolve(true); }
              return new Promise(resolve => { waiting = resolve; });
            };
            const toBase64 = bytes => {
              let binary = "";
              for (let i = 0; i < bytes.length; i += 0x8000) {
                binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
              }
              return btoa(binary);
            };
            try {
              if (new URL(fetchUrl).origin !== location.origin) throw Error("Source page changed");
              const res = await globalThis.fetchrailTakeClickedBlob?.(fetchUrl)
                ?? await fetch(fetchUrl, { signal: ac.signal });
              if (!res.ok) throw Error("HTTP " + res.status);
              const ct = (res.headers.get("content-type") || expectedMime || "").toLowerCase();
              const len = Number(res.headers.get("content-length") || 0);
              const totalBytes = Number.isFinite(len) && len > 0 ? len : 0;
              let sentHead = false;
              let pending = new Uint8Array(0);
              let lastAt = Date.now();
              const flushChunk = async slice => {
                if (!sentHead) {
                  sentHead = true;
                  emit({ type: "head", mime: ct.split(";")[0], totalBytes, fileName: "", chunkBase64: slice.length ? toBase64(slice) : "" });
                  return waitNext();
                }
                if (!slice.length) return true;
                const now = Date.now();
                const speedBps = Math.round(slice.length / Math.max(0.05, (now - lastAt) / 1000));
                lastAt = now;
                emit({ type: "chunk", totalBytes, speedBps, chunkBase64: toBase64(slice) });
                return waitNext();
              };
              if (res.body?.getReader) {
                const reader = res.body.getReader();
                const chunks = [];
                let queued = 0;
                const take = count => {
                  const out = new Uint8Array(count);
                  let offset = 0;
                  while (offset < count && chunks.length) {
                    const first = chunks[0];
                    const need = count - offset;
                    if (first.length <= need) {
                      out.set(first, offset);
                      offset += first.length;
                      chunks.shift();
                    } else {
                      out.set(first.subarray(0, need), offset);
                      chunks[0] = first.subarray(need);
                      offset += need;
                    }
                  }
                  queued -= offset;
                  return out;
                };
                while (!done) {
                  const { value, done: eof } = await reader.read();
                  if (eof) break;
                  if (value?.length) {
                    chunks.push(value);
                    queued += value.length;
                    while (queued >= chunkSize && !done) {
                      const ok = await flushChunk(take(chunkSize));
                      if (!ok) { try { await reader.cancel(); } catch {} return; }
                    }
                  }
                }
                pending = queued ? take(queued) : new Uint8Array(0);
              } else {
                pending = new Uint8Array(await res.arrayBuffer());
              }
              while (pending.length > chunkSize && !done) {
                const ok = await flushChunk(pending.subarray(0, chunkSize));
                pending = pending.subarray(chunkSize);
                if (!ok) return;
              }
              if (!done && (pending.length || !sentHead)) {
                const ok = await flushChunk(pending);
                if (!ok) return;
              }
              if (!done) emit({ type: "done" });
            } catch (error) {
              if (!done) emit({ type: "error", message: error?.message || "Isolated blob capture failed" });
            }
          },
        });
      } catch {
        failBeforeHead("BLOB_INJECTION_FAILED");
      }
    })();
  });
}

function deliveryDisplayUrl(item) {
  const raw = browserHttpUrl(item) || item?.finalUrl || item?.url || "";
  if (!raw) return "browser://download";
  if (raw.startsWith("data:")) {
    const mime = /^data:([a-z0-9.+-]+\/[a-z0-9.+-]+)[;,]/i.exec(raw)?.[1] || "application/octet-stream";
    return `data:${mime};browser-generated`;
  }
  if (raw.startsWith("blob:")) return "browser://generated";
  const clean = stripHash(raw);
  return utf8Bytes(clean) > 8192 ? clean.slice(0, 8192) : clean;
}

function safeBrowserDeliveryItem(item) {
  return item && SAFE_DANGER_STATES.has(item.danger ?? "")
    && (!item.byExtensionId || item.byExtensionId === api.runtime.id)
    && (item.state === "in_progress" || item.state === "complete");
}

function trackBrowserDelivery(handoff) {
  if (activeBrowserDeliveries.has(handoff.id)) return;
  let lastBytes = 0, lastAt = Date.now();
  const entry = { handoff, timer: null, running: false, stopped: false };
  const releaseDecision = () => {
    if (awaitingDestination.delete(handoff.browserId)) releaseFilename(handoff.browserId);
  };
  let failures = 0;
  activeBrowserDeliveries.set(handoff.id, entry);
  const cleanup = async (removeHandoff = true) => {
    if (entry.stopped) return;
    entry.stopped = true;
    clearTimeout(entry.timer);
    releaseDecision();
    activeBrowserDeliveries.delete(handoff.id);
    if (removeHandoff) await saveHandoff(handoff, true).catch(() => {});
  };
  const step = async () => {
    if (entry.stopped || entry.running) return;
    entry.running = true;
    activeActions++;
    try {
      const [current] = await api.downloads.search({ id: handoff.browserId }).catch(() => []);
      if (!current || current.startTime !== handoff.browserStartTime
        || !!current.incognito !== !!handoff.incognito
        || current.cookieStoreId !== handoff.cookieStoreId) {
        await nativeRequest("syncBrowserDownload", { handoffId: handoff.id, phase: "failed", error: "The browser download is no longer available." }).catch(() => {});
        await cleanup(); return;
      }
      if (current.state === "interrupted") {
        await nativeRequest("syncBrowserDownload", { handoffId: handoff.id, phase: "failed", error: current.error || "INTERRUPTED" }).catch(() => {});
        await recordOutcome(handoff, "browser", "ENDED_IN_BROWSER");
        await cleanup(); return;
      }
      if (current.state === "complete" && !safeBrowserDeliveryItem(current)) {
        await nativeRequest("syncBrowserDownload", { handoffId: handoff.id, phase: "failed", error: "File needs browser review." });
        await recordOutcome(handoff, "browser", "UNSAFE_IN_BROWSER");
        await cleanup();
        return;
      }
      if (current.state === "complete") {
        const reply = await nativeRequest("syncBrowserDownload", handoff.phase === "browser-awaiting-adoption"
          ? { handoffId: handoff.id, phase: "status" }
          : { handoffId: handoff.id, phase: "complete", sourcePath: current.filename,
              ...(current.totalBytes > 0 ? { totalBytes: current.totalBytes } : {}),
              downloadedBytes: current.bytesReceived ?? current.totalBytes ?? 0 });
        if (reply.adopted) {
          await api.downloads.erase({ id: handoff.browserId }).catch(() => {});
          void notePickup(current, "ACCEPTED");
          await cleanup(false);
          await finishHandoff(handoff);
          return;
        }
        if (reply.status === "cancelled" || reply.control === "cancel") {
          await recordOutcome(handoff, "browser", "ABORTED");
          await cleanup(); return;
        }
        if (handoff.phase !== "browser-awaiting-adoption") {
          handoff.phase = "browser-awaiting-adoption";
          await saveHandoff(handoff);
        }
      } else {
        const now = Date.now(), dt = Math.max(0.1, (now - lastAt) / 1000);
        const bytes = current.bytesReceived ?? 0;
        const speedBps = bytes >= lastBytes ? Math.round((bytes - lastBytes) / dt) : 0;
        lastBytes = bytes; lastAt = now;
        const suggested = cleanSuggestedName(knownFilename(current));
        const reply = await nativeRequest("syncBrowserDownload", {
          handoffId: handoff.id,
          phase: "progress",
          downloadedBytes: bytes,
          ...(current.totalBytes > 0 ? { totalBytes: current.totalBytes } : {}),
          speedBps,
          ...(suggested ? { suggestedFileName: suggested } : {}),
        });
        if (reply.control === "cancel" || reply.status === "cancelled") {
          await api.downloads.cancel(handoff.browserId).catch(() => {});
          await recordOutcome(handoff, "browser", "ABORTED");
          await cleanup(); return;
        }
        if (reply.confirmed) releaseDecision();
        if (reply.control === "pause" && !current.paused) {
          await api.downloads.pause(handoff.browserId).catch(() => {});
        } else if (reply.control === "resume" && current.paused) {
          await api.downloads.resume(handoff.browserId).catch(() => {});
        }
      }
      failures = 0;
    } catch {
      // Keep tracking an interrupted native connection, but never block Brave indefinitely.
      if (++failures >= 4) releaseDecision();
    } finally {
      entry.running = false;
      activeActions--;
      if (!entry.stopped) {
        clearTimeout(entry.timer);
        entry.timer = setTimeout(() => void step(), handoff.phase === "browser-awaiting-adoption" ? 1000 : 500);
      }
    }
  };
  entry.wake = () => {
    if (entry.stopped) return;
    clearTimeout(entry.timer);
    void step();
  };
  entry.timer = setTimeout(() => void step(), handoff.phase === "browser-awaiting-adoption" ? 1000 : 500);
}

async function adoptBrowserDelivered(item, reason, batch = null, options = {}, wasPaused = false, countAttempt = false) {
  let app;
  try {
    app = await requireCapabilities([]);
  } catch {
    return false;
  }
  if (!app?.capabilities?.includes("browserDeliveredHandoff")) return false;
  // Keep the filename callback until the desktop accepts a destination or cancels.
  // A browser path is only a possible source file, never the chosen destination.
  const [current] = await api.downloads.search({ id: item.id }).catch(() => []);
  if (!safeBrowserDeliveryItem(current) || current.startTime !== item.startTime
    || !!current.incognito !== !!item.incognito
    || current.cookieStoreId !== item.cookieStoreId) {
    return false;
  }
  if (countAttempt) void notePickup(current, "ATTEMPTED");
  if (batch) await changeBatch(async () => { batch.status = "capturing"; batch.browserDownloadId = item.id; await saveBatch(batch); await stopFollowingButtons(batch.tabIds); });
  const handoff = {
    id: crypto.randomUUID(),
    browserId: item.id,
    browserStartTime: current.startTime,
    incognito: !!current.incognito,
    cookieStoreId: current.cookieStoreId,
    browserDelivery: true,
    deliveryReason: reason,
    source: batch ? "browserBatch" : "clickMonitor",
    autoStart: !!batch && !batch.options?.startPaused,
    batchId: batch?.id,
    itemId: batch?.items[batch.index]?.id,
    attempt: batch?.attempt,
    phase: "browser-delivering",
  };
  await saveHandoff(handoff);
  const suggested = cleanSuggestedName(knownFilename(current) || item.filename);
  const startParams = {
    handoffId: handoff.id,
    phase: "start",
    source: handoff.source,
    autoStart: handoff.autoStart,
    url: deliveryDisplayUrl(current),
    ...(suggested ? { suggestedFileName: suggested } : {}),
    ...(current.totalBytes > 0 ? { totalBytes: current.totalBytes } : {}),
    downloadedBytes: current.bytesReceived ?? 0,
    ...(current.mime ? { mime: current.mime } : {}),
    ...(reason ? { reason } : {}),
    ...(current.state === "complete" && current.filename ? { sourcePath: current.filename } : {}),
    ...(options.directory ? { directory: options.directory } : {}),
    ...(options.queue ? { queue: options.queue } : {}),
    ...(options.connections != null ? { connections: options.connections } : {}),
    ...(options.speedLimitBps != null ? { speedLimitBps: options.speedLimitBps } : {}),
  };
  let reply;
  try {
    reply = await nativeRequest("syncBrowserDownload", startParams);
  } catch {
    await saveHandoff(handoff, true).catch(() => {});
    return false;
  }
  if (reply.adopted) {
    await api.downloads.erase({ id: item.id }).catch(() => {});
    void notePickup(current, "ACCEPTED");
    await finishHandoff(handoff);
    return true;
  }
  if (reply.status === "cancelled" || reply.control === "cancel") {
    if (current.state === "in_progress") await api.downloads.cancel(item.id).catch(() => {});
    await saveHandoff(handoff, true).catch(() => {});
    return true;
  }
  if (current.state === "complete" && current.filename) {
    handoff.phase = "browser-awaiting-adoption";
    await saveHandoff(handoff);
  }
  if (current.state === "in_progress" && !reply.confirmed && !handoff.autoStart && filenameDecisions.has(item.id)) {
    awaitingDestination.add(item.id);
  }
  if (wasPaused || item.paused) await api.downloads.resume(item.id).catch(() => {});
  trackBrowserDelivery(handoff);
  return true;
}

async function routeBrowserDownload(item, earlyPrompt) {
  await captureReady;
  await observingRequests;
  let handoff, captureBatch, captureOptions = {}, paused = false, committed = false, uncertain = false, stageRequested = false, matchedTrace = null;
  const captureSession = captureSessionGeneration;
  try {
    if (captureInitializationError) throw nativeError("STORAGE_UNAVAILABLE", "Capture recovery storage is unavailable. Finish this file in the browser.");
    if (directStart) await directStart;
    let inputs = earlyPrompt?.generation === capturePolicyGeneration && Date.now() - earlyPrompt.started < 250
      ? await earlyPrompt.inputs : null;
    if (!inputs || earlyPrompt.generation !== capturePolicyGeneration) inputs = await readPickupInputs(item);
    const { pendingHandoffs, batch: waitingBatch, automaticDownloads, captureRules } = inputs;
    if ([...Object.values(pendingHandoffs ?? {}), ...privateHandoffs.values()].some(h => h.id !== earlyPrompt?.id
        && h.browserId === item.id && h.browserStartTime === item.startTime && (!h.preparing || h.stageStarted))) {
      recoveryNotice = "Fetchrail: this download already has a pending handoff. Open the companion to recover it.";
      await setBadge("!", recoveryNotice); void notePickup(item, "ALREADY_PENDING"); return;
    }
    await ensureCaptureSession(captureSession);
    const trace = await observedDownloadRequest(item);
    matchedTrace = trace;
    let batch = null, options = {};
    if (waitingBatch?.status === "waiting" && waitingBatch.items[waitingBatch.index]) {
      const ownsDownload = waitingBatch.direct
        ? waitingBatch.browserDownloadId === item.id
        : trace && waitingBatch.tabIds.includes(trace.tabId);
      if (ownsDownload) batch = waitingBatch;
    }
    captureBatch = batch;
    if (batch) {
      options = { ...batch.options, ...batch.items[batch.index].options };
      captureOptions = options;
    }
    if (!batch) {
      const exclusion = automaticDownloads === false ? "AUTOMATIC_OFF" : captureExclusion({ ...item, filename: knownFilename(item) }, captureRules, trace?.url);
      if (exclusion) { consumeRequest(trace); void notePickup(item, exclusion); return; }
    }
    if (trace && trace.method !== "GET") {
      void notePickup(item, "ATTEMPTED");
      throw nativeError("UNSUPPORTED_METHOD", "Form downloads must finish in the browser.");
    }
    if (!browserDownloadReady(item)) { void notePickup(item, "NO_DATA"); return; }
    await ensureCaptureSession(captureSession);
    const initialTorrent = isTorrentDownload(item);
    if (useBrowserSession && !trace) {
      void notePickup(item, "ATTEMPTED");
      throw nativeError("SESSION_UNAVAILABLE", "No unambiguous browser request was observed. Keep this file in the browser, or retry after granting session access.");
    }
    const promptOrigin = new URL(trace?.url ?? browserHttpUrl(item)).origin;
    const prompt = !batch && !initialTorrent ? earlyPrompt : null;
    handoff = browserHandoffIntent(item, prompt?.id ?? crypto.randomUUID(), batch);
    void notePickup(item, "ATTEMPTED");
    if (batch) {
      handoff.autoStart = !options.startPaused;
    }
    // A recovery record and prompt capacity must both be ready before pause().
    // Firefox has no filename callback to hold completion while these finish.
    const saveIntent = (async () => {
      const prepared = await prompt?.preparation;
      if (!prepared || prepared.intent.requiresBrowserSession !== handoff.requiresBrowserSession) await saveHandoff(handoff);
    })();
    const reservePrompt = async () => {
      if (batch || initialTorrent) return null;
      const prepared = await prompt?.preparation;
      if (prepared && prepared.origin === promptOrigin && Date.now() - prepared.started < 1000) {
        const place = await prepared.place;
        if (place) return place;
      }
      return reserveBrowserPrompt(handoff.id, promptOrigin);
    };
    const [, place] = isFirefox
      ? await Promise.all([saveIntent, reservePrompt()])
      : [await saveIntent, await reservePrompt()];
    if (place?.room === false) throw nativeError("PROMPTS_FULL", "Too many files are waiting for confirmation. This one continues in the browser.");
    if (batch) await changeBatch(async () => { batch.status = "capturing"; batch.browserDownloadId = item.id; await saveBatch(batch); await stopFollowingButtons(batch.tabIds); });
    // Chromium's onDeterminingFilename already holds download completion.
    // Skipping pause() there avoids breaking non-resumable streams on fallback.
    const holdByFilename = !isFirefox && filenameDecisions.has(item.id);
    if (!holdByFilename) {
      try { await api.downloads.pause(item.id); }
      catch (error) {
        const [ended] = await api.downloads.search({ id: item.id }).catch(() => []);
        if (ended?.state === "complete") {
          throw nativeError("ENDED_IN_BROWSER", "The browser finished this download before Fetchrail could take it.");
        }
        throw error;
      }
      paused = true;
    }
    const [current] = await api.downloads.search({ id: item.id });
    if (current?.state === "complete") throw nativeError("ENDED_IN_BROWSER", "The browser finished this download before Fetchrail could take it.");
    if (!safeBrowserDownload(current) || (paused && !current.paused)
      || !!current.incognito !== handoff.incognito || current.cookieStoreId !== item.cookieStoreId) throw nativeError("BROWSER_CHANGED", "The browser download changed before verification.");
    // Hold every browser ID before a cold native startup or slow verification;
    // independent handoffs must not race their browser bodies to completion.
    const app = await requireCapabilities(["addDownloads", "getHandoff", "commitHandoff", "abortHandoff", "handoffReceipts"]);
    await observingRequests;
    await ensureCaptureSession(captureSession);
    const currentUrl = stripHash(browserHttpUrl(current));
    const retained = currentUrl && (stripHash(trace?.url) === currentUrl || stripHash(trace?.originalUrl) === currentUrl || trace?.redirectUrls?.includes(currentUrl)) ? trace : null;
    const latestTrace = matchingRequest(current);
    // Firefox can replace the stopped channel's observation with a partial GET.
    // Keep verified headers for that same URL and tab; redirects and ambiguity still win.
    const partialReplacement = isFirefox && retained && latestTrace?.method === "GET" && !latestTrace.headersObserved
      && latestTrace.url === retained.url && latestTrace.tabId === retained.tabId;
    const requestTrace = partialReplacement ? retained : latestTrace ?? retained;
    matchedTrace = requestTrace ?? trace;
    // A request or tentative filename matched after onCreated still answers to exclusions.
    const effectiveCurrent = { ...current, filename: knownFilename(current) || item.filename };
    const lateExclusion = !batch && captureExclusion(effectiveCurrent, captureRules, requestTrace?.url);
    if (lateExclusion) throw nativeError(lateExclusion, "Excluded by automatic capture rules.");
    if (useBrowserSession && (!requestTrace || (!requestTrace.headersObserved && !requestTrace.fromCache) || requestTrace.method !== "GET")) throw nativeError("SESSION_UNAVAILABLE", "The browser request changed before session capture. Finish this file in the browser.");
    const context = useBrowserSession ? requestTrace?.context : null;
    const torrent = initialTorrent || isTorrentDownload(effectiveCurrent);
    if (torrent) checkCapabilities(app, ["torrentOfferReceipts"]);
    const suggestedFileName = cleanSuggestedName(effectiveCurrent.filename);
    const capturedItem = { url: requestTrace?.method === "GET" ? requestTrace.url : browserHttpUrl(current),
      ...(suggestedFileName ? { suggestedFileName } : {}),
      ...(current.totalBytes > 0 ? { expectedBytes: current.totalBytes } : {}), expectedMime: current.mime,
      ...(requestTrace?.etag ? { expectedEtag: requestTrace.etag } : {}),
      ...(context && Object.keys(context).length ? { requestContext: context } : {}) };
    handoff.phase = "verifying"; handoff.stageStarted = true;
    await saveHandoff(handoff);
    await ensureCaptureSession(captureSession);
    stageRequested = true; uncertain = true;
    let result;
    try { result = await nativeRequest(torrent ? "addTorrents" : "addDownloads", { ...options, source: handoff.source, items: [capturedItem], handoffProtocol: 2 }, handoff.id); }
    catch (error) {
      const receipt = await nativeRequest("getHandoff", { handoffId: handoff.id });
      if (receipt.state !== "staged") throw error;
      result = { accepted: receipt.ids.length, ids: receipt.ids, errors: [] };
    }
    if (result.accepted !== 1 || !result.ids[0]) {
      const rejection = result.errors[0]?.code;
      const code = ["PROMPTS_FULL", "STAGE_AUTH_REQUIRED", "STAGE_HTML_PAGE", "STAGE_ENCODED",
        "STAGE_MISMATCH", "STAGE_UNVERIFIABLE", "STAGE_TIMEOUT", "STAGE_HTTP_ERROR"].includes(rejection)
        ? rejection : "STAGE_REJECTED";
      throw nativeError(code, result.errors[0]?.message ?? "The app could not verify this file.");
    }
    handoff.phase = "staged"; await saveHandoff(handoff);
    await ensureCaptureSession(captureSession);
    const [latest] = await api.downloads.search({ id: item.id });
    if (latest?.state === "complete") throw nativeError("ENDED_IN_BROWSER", "The browser finished this download before Fetchrail could take it.");
    if (!safeBrowserDownload(latest) || (paused && !latest.paused)
      || !!latest.incognito !== handoff.incognito || latest.cookieStoreId !== item.cookieStoreId
      || browserHttpUrl(latest) !== browserHttpUrl(current)) throw nativeError("BROWSER_CHANGED", "The browser download changed during verification.");
    handoff.phase = "cancelling"; await saveHandoff(handoff);
    await ensureCaptureSession(captureSession);
    await api.downloads.cancel(item.id);
    const [cancelled] = await api.downloads.search({ id: item.id });
    if (!cancelledBrowserDownload(cancelled)) throw nativeError("CANCEL_UNCONFIRMED", "Browser cancellation was not confirmed; its completed file/history has been preserved.");
    paused = false;
    handoff.phase = "cancelled"; await saveHandoff(handoff);
    try { await nativeRequest("commitHandoff", { handoffId: handoff.id, autoStart: handoff.autoStart, source: handoff.source }); }
    catch (error) { if ((await nativeRequest("getHandoff", { handoffId: handoff.id })).state !== "committed") throw error; }
    committed = true; uncertain = false;
    void notePickup(item, "ACCEPTED");
    consumeRequest(matchedTrace);
    await finishHandoff(handoff);
  } catch (error) {
    if (handoff && !committed && handoff.phase !== "cancelled") {
      if (!stageRequested) handoff.stageStarted = false;
      try { await abortHandoff(handoff); uncertain = false; } catch { uncertain = true; }
    }
    if (handoff && !committed && !uncertain) await saveHandoff(handoff, true).catch(() => {});
    const code = error.code ?? "CAPTURE_FAILED";
    if (!uncertain && !committed && BROWSER_DELIVERY_FALLBACK_CODES.has(code)) {
      const adopted = await adoptBrowserDelivered(item, code, captureBatch, captureOptions, paused, false).catch(() => false);
      if (adopted) {
        paused = false;
        consumeRequest(matchedTrace);
        return;
      }
    }
    if (!uncertain && code !== "AMBIGUOUS_SESSION") consumeRequest(matchedTrace);
    await recordOutcome(handoff ?? { browserId: item.id, incognito: !!item.incognito }, uncertain ? "recovery" : committed ? "accepted" : "browser", code);
    if (!uncertain && !committed) void notePickup(item, code);
    if (uncertain || committed) recoveryNotice = "Fetchrail: " + (committed ? "File accepted; cleanup needs recovery." : "Ownership needs recovery. Keep this download paused and open the companion.");
    await setBadge("!", recoveryNotice || "Fetchrail: continuing in the browser. " + error.message);
    if (!handoff && captureBatch) await changeBatch(async () => { captureBatch.status = "browser"; captureBatch.browserDownloadId = item.id; captureBatch.error = error.message; await stopFollowingButtons(captureBatch.tabIds); await saveBatch(captureBatch); });
    if (handoff?.batchId) await changeBatch(async () => {
      const batch = await loadBatch(handoff.incognito);
      if (batch?.id !== handoff.batchId || batch.attempt !== handoff.attempt) return;
      batch.status = uncertain || committed ? "recovery" : "browser";
      batch.error = error.message;
      await saveBatch(batch);
    });
  } finally {
    if (earlyPrompt && earlyPrompt.id !== handoff?.id) await clearUnusedPrompt(earlyPrompt).catch(() => {});
    if (paused && !uncertain && !committed && (await api.downloads.search({ id: item.id }).catch(() => []))[0]?.paused) await api.downloads.resume(item.id).catch(() => { recoveryNotice = "Fetchrail: resume the browser download manually."; return setBadge("!", recoveryNotice); });
  }
}

const privateHandoffs = new Map();
let handoffOperations = Promise.resolve();
function saveHandoff(handoff, remove = false) {
  const action = handoffOperations.then(async () => {
    if (handoff.incognito) {
      if (remove) privateHandoffs.delete(handoff.id); else privateHandoffs.set(handoff.id, { ...handoff });
      await api.storage.local.set({ pendingPrivateHandoffs: Object.fromEntries(privateHandoffs) });
      updatePrivatePort();
      return;
    }
    // Only ownership identifiers survive a worker restart; never store URLs or credentials here.
    const entries = (await api.storage.local.get("pendingHandoffs")).pendingHandoffs ?? {};
    if (remove) delete entries[handoff.id]; else entries[handoff.id] = handoff;
    await api.storage.local.set({ pendingHandoffs: entries });
  });
  handoffOperations = action.catch(() => {});
  return action;
}

let recoveryPromise;
function recoverHandoffs() {
  if (!recoveryPromise) recoveryPromise = reconcileHandoffs().finally(() => { recoveryPromise = null; });
  return recoveryPromise;
}
async function recoveryHasConsent(handoff, generation) {
  if (handoff.requiresBrowserSession === false) return true;
  // Older intents lack a consent flag. Do not let them cancel a still-owned
  // browser download, even when the desktop staged a replay earlier.
  if (handoff.requiresBrowserSession !== true || !useBrowserSession) return false;
  try { await ensureCaptureSession(generation); return useBrowserSession; }
  catch { return false; }
}
async function commitResponseHandoff(handoff) {
  try { await nativeRequest("commitHandoff", { handoffId: handoff.id, autoStart: false, source: "clickMonitor" }); }
  catch (error) {
    if ((await nativeRequest("getHandoff", { handoffId: handoff.id })).state !== "committed") throw error;
  }
  await finishHandoff(handoff);
}

function livePickupPreparation(handoff) {
  return handoff.preparing && (routingDownloads.has(handoff.browserId)
    || eligibility.get(handoff.browserId)?.prompt?.id === handoff.id);
}

async function reconcileHandoffs() {
  const entries = (await api.storage.local.get("pendingHandoffs")).pendingHandoffs ?? {};
  let unresolved = false;
  for (const handoff of [...Object.values(entries), ...privateHandoffs.values()]) {
    if (routingDownloads.has(handoff.browserId) || livePickupPreparation(handoff) || activeResponseHandoffs.has(handoff.id) || activeBrowserDeliveries.has(handoff.id)) {
      unresolved = true; continue;
    }
    const generation = captureSessionGeneration;
    try {
      if (handoff.browserDelivery) {
        const [browser] = await api.downloads.search({ id: handoff.browserId });
        if (!browser || browser.startTime !== handoff.browserStartTime || !!browser.incognito !== !!handoff.incognito || browser.cookieStoreId !== handoff.cookieStoreId) {
          await nativeRequest("syncBrowserDownload", { handoffId: handoff.id, phase: "failed", error: "The browser download is no longer available." }).catch(() => {});
          await saveHandoff(handoff, true);
        } else {
          trackBrowserDelivery(handoff);
          unresolved = true;
        }
        continue;
      }
      if (handoff.phase === "manual") {
        const receipt = await nativeRequest("getHandoff", { handoffId: handoff.id });
        if (receipt.state === "staged") await nativeRequest("commitHandoff", { handoffId: handoff.id, autoStart: handoff.autoStart, source: "browserBatch" });
        else if (!["committed", "aborted", "rejected"].includes(receipt.state)) throw nativeError("OWNERSHIP_UNKNOWN", "Manual submission is still pending. Retry recovery.");
        await recordOutcome(handoff, ["aborted", "rejected"].includes(receipt.state) ? "rejected" : "accepted", receipt.state.toUpperCase());
        await saveHandoff(handoff, true); continue;
      }
      if (handoff.phase === "committed") { await finishHandoff(handoff); continue; }
      if (handoff.responseHandoff) {
        if (handoff.phase === "response-cancelled") await commitResponseHandoff(handoff);
        else if (handoff.phase === "response-staging") {
          await abortHandoff(handoff);
          await saveHandoff(handoff, true);
        } else throw nativeError("CANCEL_UNCONFIRMED", "Firefox did not confirm cancellation. Check browser downloads before discarding the staged transfer.");
        continue;
      }
      const [browser] = await api.downloads.search({ id: handoff.browserId });
      if (browser && (browser.startTime !== handoff.browserStartTime || !!browser.incognito !== !!handoff.incognito || browser.cookieStoreId !== handoff.cookieStoreId)) throw nativeError("CONTEXT_CHANGED", "Browser identity changed; review this transfer manually.");
      // Older versions could pause a browser-local file. A matching recovery
      // record can return it to the browser without enabling a new handoff.
      const canResumeBrowser = browser?.paused && safeActiveBrowserDownload(browser);
      if (!handoff.stageStarted) {
        if (canResumeBrowser) await api.downloads.resume(browser.id);
        await saveHandoff(handoff, true); continue;
      }
      const receipt = await nativeRequest("getHandoff", { handoffId: handoff.id });
      if (receipt.state === "committed") { await finishHandoff(handoff); continue; }
      const terminalCancellation = cancelledBrowserDownload(browser) && !(isFirefox && browser.paused && browser.canResume);
      const alreadyCancelled = (handoff.phase === "cancelled" && (!browser || terminalCancellation))
        || (handoff.phase === "cancelling" && browser?.error === "USER_CANCELED" && terminalCancellation);
      if (["aborted", "rejected"].includes(receipt.state) || (!alreadyCancelled && browser && (!browser.paused || !safeBrowserDownload(browser)))) {
        await abortHandoff(handoff);
        if (canResumeBrowser) await api.downloads.resume(browser.id);
        await recordOutcome(handoff, "browser", "ABORTED");
        await saveHandoff(handoff, true); continue;
      }
      if (receipt.state !== "staged") throw nativeError("OWNERSHIP_UNKNOWN", "Acceptance is still unknown. Retry recovery or return this transfer to the browser.");
      if (!alreadyCancelled) {
        const [current] = await api.downloads.search({ id: handoff.browserId });
        if (!current?.paused || !safeBrowserDownload(current)
          || current.startTime !== handoff.browserStartTime || !!current.incognito !== !!handoff.incognito
          || current.cookieStoreId !== handoff.cookieStoreId) throw nativeError("CANCEL_UNCONFIRMED", "The browser item changed; ownership needs review.");
        if (await recoveryHasConsent(handoff, generation)) {
          handoff.phase = "cancelling"; await saveHandoff(handoff);
        }
        if (handoff.phase !== "cancelling" || !await recoveryHasConsent(handoff, generation)) {
          await abortHandoff(handoff);
          await api.downloads.resume(current.id);
          await recordOutcome(handoff, "browser", "SESSION_CHANGED");
          await saveHandoff(handoff, true); continue;
        }
        await api.downloads.cancel(current.id);
        const [cancelled] = await api.downloads.search({ id: browser.id });
        if (!cancelledBrowserDownload(cancelled)) { await abortHandoff(handoff); throw nativeError("CANCEL_UNCONFIRMED", "The browser completed or changed before cancellation."); }
      }
      if (handoff.phase !== "cancelled") { handoff.phase = "cancelled"; await saveHandoff(handoff); }
      await nativeRequest("commitHandoff", { handoffId: handoff.id, autoStart: handoff.autoStart, source: handoff.source });
      await finishHandoff(handoff);
    } catch (error) { unresolved = true; await recordOutcome(handoff, "recovery", error.code ?? "RECOVERY_FAILED"); recoveryNotice = "Fetchrail: handoff recovery paused. " + error.message; await setBadge("!", recoveryNotice); }
  }
  if (!unresolved) recoveryNotice = "";
}

const eligibility = new Map();
const processedDownloads = new Set();
const filenameDecisions = new Map();
const tentativeFilenames = new Map();
// Pickup state outlives an MV3 worker restart (download IDs only): a wait for
// first bytes resumes, and a download already decided is never taken again.
let pickupRestored = false;
const restoredWaits = (api.storage.session?.get("pickupState") ?? Promise.resolve({})).then(({ pickupState } = {}) => {
  for (const id of pickupState?.processed ?? []) processedDownloads.add(id);
  const ids = Object.keys(pickupState?.waits ?? {}).map(Number).filter(id => !processedDownloads.has(id));
  for (const id of ids) if (!eligibility.has(id)) eligibility.set(id, { started: pickupState.waits[id] });
  return ids;
}).catch(() => []).then(ids => { pickupRestored = true; return ids; });
let savingPickup = false;
function savePickupState() {
  if (savingPickup) return;
  savingPickup = true;
  void restoredWaits.then(() => {
    savingPickup = false;
    return api.storage.session?.set({ pickupState: { processed: [...processedDownloads].slice(-500),
      waits: Object.fromEntries([...eligibility].map(([id, state]) => [id, state.started])) } });
  }).catch(() => {});
}
void restoredWaits.then(async ids => {
  await captureReady;
  for (const id of ids) {
    const state = eligibility.get(id);
    if (state) await pollWaitingDownload(id, state);
  }
  if (ids.length) savePickupState();
});
function releaseFilename(id) {
  if (awaitingDestination.has(id)) return;
  tentativeFilenames.delete(id);
  const suggest = filenameDecisions.get(id);
  filenameDecisions.delete(id);
  suggest?.(); // Preserve the browser/other extensions' filename and conflict policy.
}
function pickupPollInterval(start) {
  const age = Date.now() - start;
  // This short window catches Firefox's first data before a small file can finish.
  if (isFirefox && age < 250) return 5;
  return age < 1000 ? 50 : 1000;
}
// An event can arrive before the browser exposes the item to downloads.search.
// Retry brief gaps without acting on stale data or dropping a pending filename decision.
async function pollWaitingDownload(id, state) {
  const [latest] = await api.downloads.search({ id }).catch(() => []);
  if (eligibility.get(id) !== state) return;
  if (latest) {
    state.misses = 0;
    considerDownload(latest);
  } else if ((state.misses ?? 0) < 4 && Date.now() - state.started < 5 * 60 * 1000) {
    state.misses = (state.misses ?? 0) + 1;
    schedulePickupPoll(id, state, 100 * 2 ** (state.misses - 1));
  } else {
    eligibility.delete(id);
    releaseFilename(id);
    savePickupState();
    await clearUnusedPrompt(state.prompt).catch(() => {});
  }
}
function schedulePickupPoll(id, state, delay = pickupPollInterval(state.started)) {
  if (state.timer) return;
  state.timer = setTimeout(() => {
    state.timer = null;
    return pollWaitingDownload(id, state);
  }, delay);
}
function considerDownload(item) {
  // The event that wakes a worker can precede the restore of what it already decided.
  // Counted as active, so an extension reload cannot drop the deferred decision.
  if (item && !pickupRestored) {
    activeActions++;
    void restoredWaits.then(() => considerDownload(item)).finally(() => activeActions--);
    return;
  }
  if (item && processedDownloads.has(item.id) && !routingDownloads.has(item.id)) releaseFilename(item.id);
  if (!item || processedDownloads.has(item.id) || routingDownloads.has(item.id)) return;
  savePickupState(); // Runs after this call's synchronous changes.
  const keep = code => {
    const waiting = eligibility.get(item.id);
    clearTimeout(waiting?.timer); eligibility.delete(item.id);
    if (waiting?.prompt) void clearUnusedPrompt(waiting.prompt).catch(() => {});
    processedDownloads.add(item.id); releaseFilename(item.id);
    void notePickup(item, code);
  };
  const startedAt = Date.parse(item.startTime);
  if ((item.state === "complete" || item.state === "interrupted")
    && !eligibility.has(item.id)
    && Number.isFinite(startedAt)
    && startedAt < Date.now() - 15_000) {
    processedDownloads.add(item.id);
    releaseFilename(item.id);
    savePickupState();
    return;
  }
  if (item.state === "interrupted") return keep("ENDED_IN_BROWSER");
  if (item.paused) return keep("PAUSED_IN_BROWSER");
  if (item.byExtensionId && item.byExtensionId !== api.runtime.id) return keep("OTHER_EXTENSION");
  if (isOwnExtensionExport(item)) {
    processedDownloads.add(item.id);
    releaseFilename(item.id);
    savePickupState();
    return;
  }
  const isNonHttp = Boolean((item.url || item.finalUrl) && !browserHttpUrl(item));
  if (isNonHttp || item.state === "complete") {
    if (!SAFE_DANGER_STATES.has(item.danger ?? "")) return keep("UNSAFE_IN_BROWSER");
    const state = eligibility.get(item.id) ?? { started: Date.now() };
    eligibility.set(item.id, state);
    const ready = item.state === "complete" || browserDownloadReady(item);
    if (ready) {
      clearTimeout(state.timer); eligibility.delete(item.id);
      processedDownloads.add(item.id);
      routingDownloads.add(item.id); activeActions++;
      void (async () => {
        await captureReady;
        await observingRequests;
        if (captureInitializationError) { void notePickup(item, "STORAGE_UNAVAILABLE"); return; }
        const { automaticDownloads, captureRules } = await readPickupInputs(item);
        const exclusion = automaticDownloads === false ? "AUTOMATIC_OFF" : captureExclusion({ ...item, filename: knownFilename(item) }, captureRules);
        if (exclusion) { void notePickup(item, exclusion); return; }
        let reason = isNonHttp ? "NOT_HTTP" : "ENDED_IN_BROWSER";
        const rawUrl = item.finalUrl || item.url || "";
        let handled = false;
        if (item.state !== "complete" && rawUrl.startsWith("data:")) {
          handled = await tryDirectDataUrlCapture(item, null, {}, true).catch(() => false);
        } else if (item.state !== "complete" && rawUrl.startsWith("blob:http")) {
          const result = await tryBlobStreamCapture(item, rawUrl, reason).catch(() => "BLOB_ACCESS_FAILED");
          handled = result === true;
          if (!handled) reason = result;
        }
        if (!handled) {
          handled = await adoptBrowserDelivered(item, reason, null, {}, false, true).catch(() => false);
        }
        if (!handled) void notePickup(item, isNonHttp ? "NOT_HTTP" : reason);
      })().finally(async () => {
        releaseFilename(item.id);
        routingDownloads.delete(item.id);
        try { await reconcileBrowserTerminal(item.id); } catch {}
        activeActions--;
      });
    } else if (Date.now() - state.started >= 5 * 60 * 1000) {
      keep(isNonHttp ? "NOT_HTTP" : "NO_DATA");
    } else schedulePickupPoll(item.id, state);
    return;
  }
  const state = eligibility.get(item.id) ?? { started: Date.now() };
  eligibility.set(item.id, state);
  const eligible = safeBrowserDownload(item);
  const ready = eligible && browserDownloadReady(item);
  if (isFirefox && eligible && !ready && !state.prompt) {
    const id = crypto.randomUUID();
    const inputs = readPickupInputs(item).catch(() => null);
    state.prompt = { id, inputs, generation: capturePolicyGeneration, started: Date.now(),
      preparation: prepareFirefoxPrompt(item, id, inputs).catch(() => null) };
  }
  if (ready) {
    clearTimeout(state.timer); eligibility.delete(item.id);
    processedDownloads.add(item.id);
    routingDownloads.add(item.id); activeActions++;
    void routeBrowserDownload(item, state.prompt).finally(async () => {
      releaseFilename(item.id);
      routingDownloads.delete(item.id);
      try { await reconcileBrowserTerminal(item.id); } catch { /* A later browser event/poll can reconcile again. */ }
      activeActions--;
    });
  } else if (Date.now() - state.started >= 5 * 60 * 1000) {
    keep(!SAFE_DANGER_STATES.has(item.danger ?? "") ? "UNSAFE_IN_BROWSER" : "NO_DATA");
  } else schedulePickupPoll(item.id, state);
}
if (!api.downloads?.onCreated) void setBadge("!", "Fetchrail: reload the extension to enable browser download capture.");
api.downloads?.onCreated?.addListener(considerDownload);
if (!isFirefox) api.downloads?.onDeterminingFilename?.addListener((item, suggest) => {
  if (item?.filename) tentativeFilenames.set(item.id, item.filename);
  const routing = routingDownloads.has(item.id);
  const processed = pickupRestored && processedDownloads.has(item.id);
  const rawUrl = item?.finalUrl || item?.url || "";
  const streamHoldable = Boolean(api.runtime?.connectNative && api.scripting?.executeScript && /^(data:|blob:https?:)/i.test(rawUrl) && !isOwnExtensionExport(item));
  const holdEligible = Boolean(browserHttpUrl(item)) || streamHoldable;
  if (!holdEligible || (!safeActiveBrowserDownload(item) && !routing) || (item.paused && !routing) || (processed && !routing) || filenameDecisions.has(item.id)) {
    if (!routing) tentativeFilenames.delete(item.id);
    suggest();
    if (!holdEligible && !routing && !processed && safeActiveBrowserDownload(item)) considerDownload(item);
    return;
  }
  filenameDecisions.set(item.id, suggest);
  if (!routing) considerDownload(item);
  return true; // Each independent handoff releases its own completion decision.
});
async function reconcileBrowserTerminal(id) {
  if (routingDownloads.has(id)) return;
  if (directStart) await directStart;
  await observingRequests;
  const [item] = await api.downloads.search({ id }).catch(() => []);
  if (!item || !["complete", "interrupted"].includes(item.state) || item.paused) return;
  let trace;
  try { trace = matchingRequest(item); } catch { return; }
  await changeBatch(async () => {
    const batch = await loadBatch(!!item.incognito);
    if (!batch || !["waiting", "browser"].includes(batch.status) || batch.index >= batch.items.length) return;
    if (batch.items.some(entry => entry.receipt?.browserId === id && entry.receipt?.browserStartTime === item.startTime)) return;
    if (batch.browserDownloadId !== id && (batch.status !== "waiting" || batch.browserDownloadId != null || !trace || !batch.tabIds.includes(trace.tabId)
      || (batch.attemptStartedAt && Date.parse(item.startTime) < batch.attemptStartedAt))) return;
    if (item.state === "complete") {
      const itemId=batch.items[batch.index].id;
      batch.items[batch.index].receipt={state:"browserComplete",browserId:id,browserStartTime:item.startTime};batch.index++;delete batch.browserDownloadId;
      batch.status=batch.index===batch.items.length?"complete":"browser";
      batch.error=batch.status==="complete"?null:"File completed in the browser. Reopen the next item to continue.";
      await saveBatch(batch);
      await recordOutcome({id:itemId,browserId:id,incognito:!!item.incognito},"completed","BROWSER_COMPLETE");
    } else {
      batch.status="browser";batch.browserDownloadId=id;
      batch.error="The browser stopped this download. Reopen the item to retry, or skip it.";
      await saveBatch(batch);
    }
  });
}
api.downloads?.onChanged?.addListener(delta => {
  for (const entry of activeBrowserDeliveries.values()) {
    if (entry.handoff.browserId === delta.id) entry.wake();
  }
  if (["complete", "interrupted"].includes(delta.state?.current)) void reconcileBrowserTerminal(delta.id).catch(() => {});
  if (!eligibility.has(delta.id)) return;
  void api.downloads.search({ id: delta.id }).then(items => considerDownload(items[0])).catch(() => { /* The pending poll retries. */ });
});

async function collectLinks(tabId) {
  const tab = await api.tabs.get(tabId);
  if (!/^https?:/i.test(tab.url ?? "")) throw new Error("Choose an HTTP or HTTPS source page from the page picker.");
  const scan = () => {
    const links = [], seen = new Set(); let unsupported = 0, truncated = false;
    for (const element of document.querySelectorAll("a[href],area[href],video,audio,source,img")) {
      const candidates = [element.href, element.currentSrc, element.src];
      if (element.srcset) candidates.push(...element.srcset.split(",").map(part => part.trim().split(/\s+/)[0]));
      for (const candidate of candidates.filter(Boolean)) try {
        const url = new URL(candidate, document.baseURI);
        if (!["http:", "https:", "magnet:"].includes(url.protocol)) { unsupported++; continue; }
        // Navigation fragments can identify different SPA download pages.
        if (seen.has(url.href)) continue;
        if (links.length === 1000) { truncated = true; break; }
        seen.add(url.href);
        const name = element.getAttribute("download") || "";
        const transfer = new URL(url); transfer.hash = "";
        links.push({ url: url.href, transferUrl: transfer.href,
          title: (element.textContent?.trim() || element.alt || name || url.pathname.split("/").pop() || url.host).slice(0,200),
          kind: !element.href ? "media" : url.protocol === "magnet:" || /\.(torrent|zip|7z|rar|exe|msi|pdf|iso|dmg|apk|bin|tar|gz|mp4|mp3|webm|wav|png|jpe?g|webp|csv|docx|xlsx)$/i.test(url.pathname) || element.hasAttribute("download") ? "file" : "link",
          ...(name ? { suggestedFileName: name } : {}) });
      } catch { unsupported++; }
    }
    return { links, unsupported, truncated };
  };
  let results, warnings = [];
  try { results = await api.scripting.executeScript({ target: { tabId, allFrames: true }, func: scan }); }
  catch { results = await api.scripting.executeScript({ target: { tabId }, func: scan }); warnings.push("Some frames could not be scanned. Grant access to their sites or open those frames directly."); }
  const unique = new Map(); let truncated = false;
  for (const frame of results ?? []) {
    for (const item of frame.result?.links ?? []) { if (unique.size < 1000) unique.set(item.url, { ...item, frameId: frame.frameId }); else truncated = true; }
    if (frame.result?.unsupported) warnings.push("Some media uses blob, data, or protected sources and must stay in the browser.");
    truncated ||= !!frame.result?.truncated;
  }
  if (truncated) warnings.push("Showing the first 1,000 candidates. Narrow the source page and rescan for more.");
  return { items: [...unique.values()], source: { id: tab.id, title: tab.title, incognito: !!tab.incognito }, warnings: [...new Set(warnings)], truncated };
}

async function createMenus() {
  await api.contextMenus.removeAll();
  api.contextMenus.create({ id: MENU_DOWNLOAD, title: "Download with Fetchrail", contexts: ["link", "image", "audio", "video"], documentUrlPatterns: ["http://*/*", "https://*/*"] });
  api.contextMenus.create({ id: MENU_DOWNLOAD_ALL, title: "Choose downloads with Fetchrail…", contexts: ["page"], documentUrlPatterns: ["http://*/*", "https://*/*"] });
}

api.runtime.onInstalled.addListener(() => void createMenus());
api.runtime.onStartup.addListener(() => void createMenus());
api.contextMenus.onClicked.addListener((info, tab) => {
  if (info.menuItemId === MENU_DOWNLOAD) {
    const url = info.linkUrl ?? info.srcUrl;
    if (url) {
      activeActions++;
      void addBrowserItems("contextMenu", [{ url }], {}, tab)
        .catch((error) => setBadge("!", "Fetchrail: " + error.message))
        .finally(() => activeActions--);
    }
  } else if (info.menuItemId === MENU_DOWNLOAD_ALL && tab?.id != null) {
    void api.tabs.create({ url: api.runtime.getURL(`panel.html?tab=${tab.id}&view=links`) });
  }
});

let entryOperations = Promise.resolve();
api.runtime.onMessage.addListener((message, sender, sendResponse) => {
  if (message?.type === "clickedBlob") {
    const url = message.url;
    if (useBrowserSession && sender.id === api.runtime.id && sender.frameId === 0 && sender.tab
        && typeof url === "string" && url.length < 2048 && url.startsWith("blob:http")
        && new URL(url).origin === sender.origin && sender.origin !== "null") {
      const entry = { id: sender.tab.id, incognito: !!sender.tab.incognito, time: Date.now() };
      if (clickedBlobs.size >= 64) clickedBlobs.delete(clickedBlobs.keys().next().value);
      clickedBlobs.set(url, entry);
      setTimeout(() => { if (clickedBlobs.get(url) === entry) clickedBlobs.delete(url); }, 10000);
    }
    sendResponse({});
    return false;
  }
  // Injected followers can only ask to advance an active batch step, never read local data.
  if (message.type === "downloadStep" && sender.id === api.runtime.id && sender.tab) {
    void changeBatch(async () => {
      const batch = await loadBatch(!!sender.tab.incognito);
      if (batch?.status !== "waiting" || !batch.followButtons || !batch.tabIds.includes(sender.tab.id)) return { click: false };
      if ((batch.followSteps ?? 0) >= 20) {
        batch.error = "Automatic steps stopped after 20 buttons. Continue manually or skip this item.";
        await saveBatch(batch);
        return { click: false };
      }
      batch.followSteps = (batch.followSteps ?? 0) + 1;
      await saveBatch(batch);
      return { click: true };
    }).then(sendResponse, () => sendResponse({ click: false }));
    return true;
  }
  // Only extension pages can read or control local downloads.
  if (sender.id !== api.runtime.id || !sender.url?.startsWith(api.runtime.getURL(""))) return false;
  const run = async () => {
    await captureReady;
    useBrowserSession = (await api.storage.local.get("useBrowserSession")).useBrowserSession === true;
    if (message.type === "sourceTabs") return (await api.tabs.query({ currentWindow: true })).filter(tab => /^https?:/i.test(tab.url ?? "")).map(tab => ({ id: tab.id, title: tab.title || "Web page", incognito: !!tab.incognito }));
    if (message.type === "collectLinks") return collectLinks(message.tabId);
    if (message.type === "recoveryState") {
      const entries = (await api.storage.local.get("pendingHandoffs")).pendingHandoffs ?? {};
      const handoffs = [...Object.values(entries), ...(message.incognito ? privateHandoffs.values() : [])];
      return { handoffs: handoffs.filter(handoff => !livePickupPreparation(handoff) && !activeResponseHandoffs.has(handoff.id)), outcomes: recentOutcomes.filter(o => !o.private || message.incognito), pickup: pickupStats };
    }
    if (message.type === "recoverHandoffs") { privateReconnects = 0; updatePrivatePort(); await recoverHandoffs(); return {}; }
    if (message.type === "dismissOutcome") {
      recentOutcomes = recentOutcomes.filter(o => o.id !== message.id || o.state === "recovery");
      await api.storage.local.set({ recentOutcomes: recentOutcomes.filter(o => !o.private) }); recoveryNotice = ""; return {};
    }
    if (message.type === "returnToBrowser") {
      const entries = (await api.storage.local.get("pendingHandoffs")).pendingHandoffs ?? {};
      const handoff = entries[message.id] ?? (message.incognito ? privateHandoffs.get(message.id) : null);
      if (!handoff || livePickupPreparation(handoff) || activeResponseHandoffs.has(handoff.id)
        || (handoff.responseHandoff && ["response-cancelled", "committed"].includes(handoff.phase))) {
        throw new Error("This handoff is not available for cancellation.");
      }
      await abortHandoff(handoff);
      if (handoff.browserId != null) {
        const [item] = await api.downloads.search({ id: handoff.browserId });
        if (item && (item.startTime !== handoff.browserStartTime || !!item.incognito !== handoff.incognito || item.cookieStoreId !== handoff.cookieStoreId)) throw new Error("The browser item belongs to a different context.");
        if (item?.paused || item?.canResume) await api.downloads.resume(item.id);
      }
      if (handoff.responseHandoff) await recordOutcome(handoff, "rejected", "STAGED_TRANSFER_DISCARDED");
      else await recordOutcome(handoff, "browser", "RETURNED_TO_BROWSER");
      await saveHandoff(handoff, true); recoveryNotice = "";
      return {};
    }
    if (message.type === "startBrowserBatch") return startBrowserBatch(message.items, {
      connections: message.connections ?? null, queue: message.queue ?? null,
      startPaused: message.startPaused ?? false, scheduledFor: message.scheduledFor ?? null,
      speedLimitBps: message.speedLimitBps ?? 0,
    }, message.followButtons === true, await sourceTab(message));
    if (message.type === "getBrowserBatch") { await recoverHandoffs(); return changeBatch(async () => {
      const batch = await loadBatch(message.incognito ?? !!(await sourceTab(message))?.incognito);
      if (batch?.status === "capturing" && !routingDownloads.size) {
        batch.status = "recovery";
        batch.error = "The previous handoff was interrupted. Check Fetchrail and browser downloads before retrying or skipping this item.";
        await saveBatch(batch);
      }
      return batch ?? null;
    }); }
    if (message.type === "browserBatchControl") return batchControl(message.action, message.incognito ?? !!(await sourceTab(message))?.incognito);
    if (message.type === "takeBrowserRequest") {
      const tab = await sourceTab(message);
      const current = await loadBatch(!!tab?.incognito);
      if (current?.desktopRequestId === message.id) {
        await nativeRequest("finishBrowserRequest", { downloadId: message.id, consumerId: current.consumerId, batchId: current.id, completed: true });
        if (["binding", "preparing"].includes(current.status)) return changeBatch(() => openBatchPage(current));
        return current;
      }
      if (current && !["complete", "stopped"].includes(current.status)) throw new Error("Finish or stop the current browser batch first.");
      await requireCapabilities(["browserRequestClaims", "handoffReceipts"]);
      const claims = (await api.storage.local.get("browserRequestClaims")).browserRequestClaims ?? {};
      const claim = claims[message.id] ?? { consumerId: crypto.randomUUID(), batchId: crypto.randomUUID() };
      claims[message.id] = claim;
      await api.storage.local.set({ browserRequestClaims: claims });
      const pending = await nativeRequest("takeBrowserRequest", { downloadId: message.id, consumerId: claim.consumerId });
      return startBrowserBatch(pending.requests.map(request => ({ url: request.url, options: request })), {}, false, tab, false, { ...claim, desktopRequestId: message.id });
    }
    if (message.type === "addDownloads") return addBrowserItems("popup", message.items, {
      connections: message.connections ?? null, queue: message.queue ?? null,
      startPaused: message.startPaused ?? false, scheduledFor: message.scheduledFor ?? null,
      speedLimitBps: message.speedLimitBps ?? 0,
    }, await sourceTab(message));
    if (["ping", "getDownloads", "showApp"].includes(message.type)) { if (message.type === "getDownloads") await recoverHandoffs(); return nativeRequest(message.type); }
    if (message.type === "controlDownload") return nativeRequest("controlDownload", { downloadId: message.downloadId, action: message.action });
    throw new Error("Unknown Fetchrail action.");
  };
  activeActions++;
  const result = ["addDownloads", "startBrowserBatch", "takeBrowserRequest"].includes(message.type) ? entryOperations.then(run) : run();
  if (["addDownloads", "startBrowserBatch", "takeBrowserRequest"].includes(message.type)) entryOperations = result.catch(() => {});
  result.then((result) => sendResponse({ ok: true, result }), (error) => sendResponse({ ok: false, error: error.message }))
    .finally(() => activeActions--);
  return true;
});
